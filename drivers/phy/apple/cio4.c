// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * Apple Silicon CIO4 Type-C / HDMI PHY driver (T6040/T6041 M4 Pro/Max,
 * T6050 M5 Pro/Max).
 *
 * Unlike CIO3 (phy-apple-atc), CIO4 uses a dedicated RTKit coprocessor for
 * USB3/USB4 lane training, a 4- or 5-domain PHYMXWRAP power sequence, and a
 * distinct DP PLL/PMA register block. The USB2 PHY, PIPE handler, and DWC3
 * reset interface are shared with CIO3 via atc-pipe.h.
 *
 * Copyright (C) Gravity Linux Contributors
 */

#include <dt-bindings/phy/phy.h>
#include <linux/bitfield.h>
#include <linux/cleanup.h>
#include <linux/completion.h>
#include <linux/delay.h>
#include <linux/iopoll.h>
#include <linux/lockdep.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/of.h>
#include <linux/of_device.h>
#include <linux/phy/phy.h>
#include <linux/platform_device.h>
#include <linux/pm_domain.h>
#include <linux/pm_runtime.h>
#include <linux/pm_wakeup.h>
#include <linux/reset-controller.h>
#include <linux/soc/apple/rtkit.h>
#include <linux/soc/apple/tunable.h>
#include <linux/suspend.h>
#include <linux/types.h>
#include <linux/usb/pd.h>
#include <linux/usb/typec.h>
#include <linux/usb/typec_altmode.h>
#include <linux/usb/typec_dp.h>
#include <linux/usb/typec_mux.h>
#include <linux/usb/typec_tbt.h>

#include "atc-pipe.h"

/* CIO4 RTKit / SRAM / power-domain protocol constants */
#define CIO4_SRAM_IOVA_BASE			0x10000000ULL
#define CIO4_PD_PHYMXWRAP			2
#define CIO4_CONTROL_EP				0x20
#define CIO4_CONTROL_DRAIN			0x0100000000000000ULL
#define CIO4_CONTROL_DRAIN_ACK			0x8000010000000000ULL
#define CIO4_CONTROL_DRAIN_ACK_MASK		GENMASK_ULL(63, 32)

/* CIO4 USB3 BIST handoff registers (core window) */
#define CIO4_BIST_CFG1				0x29004
#define CIO4_BIST_CFG1_CLOCK_EN			BIT(0)
#define CIO4_BIST_CFG1_USB_EN			BIT(3)
#define CIO4_BIST_CFG2				0x29008
#define CIO4_BIST_CFG2_STATUS_RE		BIT(5)
#define CIO4_BIST_STATUS2			0x29104
#define CIO4_BIST_STATUS2_BUSY			BIT(8)
#define CIO4_BIST_OV1				0x2910c
#define CIO4_BIST_OV1_PIPE_RESET_N_OV		BIT(20)
#define CIO4_BIST_OV1_PWR_DOWN_OV		GENMASK(26, 25)
#define CIO4_BIST_OV2				0x29110
#define CIO4_BIST_OV2_PWR_DOWN_OV		BIT(5)
#define CIO4_BIST_OV2_RESET_N_OV		BIT(9)
#define CIO4_BIST_TIMEOUT_US			100000

/* CIO4 DP byte-clock reset register (core window) */
#define CIO4_DP_TX_CTRL0			0x7000
#define CIO4_DP_PMA_BYTECLK_RESET		BIT(0)

/* CIO4 power control block offsets */
#define CIO4_POWER_CTRL				0x00
#define CIO4_POWER_STAT				0x04
#define CIO4_POWER_ORIENT			0x08
#define CIO4_POWER_DP_EN0_T6050			0x14
#define CIO4_POWER_DP_EN1_T6050			0x18

/* CIO4 coprocessor control offsets */
#define CIO4_CPU_RESET				0x28
#define CIO4_CPU_CTRL				0x40

/* CIO4 PIPE clock gate offsets */
#define CIO4_PIPE_CLK_GATE0			0x08
#define CIO4_PIPE_CLK_GATE1			0x14
#define CIO4_PIPE_CLK_GATE2			0x20
#define CIO4_PIPE_CLK_GATE_BIT			BIT(15)

enum cio4_mode {
	APPLE_CIO4_MODE_OFF,
	APPLE_CIO4_MODE_USB3,
	APPLE_CIO4_MODE_USB3_DP,
	APPLE_CIO4_MODE_DP,
	APPLE_CIO4_MODE_USB4,
};

enum cio4_dp_link_rate {
	CIO4_DP_LINK_RATE_IDLE = -1,
	CIO4_DP_LINK_RATE_HBR2,
	CIO4_DP_LINK_RATE_HBR3,
};

struct cio4_hw {
	u32 iso_reg;
	u8 pipehandler_clk_shift;
	bool has_dp_power_enable_regs;
};

struct cio4_mmio_step {
	u32 reg;
	u32 mask;
	u32 value;
	bool wait;
};

struct apple_cio4 {
	struct device *dev;
	struct device_node *np;
	const struct cio4_hw *hw;

	enum cio4_mode mode;
	int dp_link_rate;
	bool swap_lanes;
	bool usb3_host_ready;
	bool fixed_dp;
	bool fixed_usb3;
	bool fixed_lane_swap;
	bool powered;
	bool running;

	struct apple_atc_pipe pipe;

	struct {
		void __iomem *core;
		void __iomem *power;
		void __iomem *fabric;
		void __iomem *common;
		void __iomem *cpu;
		void __iomem *sram;
		void __iomem *pipe_clocks;
	} regs;

	struct {
		struct resource *core;
		struct resource *sram;
	} res;

	struct {
		struct apple_tunable *fabric;
		struct apple_tunable *common;
		struct apple_tunable *analog;
	} tunables;

	struct dev_pm_domain_list *pd_list;
	struct completion drain_completion;
	struct apple_rtkit *rtk;

	struct {
		struct phy *usb2;
		struct phy *usb3;
		struct phy *dp;
	} phys;
	struct phy_provider *phy_provider;

	struct mutex lock;
};

static inline void core_mask32(struct apple_cio4 *cio4, u32 reg, u32 mask, u32 set)
{
	mask32(cio4->regs.core + reg, mask, set);
}

static inline void core_set32(struct apple_cio4 *cio4, u32 reg, u32 set)
{
	core_mask32(cio4, reg, 0, set);
}

static inline void core_clear32(struct apple_cio4 *cio4, u32 reg, u32 clear)
{
	core_mask32(cio4, reg, clear, 0);
}

/*
 * TODO: Decode the raw { reg, mask, value, wait } CIO4 MMIO step arrays below
 * (cio4_dp_*, cio4_usb4_*, cio4_usb3_*, and cio4_fabric_ungate[]) into named
 * register and bitfield macros before upstreaming.
 */
static const struct cio4_mmio_step cio4_dp_fixed_common[] = {
	{ 0x0d094, 0x00080000, 0x00080000, false },
	{ 0x0d098, 0x00080000, 0x00080000, false },
	{ 0x0d0a4, 0x00800000, 0x00800000, false },
	{ 0x0d0a8, 0x00200000, 0x00200000, false },
	{ 0x1d094, 0x00080000, 0x00080000, false },
	{ 0x1d098, 0x00080000, 0x00080000, false },
	{ 0x1d0a4, 0x00800000, 0x00800000, false },
	{ 0x1d0a8, 0x00200000, 0x00200000, false },
	{ 0x00800, 0x00000200, 0x00000000, false },
	{ 0x00818, 0x00003000, 0x00003000, false },
	{ 0x03888, 0x0000000c, 0x00000004, false },
	{ 0x28004, 0x00000008, 0x00000008, false },
	{ 0x03adc, 0x000001d0, 0x00000140, false },
	{ 0x0e0cc, 0x00380000, 0x00380000, false },
	{ 0x1e0cc, 0x00380000, 0x00380000, false },
	{ 0x0d090, 0x00380000, 0x00380000, false },
	{ 0x1d090, 0x00380000, 0x00380000, false },
	{ 0x03224, 0x00000800, 0x00000800, false },
	{ 0x03230, 0x00000007, 0x00000007, false },
	{ 0x03240, 0x00000009, 0x00000009, false },
	{ 0x032b0, 0x09800000, 0x01800000, false },
	{ 0x0006c, 0x0300006c, 0x00000048, false },
	{ 0x00078, 0x0000001e, 0x00000014, false },
	{ 0x00078, 0x00022020, 0x00022000, false },
	{ 0x0000c, 0x0000002a, 0x00000000, false },
	{ 0x28400, 0x00000002, 0x00000002, false },
	{ 0x28400, 0x00000008, 0x00000008, false },
	{ 0x28400, 0x00000200, 0x00000000, false },
};

static const struct cio4_mmio_step cio4_dp_hbr3[] = {
	{ 0x07000, 0x00001110, 0x00001110, false },
	{ 0x03234, 0x00000001, 0x00000000, false },
	{ 0x03080, 0x37838333, 0x16020223, false },
	{ 0x03084, 0x0bff7ffc, 0x0bff7ffc, false },
	{ 0x03088, 0x00034000, 0x00024000, false },
	{ 0x03208, 0x001f0000, 0x00070000, false },
	{ 0x03218, 0x00000001, 0x00000001, false },
	{ 0x03200, 0x00000aaa, 0x00000aaa, false },
	{ 0x01030, 0x00004000, 0x00004000, false },
	{ 0x01018, 0x00002000, 0x00002000, false },
	{ 0x0101c, 0x00000007, 0x00000007, false },
	{ 0x0101c, 0x00000008, 0x00000008, false },
	{ 0x0102c, 0x0000011f, 0x0000011f, true },
	{ 0x0101c, 0x00000008, 0x00000000, false },
	{ 0x0102c, 0x00000100, 0x00000000, true },
	{ 0x07034, 0x00000008, 0x00000008, true },
	{ 0x0c03c, 0x00010000, 0x00010000, false },
	{ 0x1c03c, 0x00010000, 0x00010000, false },
	{ 0x07000, 0x0000000c, 0x0000000c, false },
	{ 0x00120, 0x00000010, 0x00000010, false },
	{ 0x00120, 0x00010000, 0x00010000, true },
	{ 0x00120, 0x00000001, 0x00000001, false },
	{ 0x00120, 0x00020000, 0x00020000, true },
	{ 0x00120, 0x00000100, 0x00000000, false },
	{ 0x0f044, 0x0aafa880, 0x0aafa800, false },
	{ 0x0f044, 0x01000000, 0x01000000, false },
	{ 0x0f044, 0x04000000, 0x04000000, false },
	{ 0x0f044, 0x00000300, 0x00000300, false },
	{ 0x0f044, 0x00068000, 0x00000000, false },
	{ 0x0e100, 0x00100000, 0x00100000, false },
	{ 0x0e104, 0x20000000, 0x20000000, false },
	{ 0x0e100, 0x00001f81, 0x00000001, false },
	{ 0x0f004, 0x02000000, 0x02000000, false },
	{ 0x0f004, 0x30000000, 0x30000000, false },
	{ 0x0f00c, 0x04000000, 0x04000000, false },
	{ 0x0f008, 0x00000002, 0x00000002, false },
	{ 0x0f010, 0x00000600, 0x00000600, false },
	{ 0x0f01c, 0x00800000, 0x00800000, false },
	{ 0x00120, 0x00000020, 0x00000020, false },
	{ 0x00120, 0x00000002, 0x00000002, false },
	{ 0x00120, 0x00000200, 0x00000000, false },
	{ 0x1f044, 0x0aafa880, 0x0aafa800, false },
	{ 0x1f044, 0x01000000, 0x01000000, false },
	{ 0x1f044, 0x04000000, 0x04000000, false },
	{ 0x1f044, 0x00000300, 0x00000300, false },
	{ 0x1f044, 0x00068000, 0x00000000, false },
	{ 0x1e100, 0x00100000, 0x00100000, false },
	{ 0x1e104, 0x20000000, 0x20000000, false },
	{ 0x1e100, 0x00001f81, 0x00000001, false },
	{ 0x1f004, 0x02000000, 0x02000000, false },
	{ 0x1f004, 0x30000000, 0x30000000, false },
	{ 0x1f00c, 0x04000000, 0x04000000, false },
	{ 0x1f008, 0x00000002, 0x00000002, false },
	{ 0x1f010, 0x00000600, 0x00000600, false },
	{ 0x1f01c, 0x00800000, 0x00800000, false },
	{ 0x0c0f4, 0x00003000, 0x00003000, false },
	{ 0x09188, 0x00000001, 0x00000001, false },
	{ 0x091d4, 0x00000300, 0x00000300, false },
	{ 0x0c024, 0x003f0000, 0x002a0000, false },
	{ 0x0c078, 0x00080000, 0x00080000, false },
	{ 0x0c07c, 0x00000080, 0x00000080, false },
	{ 0x0c084, 0x0000c000, 0x00008000, false },
	{ 0x0c0d4, 0x00400000, 0x00400000, false },
	{ 0x0c0d8, 0x00000300, 0x00000200, false },
	{ 0x0c040, 0x00000800, 0x00000800, false },
	{ 0x0c048, 0x00000400, 0x00000400, false },
	{ 0x0c028, 0x0019c020, 0x0011c020, false },
	{ 0x0c02c, 0x000000b0, 0x000000b0, false },
	{ 0x0c028, 0x00000800, 0x00000800, false },
	{ 0x0c028, 0x000001c0, 0x00000180, false },
	{ 0x00010, 0x00000010, 0x00000010, false },
	{ 0x00010, 0x00000040, 0x00000040, false },
	{ 0x00010, 0x00000001, 0x00000001, false },
	{ 0x00010, 0x00000004, 0x00000004, false },
	{ 0x0000c, 0x00000400, 0x00000400, false },
	{ 0x0000c, 0x00800000, 0x00800000, true },
	{ 0x0000c, 0x00000040, 0x00000040, false },
	{ 0x0000c, 0x01000000, 0x01000000, true },
	{ 0x0000c, 0x00004000, 0x00000000, false },
	{ 0x091d0, 0x00000001, 0x00000001, false },
	{ 0x091d0, 0x00000002, 0x00000002, false },
	{ 0x0c040, 0x00030000, 0x00030000, false },
	{ 0x0c040, 0x00008000, 0x00008000, false },
	{ 0x0c028, 0x00001010, 0x00001010, false },
	{ 0x0c028, 0x00000200, 0x00000200, false },
	{ 0x0c028, 0x00001000, 0x00000000, false },
	{ 0x0c024, 0x30000000, 0x30000000, false },
	{ 0x0c024, 0xc0000000, 0xc0000000, false },
	{ 0x0c028, 0x00000400, 0x00000400, false },
	{ 0x0c028, 0x00000200, 0x00000000, false },
	{ 0x0c028, 0x00000400, 0x00000000, false },
	{ 0x0c044, 0x18000000, 0x18000000, false },
	{ 0x0c040, 0x00000020, 0x00000020, false },
	{ 0x0c044, 0x40000000, 0x40000000, false },
	{ 0x0c044, 0x06000000, 0x06000000, false },
	{ 0x0c040, 0x00004000, 0x00000000, false },
	{ 0x0d0ac, 0x20000000, 0x20000000, false },
	{ 0x0d0a8, 0x00001f81, 0x00000001, false },
	{ 0x0d018, 0x00000028, 0x00000020, false },
	{ 0x1c0f4, 0x00003000, 0x00003000, false },
	{ 0x19188, 0x00000001, 0x00000001, false },
	{ 0x191d4, 0x00000300, 0x00000300, false },
	{ 0x1c024, 0x003f0000, 0x002a0000, false },
	{ 0x1c078, 0x00080000, 0x00080000, false },
	{ 0x1c07c, 0x00000080, 0x00000080, false },
	{ 0x1c084, 0x0000c000, 0x00008000, false },
	{ 0x1c0d4, 0x00400000, 0x00400000, false },
	{ 0x1c0d8, 0x00000300, 0x00000200, false },
	{ 0x1c040, 0x00000800, 0x00000800, false },
	{ 0x1c048, 0x00000400, 0x00000400, false },
	{ 0x1c028, 0x0019c020, 0x0011c020, false },
	{ 0x1c02c, 0x000000b0, 0x000000b0, false },
	{ 0x1c028, 0x00000800, 0x00000800, false },
	{ 0x1c028, 0x000001c0, 0x00000180, false },
	{ 0x00010, 0x00000020, 0x00000020, false },
	{ 0x00010, 0x00000080, 0x00000080, false },
	{ 0x00010, 0x00000002, 0x00000002, false },
	{ 0x00010, 0x00000008, 0x00000008, false },
	{ 0x0000c, 0x00000800, 0x00000800, false },
	{ 0x0000c, 0x00000080, 0x00000080, false },
	{ 0x0000c, 0x00008000, 0x00000000, false },
	{ 0x191d0, 0x00000001, 0x00000001, false },
	{ 0x191d0, 0x00000002, 0x00000002, false },
	{ 0x1c040, 0x00030000, 0x00030000, false },
	{ 0x1c040, 0x00008000, 0x00008000, false },
	{ 0x1c028, 0x00001010, 0x00001010, false },
	{ 0x1c028, 0x00000200, 0x00000200, false },
	{ 0x1c028, 0x00001000, 0x00000000, false },
	{ 0x1c024, 0x30000000, 0x30000000, false },
	{ 0x1c024, 0xc0000000, 0xc0000000, false },
	{ 0x1c028, 0x00000400, 0x00000400, false },
	{ 0x1c028, 0x00000200, 0x00000000, false },
	{ 0x1c028, 0x00000400, 0x00000000, false },
	{ 0x1c044, 0x18000000, 0x18000000, false },
	{ 0x1c040, 0x00000020, 0x00000020, false },
	{ 0x1c044, 0x40000000, 0x40000000, false },
	{ 0x1c044, 0x06000000, 0x06000000, false },
	{ 0x1c040, 0x00004000, 0x00000000, false },
	{ 0x1d0ac, 0x20000000, 0x20000000, false },
	{ 0x1d0a8, 0x00001f81, 0x00000001, false },
	{ 0x1d018, 0x00000028, 0x00000020, false },
	{ 0x07000, 0x00000001, 0x00000000, false },
};

static const struct cio4_mmio_step cio4_dp_typec_common_base[] = {
	{ 0x0d094, 0x00080000, 0x00080000, false },
	{ 0x0d098, 0x00080000, 0x00080000, false },
	{ 0x0d0a4, 0x00800000, 0x00800000, false },
	{ 0x0d0a8, 0x00200000, 0x00200000, false },
	{ 0x1d094, 0x00080000, 0x00080000, false },
	{ 0x1d098, 0x00080000, 0x00080000, false },
	{ 0x1d0a4, 0x00800000, 0x00800000, false },
	{ 0x1d0a8, 0x00200000, 0x00200000, false },
	{ 0x00a04, 0x00000010, 0x00000010, false },
	{ 0x03224, 0x00000800, 0x00000800, false },
	{ 0x03230, 0x00000007, 0x00000007, false },
	{ 0x03240, 0x00000079, 0x00000049, false },
	{ 0x032b0, 0x09800000, 0x01800000, false },
	{ 0x03a30, 0x0000001b, 0x0000000b, false },
	{ 0x03a4c, 0x0000501f, 0x0000501f, false },
	{ 0x03ae8, 0x00060000, 0x00020000, false },
	{ 0x00800, 0x00000200, 0x00000000, false },
	{ 0x00818, 0x00003000, 0x00003000, false },
	{ 0x03888, 0x0000000c, 0x00000004, false },
	{ 0x28004, 0x00000008, 0x00000008, false },
	{ 0x03adc, 0x000001d0, 0x00000140, false },
	{ 0x0e0cc, 0x00380000, 0x00380000, false },
	{ 0x1e0cc, 0x00380000, 0x00380000, false },
	{ 0x0d090, 0x00380000, 0x00380000, false },
	{ 0x1d090, 0x00380000, 0x00380000, false },
};

static const struct cio4_mmio_step cio4_dp_typec_common_reverse[] = {
	{ 0x0006c, 0x0100000c, 0x00000008, false },
	{ 0x00078, 0x0000013b, 0x00000111, false },
	{ 0x0000c, 0x0000002a, 0x00000000, false },
	{ 0x0000c, 0x00020000, 0x00000000, false },
	{ 0x0000c, 0x00000200, 0x00000000, false },
	{ 0x0000c, 0x00002000, 0x00000000, false },
	{ 0x00120, 0x00000080, 0x00000000, false },
	{ 0x00120, 0x00000008, 0x00000000, false },
	{ 0x00120, 0x00000800, 0x00000000, false },
	{ 0x28400, 0x00000002, 0x00000002, false },
	{ 0x28400, 0x00000008, 0x00000008, false },
	{ 0x28400, 0x00000200, 0x00000000, false },
};

static const struct cio4_mmio_step cio4_dp_typec_common_normal[] = {
	{ 0x0006c, 0x02000060, 0x00000040, false },
	{ 0x00078, 0x0000013b, 0x00000110, false },
	{ 0x0000c, 0x0000002a, 0x00000000, false },
	{ 0x0000c, 0x00010000, 0x00000000, false },
	{ 0x0000c, 0x00000100, 0x00000000, false },
	{ 0x0000c, 0x00001000, 0x00000000, false },
	{ 0x00120, 0x00000040, 0x00000000, false },
	{ 0x00120, 0x00000004, 0x00000000, false },
	{ 0x00120, 0x00000400, 0x00000000, false },
	{ 0x28400, 0x00000002, 0x00000002, false },
	{ 0x28400, 0x00000008, 0x00000008, false },
	{ 0x28400, 0x00000200, 0x00000000, false },
};

static const struct cio4_mmio_step cio4_dp_typec_common_4lane[] = {
	{ 0x0d094, 0x00080000, 0x00080000, false },
	{ 0x0d098, 0x00080000, 0x00080000, false },
	{ 0x0d0a4, 0x00800000, 0x00800000, false },
	{ 0x0d0a8, 0x00200000, 0x00200000, false },
	{ 0x1d094, 0x00080000, 0x00080000, false },
	{ 0x1d098, 0x00080000, 0x00080000, false },
	{ 0x1d0a4, 0x00800000, 0x00800000, false },
	{ 0x1d0a8, 0x00200000, 0x00200000, false },
	{ 0x00800, 0x00000200, 0x00000000, false },
	{ 0x00818, 0x00003000, 0x00003000, false },
	{ 0x03888, 0x0000000c, 0x00000004, false },
	{ 0x28004, 0x00000008, 0x00000008, false },
	{ 0x03adc, 0x000001d0, 0x00000140, false },
	{ 0x0e0cc, 0x00380000, 0x00380000, false },
	{ 0x1e0cc, 0x00380000, 0x00380000, false },
	{ 0x0d090, 0x00380000, 0x00380000, false },
	{ 0x1d090, 0x00380000, 0x00380000, false },
	{ 0x03224, 0x00000800, 0x00000800, false },
	{ 0x03230, 0x00000007, 0x00000007, false },
	{ 0x03240, 0x00000009, 0x00000009, false },
	{ 0x032b0, 0x09800000, 0x01800000, false },
	{ 0x0006c, 0x0300006c, 0x00000048, false },
	{ 0x00078, 0x0000001e, 0x00000014, false },
	{ 0x00078, 0x00000120, 0x00000100, false },
	{ 0x0000c, 0x0000002a, 0x00000000, false },
	{ 0x28400, 0x00000002, 0x00000002, false },
	{ 0x28400, 0x00000008, 0x00000008, false },
	{ 0x28400, 0x00000200, 0x00000000, false },
};

static const struct cio4_mmio_step cio4_dp_typec_hbr2_pll[] = {
	{ 0x07000, 0x00001110, 0x00001110, false },
	{ 0x03234, 0x00000001, 0x00000000, false },
	{ 0x03080, 0xffffffff, 0x1e0e01c2, false },
	{ 0x03084, 0x0fffffff, 0x07fffffe, false },
	{ 0x03088, 0x007fffff, 0x00554800, false },
	{ 0x03208, 0x001f0000, 0x00070000, false },
	{ 0x03218, 0x00000001, 0x00000001, false },
	{ 0x03200, 0x00000aaa, 0x00000aaa, false },
	{ 0x01030, 0x00004000, 0x00004000, false },
	{ 0x01018, 0x00002000, 0x00002000, false },
	{ 0x0101c, 0x00000007, 0x00000007, false },
	{ 0x0101c, 0x00000008, 0x00000008, false },
	{ 0x0102c, 0x0000011f, 0x0000011f, true },
	{ 0x0101c, 0x00000008, 0x00000000, false },
	{ 0x0102c, 0x00000100, 0x00000000, true },
	{ 0x07034, 0x00000008, 0x00000008, true },
};

static const struct cio4_mmio_step cio4_dp_typec_hbr2_tx[] = {
	{ 0x0f044, 0x0aafa880, 0x0aafa800, false },
	{ 0x0f044, 0x01000000, 0x01000000, false },
	{ 0x0f044, 0x04000000, 0x04000000, false },
	{ 0x0f044, 0x00000300, 0x00000300, false },
	{ 0x0f044, 0x00068000, 0x00000000, false },
	{ 0x0e100, 0x00100000, 0x00100000, false },
	{ 0x0e104, 0x20000000, 0x20000000, false },
	{ 0x0e100, 0x00001f81, 0x00000001, false },
	{ 0x0f044, 0x00100000, 0x00100000, false },
	{ 0x0f044, 0x00400000, 0x00400000, false },
	{ 0x0f004, 0x02000000, 0x02000000, false },
	{ 0x0f004, 0x30000000, 0x30000000, false },
	{ 0x0f00c, 0x04000000, 0x04000000, false },
	{ 0x0f008, 0x00000002, 0x00000002, false },
	{ 0x0f010, 0x00000600, 0x00000600, false },
	{ 0x0f01c, 0x00800000, 0x00800000, false },
	{ 0x0c0f4, 0x00003000, 0x00003000, false },
	{ 0x09188, 0x00000001, 0x00000001, false },
	{ 0x091d4, 0x00000300, 0x00000300, false },
	{ 0x0c024, 0x003f0000, 0x002a0000, false },
	{ 0x0c078, 0x00080000, 0x00080000, false },
	{ 0x0c07c, 0x00000080, 0x00000080, false },
	{ 0x0c084, 0x0000c000, 0x00008000, false },
	{ 0x0c0d4, 0x00400000, 0x00400000, false },
	{ 0x0c0d8, 0x00000300, 0x00000200, false },
	{ 0x0c040, 0x00000800, 0x00000800, false },
	{ 0x0c048, 0x00000400, 0x00000400, false },
	{ 0x0c028, 0x0019c020, 0x0011c020, false },
	{ 0x0c02c, 0x000000b0, 0x000000b0, false },
	{ 0x0c028, 0x00000800, 0x00000800, false },
	{ 0x0c028, 0x000001c0, 0x00000180, false },
};

static const struct cio4_mmio_step cio4_dp_typec_hbr2_post[] = {
	{ 0x091d0, 0x00000001, 0x00000001, false },
	{ 0x091d0, 0x00000002, 0x00000002, false },
	{ 0x0c040, 0x00030000, 0x00030000, false },
	{ 0x0c040, 0x00008000, 0x00008000, false },
	{ 0x0c028, 0x00001010, 0x00001010, false },
	{ 0x0c028, 0x00000200, 0x00000200, false },
	{ 0x0c028, 0x00001000, 0x00000000, false },
	{ 0x0c024, 0x30000000, 0x30000000, false },
	{ 0x0c024, 0xc0000000, 0xc0000000, false },
	{ 0x0c028, 0x00000400, 0x00000400, false },
	{ 0x0c028, 0x00000200, 0x00000000, false },
	{ 0x0c028, 0x00000400, 0x00000000, false },
	{ 0x0c044, 0x18000000, 0x18000000, false },
	{ 0x0c040, 0x00000020, 0x00000020, false },
	{ 0x0c044, 0x40000000, 0x40000000, false },
	{ 0x0c044, 0x06000000, 0x06000000, false },
	{ 0x0c040, 0x00004000, 0x00000000, false },
	{ 0x0d0ac, 0x20000000, 0x20000000, false },
	{ 0x0d0a8, 0x00001f81, 0x00000001, false },
	{ 0x0d018, 0x00000028, 0x00000020, false },
};

static const struct cio4_mmio_step cio4_usb4_start_steps[] = {
	{ 0x0006c, 0x0000007f, 0x00000002, false },
	{ 0x00078, 0x0000001e, 0x00000000, false },
	{ 0x0000c, 0x0000002a, 0x00000000, false },
	{ 0x00010, BIT(4), BIT(4), false },
	{ 0x00010, BIT(6), BIT(6), false },
	{ 0x00010, BIT(0), BIT(0), false },
	{ 0x00010, BIT(2), BIT(2), false },
	{ 0x0000c, BIT(10), BIT(10), false },
	{ 0x0000c, BIT(23), BIT(23), true },
	{ 0x0000c, BIT(6), BIT(6), false },
	{ 0x0000c, BIT(24), BIT(24), true },
	{ 0x0000c, BIT(14), 0, false },
	{ 0x00120, BIT(6) | BIT(2) | BIT(10), 0, false },
	{ 0x00010, BIT(5), BIT(5), false },
	{ 0x00010, BIT(7), BIT(7), false },
	{ 0x00010, BIT(1), BIT(1), false },
	{ 0x00010, BIT(3), BIT(3), false },
	{ 0x0000c, BIT(11), BIT(11), false },
	{ 0x0000c, BIT(7), BIT(7), false },
	{ 0x0000c, BIT(15), 0, false },
	{ 0x00120, BIT(7) | BIT(3) | BIT(11), 0, false },
};

static const struct cio4_mmio_step cio4_usb4_stop_steps[] = {
	{ 0x0000c, BIT(14), BIT(14), false },
	{ 0x0000c, BIT(6), 0, false },
	{ 0x0000c, BIT(24), 0, true },
	{ 0x0000c, BIT(10), 0, false },
	{ 0x00010, BIT(0), 0, false },
	{ 0x00010, BIT(4), 0, false },
	{ 0x0000c, BIT(23), 0, true },
	{ 0x0000c, BIT(15), BIT(15), false },
	{ 0x0000c, BIT(7), 0, false },
	{ 0x0000c, BIT(11), 0, false },
	{ 0x00010, BIT(1), 0, false },
	{ 0x00010, BIT(5), 0, false },
};

static const struct cio4_mmio_step cio4_usb3_start_common_steps[] = {
	{ 0x00800, BIT(9), 0, false },
	{ 0x00818, 0x3000, 0x3000, false },
	{ 0x03888, 0xc, 0x4, false },
	{ 0x28004, BIT(3), BIT(3), false },
	{ 0x03adc, 0x1d0, 0x140, false },
	{ 0x0e0cc, 0x380000, 0x380000, false },
	{ 0x1e0cc, 0x380000, 0x380000, false },
	{ 0x0d090, 0x380000, 0x380000, false },
	{ 0x1d090, 0x380000, 0x380000, false },
};

static const struct cio4_mmio_step cio4_usb3_start_normal_steps[] = {
	{ 0x0006c, 0x0300006c, 0x01000044, false },
	{ 0x00078, 0x0002233e, 0x00000110, false },
	{ 0x0000c, 0x2a, 0, false },
	{ 0x00010, BIT(0), 0, false },
	{ 0x00010, BIT(2), 0, false },
	{ 0x0000c, BIT(16), 0, false },
	{ 0x0000c, BIT(8), 0, false },
	{ 0x0000c, BIT(12), 0, false },
	{ 0x00120, BIT(6), 0, false },
	{ 0x00120, BIT(2), 0, false },
	{ 0x00120, BIT(10), 0, false },
};

static const struct cio4_mmio_step cio4_usb3_start_reverse_steps[] = {
	{ 0x0006c, 0x0300006c, 0x02000028, false },
	{ 0x00078, 0x0002233e, 0x00000110, false },
	{ 0x0000c, 0x2a, 0, false },
	{ 0x00010, BIT(1), 0, false },
	{ 0x00010, BIT(3), 0, false },
	{ 0x0000c, BIT(17), 0, false },
	{ 0x0000c, BIT(9), 0, false },
	{ 0x0000c, BIT(13), 0, false },
	{ 0x00120, BIT(7), 0, false },
	{ 0x00120, BIT(3), 0, false },
	{ 0x00120, BIT(11), 0, false },
};

static const u32 cio4_fabric_ungate[] = {
	0x010, 0x024, 0x038, 0x048, 0x058, 0x068, 0x074, 0x08c,
	0x09c, 0x0a8, 0x0b8, 0x0c8, 0x0e0, 0x0ec, 0x0f8, 0x108,
	0x110, 0x118, 0x128, 0x134, 0x144, 0x154, 0x15c, 0x16c,
	0x17c, 0x18c,
};

static int cio4_apply_steps_offset(struct apple_cio4 *cio4,
				   const struct cio4_mmio_step *steps,
				   size_t count, u32 offset)
{
	u32 value;
	int ret;

	for (size_t i = 0; i < count; i++) {
		const struct cio4_mmio_step *step = &steps[i];
		u32 reg = step->reg + offset;

		if (step->wait) {
			ret = readl_poll_timeout(cio4->regs.core + reg, value,
						 (value & step->mask) == step->value,
						 1, 10000);
			if (ret) {
				dev_err(cio4->dev,
					"CIO4 register %#x timeout (%#x, mask %#x, expected %#x)\n",
					reg, value, step->mask, step->value);
				return ret;
			}
		} else {
			core_mask32(cio4, reg, step->mask, step->value);
		}
	}

	return 0;
}

static int cio4_apply_steps(struct apple_cio4 *cio4,
			    const struct cio4_mmio_step *steps, size_t count)
{
	return cio4_apply_steps_offset(cio4, steps, count, 0);
}

/* RTKit lifecycle callbacks */
static int cio4_shmem_setup(void *cookie, struct apple_rtkit_shmem *bfr)
{
	struct apple_cio4 *cio4 = cookie;
	u64 offset;

	if (bfr->iova < CIO4_SRAM_IOVA_BASE)
		return -EFAULT;
	offset = bfr->iova - CIO4_SRAM_IOVA_BASE;
	if (offset > resource_size(cio4->res.sram) ||
	    bfr->size > resource_size(cio4->res.sram) - offset)
		return -EFAULT;
	bfr->iomem = cio4->regs.sram + offset;
	bfr->is_mapped = true;
	return 0;
}

static bool cio4_control_rx(void *cookie, u8 endpoint, u64 message)
{
	struct apple_cio4 *cio4 = cookie;

	if (endpoint != CIO4_CONTROL_EP ||
	    (message & CIO4_CONTROL_DRAIN_ACK_MASK) != CIO4_CONTROL_DRAIN_ACK)
		return false;

	/* Repeated hotplug replies carry a running drain count in the low word. */
	dev_dbg(cio4->dev, "CIO4 drain acknowledged, count %u\n", (u32)message);
	complete(&cio4->drain_completion);
	return true;
}

static const struct apple_rtkit_ops cio4_rtkit_ops = {
	.shmem_setup = cio4_shmem_setup,
	.recv_message_early = cio4_control_rx,
};

/* Multi-domain power sequencing */
static int cio4_domain_on(struct apple_cio4 *cio4, unsigned int i)
{
	struct dev_pm_domain_list *list = cio4->pd_list;
	struct device_link *link;

	link = device_link_add(cio4->dev, list->pd_devs[i],
			       DL_FLAG_STATELESS | DL_FLAG_PM_RUNTIME | DL_FLAG_RPM_ACTIVE);
	if (!link)
		return -ENODEV;
	list->pd_links[i] = link;
	return 0;
}

static void cio4_domain_off(struct apple_cio4 *cio4, unsigned int i)
{
	struct device_link **link = &cio4->pd_list->pd_links[i];

	if (*link)
		device_link_del(*link);
	*link = NULL;
}

static int cio4_power_off(struct apple_cio4 *cio4)
{
	struct dev_pm_domain_list *list = cio4->pd_list;
	void __iomem *power = cio4->regs.power;
	struct device *mxwrap = list->pd_devs[CIO4_PD_PHYMXWRAP];
	bool suspended;
	u32 value;
	int ret;

	if (!cio4->powered)
		return 0;

	/* Stop the coprocessor, power down PHYMXWRAP, then gate analog rails. */
	if (list->pd_links[CIO4_PD_PHYMXWRAP]) {
		if (cio4->regs.cpu)
			writel(~(u32)BIT(4), cio4->regs.cpu + CIO4_CPU_RESET);
		cio4_domain_off(cio4, CIO4_PD_PHYMXWRAP);
		pm_runtime_barrier(mxwrap);
		ret = read_poll_timeout(pm_runtime_suspended, suspended, suspended,
					1000, 500000, false, mxwrap);
		if (ret)
			return dev_err_probe(cio4->dev, ret, "PHYMXWRAP failed to power down\n");
	}

	set32(power + cio4->hw->iso_reg, BIT(0));
	clear32(power + CIO4_POWER_CTRL, BIT(4));
	clear32(power + CIO4_POWER_CTRL, BIT(3));
	set32(power + CIO4_POWER_CTRL, BIT(2));
	clear32(power + CIO4_POWER_CTRL, BIT(1));
	ret = readl_poll_timeout(power + CIO4_POWER_STAT, value, !(value & BIT(1)), 1, 10000);
	if (ret)
		return ret;
	clear32(power + CIO4_POWER_CTRL, BIT(0));
	ret = readl_poll_timeout(power + CIO4_POWER_STAT, value, !(value & BIT(0)), 1, 10000);
	if (ret)
		return ret;
	writel(0, power + CIO4_POWER_ORIENT);

	for (int i = list->num_pds - 1; i >= 0; i--)
		cio4_domain_off(cio4, i);
	cio4->powered = false;
	return 0;
}

static int cio4_power_on(struct apple_cio4 *cio4, bool for_dp)
{
	void __iomem *power = cio4->regs.power;
	u32 value;
	int ret;

	if (!for_dp && cio4->powered)
		return -EBUSY;

	if (!cio4->powered) {
		/* Hold common/APB supplies while PHYMXWRAP is still in reset. */
		for (unsigned int i = 0; i < cio4->pd_list->num_pds; i++) {
			if (i == CIO4_PD_PHYMXWRAP)
				continue;
			ret = cio4_domain_on(cio4, i);
			if (ret)
				goto err_domains;
		}
		cio4->powered = true;
	}

	set32(power + CIO4_POWER_CTRL, BIT(0));
	ret = readl_poll_timeout(power + CIO4_POWER_STAT, value, value & BIT(0), 1, 10000);
	if (ret) {
		dev_err(cio4->dev,
			"CIO4 power BIT(0) timeout: ctrl=%#x sts=%#x orient=%#x iso=%#x\n",
			readl(power + CIO4_POWER_CTRL), value,
			readl(power + CIO4_POWER_ORIENT),
			readl(power + cio4->hw->iso_reg));
		goto err_power;
	}

	set32(power + CIO4_POWER_CTRL, BIT(1));
	ret = readl_poll_timeout(power + CIO4_POWER_STAT, value, value & BIT(1), 1, 10000);
	if (ret) {
		dev_err(cio4->dev,
			"CIO4 power BIT(1) timeout: ctrl=%#x sts=%#x orient=%#x iso=%#x\n",
			readl(power + CIO4_POWER_CTRL), value,
			readl(power + CIO4_POWER_ORIENT),
			readl(power + cio4->hw->iso_reg));
		goto err_power;
	}

	clear32(power + CIO4_POWER_CTRL, BIT(2));
	if (!cio4->pd_list->pd_links[CIO4_PD_PHYMXWRAP]) {
		ret = cio4_domain_on(cio4, CIO4_PD_PHYMXWRAP);
		if (ret)
			goto err_power;
	}

	clear32(power + cio4->hw->iso_reg, BIT(0));
	set32(power + CIO4_POWER_CTRL, BIT(3));

	if (for_dp) {
		for (size_t i = 0; i < ARRAY_SIZE(cio4_fabric_ungate); i++)
			clear32(cio4->regs.fabric + cio4_fabric_ungate[i], BIT(15));
		set32(cio4->regs.common + 8, BIT(0));
	} else {
		apple_tunable_apply(cio4->regs.fabric, cio4->tunables.fabric);
		apple_tunable_apply(cio4->regs.common, cio4->tunables.common);
	}

	return 0;

err_power:
	cio4_power_off(cio4);
	return ret;
err_domains:
	for (int i = cio4->pd_list->num_pds - 1; i >= 0; i--)
		cio4_domain_off(cio4, i);
	return ret;
}

static int cio4_disable(struct apple_cio4 *cio4)
{
	int ret;

	if (cio4->running) {
		ret = cio4_apply_steps(cio4, cio4_usb4_stop_steps,
				       ARRAY_SIZE(cio4_usb4_stop_steps));
		if (ret)
			return ret;

		reinit_completion(&cio4->drain_completion);
		ret = apple_rtkit_send_message(cio4->rtk, CIO4_CONTROL_EP,
					       CIO4_CONTROL_DRAIN, NULL, false);
		if (ret)
			return ret;

		ret = apple_rtkit_idle(cio4->rtk);
		if (ret)
			return ret;

		if (!wait_for_completion_timeout(&cio4->drain_completion,
						 msecs_to_jiffies(500)))
			return -ETIMEDOUT;

		apple_rtkit_free(cio4->rtk);
		cio4->rtk = NULL;
		cio4->running = false;
	}

	cio4->mode = APPLE_CIO4_MODE_OFF;
	cio4->dp_link_rate = CIO4_DP_LINK_RATE_IDLE;
	return cio4_power_off(cio4);
}

static int cio4_start_rtkit_mode(struct apple_cio4 *cio4, enum cio4_mode mode)
{
	int ret;

	if (cio4->running && cio4->mode == mode)
		return apple_rtkit_is_running(cio4->rtk) ? 0 : -EIO;

	ret = cio4_power_on(cio4, false);
	if (ret)
		return ret;

	apple_tunable_apply(cio4->regs.core, cio4->tunables.analog);

	if (mode == APPLE_CIO4_MODE_USB3) {
		const struct cio4_mmio_step *orient = cio4->swap_lanes ?
			cio4_usb3_start_reverse_steps : cio4_usb3_start_normal_steps;
		size_t orient_len = cio4->swap_lanes ?
			ARRAY_SIZE(cio4_usb3_start_reverse_steps) :
			ARRAY_SIZE(cio4_usb3_start_normal_steps);

		ret = cio4_apply_steps(cio4, cio4_usb3_start_common_steps,
				       ARRAY_SIZE(cio4_usb3_start_common_steps));
		if (!ret)
			ret = cio4_apply_steps(cio4, orient, orient_len);
	} else {
		ret = cio4_apply_steps(cio4, cio4_usb4_start_steps,
				       ARRAY_SIZE(cio4_usb4_start_steps));
	}
	if (ret)
		goto err_power;

	/* core+0x78 bit0 and power+0x8 bit1 track cable orientation. */
	core_mask32(cio4, 0x78, BIT(0), cio4->swap_lanes ? BIT(0) : 0);
	if (mode == APPLE_CIO4_MODE_USB3)
		mask32(cio4->regs.power + CIO4_POWER_ORIENT, BIT(1),
		       cio4->swap_lanes ? BIT(1) : 0);

	cio4->rtk = apple_rtkit_init(cio4->dev, cio4, NULL, 0, &cio4_rtkit_ops);
	if (IS_ERR(cio4->rtk)) {
		ret = PTR_ERR(cio4->rtk);
		cio4->rtk = NULL;
		goto err_power;
	}

	set32(cio4->regs.cpu + CIO4_CPU_CTRL, BIT(0));
	writel(BIT(4), cio4->regs.cpu + CIO4_CPU_RESET);

	ret = apple_rtkit_boot(cio4->rtk);
	if (ret)
		goto err_rtkit;

	ret = apple_rtkit_start_ep_implicit(cio4->rtk, CIO4_CONTROL_EP);
	if (ret)
		goto err_rtkit;

	cio4->running = true;
	set32(cio4->regs.power + CIO4_POWER_CTRL, BIT(4));
	cio4->mode = mode;
	dev_dbg(cio4->dev, "CIO4 %s firmware ready (orientation %s)\n",
		mode == APPLE_CIO4_MODE_USB3 ? "USB3" : "USB4",
		cio4->swap_lanes ? "reverse" : "normal");
	return 0;

err_rtkit:
	apple_rtkit_free(cio4->rtk);
	cio4->rtk = NULL;
err_power:
	cio4_power_off(cio4);
	return dev_err_probe(cio4->dev, ret, "CIO4 PHY startup failed\n");
}

/* CIO4 DisplayPort bring-up & link rate configuration */
static int cio4_dp_enable(struct apple_cio4 *cio4, enum cio4_mode target_mode)
{
	int ret;

	if (cio4->mode == target_mode)
		return 0;

	if (!cio4->fixed_dp && cio4->powered) {
		ret = cio4_disable(cio4);
		if (ret)
			return ret;
	}

	ret = cio4_power_on(cio4, true);
	if (ret)
		return ret;

	if (cio4->fixed_dp) {
		ret = cio4_apply_steps(cio4, cio4_dp_fixed_common,
				       ARRAY_SIZE(cio4_dp_fixed_common));
		if (!ret)
			set32(cio4->regs.power + CIO4_POWER_CTRL, BIT(4));
	} else if (target_mode == APPLE_CIO4_MODE_DP) {
		apple_tunable_apply(cio4->regs.fabric, cio4->tunables.fabric);
		apple_tunable_apply(cio4->regs.common, cio4->tunables.common);
		apple_tunable_apply(cio4->regs.core, cio4->tunables.analog);
		ret = cio4_apply_steps(cio4, cio4_dp_typec_common_4lane,
				       ARRAY_SIZE(cio4_dp_typec_common_4lane));
		if (!ret) {
			set32(cio4->regs.power + CIO4_POWER_CTRL, BIT(4));
			if (cio4->hw->has_dp_power_enable_regs) {
				writel(0, cio4->regs.power + CIO4_POWER_DP_EN0_T6050);
				writel(1, cio4->regs.power + CIO4_POWER_DP_EN1_T6050);
			}
		}
	} else {
		const struct cio4_mmio_step *orient = cio4->swap_lanes ?
			cio4_dp_typec_common_reverse : cio4_dp_typec_common_normal;
		size_t orient_len = cio4->swap_lanes ?
			ARRAY_SIZE(cio4_dp_typec_common_reverse) :
			ARRAY_SIZE(cio4_dp_typec_common_normal);

		apple_tunable_apply(cio4->regs.fabric, cio4->tunables.fabric);
		apple_tunable_apply(cio4->regs.common, cio4->tunables.common);
		apple_tunable_apply(cio4->regs.core, cio4->tunables.analog);
		ret = cio4_apply_steps(cio4, cio4_dp_typec_common_base,
				       ARRAY_SIZE(cio4_dp_typec_common_base));
		if (!ret)
			ret = cio4_apply_steps(cio4, orient, orient_len);
		if (!ret) {
			mask32(cio4->regs.power + CIO4_POWER_ORIENT, BIT(1),
			       cio4->swap_lanes ? BIT(1) : 0);
			set32(cio4->regs.power + CIO4_POWER_CTRL, BIT(4));
			if (cio4->hw->has_dp_power_enable_regs) {
				writel(0, cio4->regs.power + CIO4_POWER_DP_EN0_T6050);
				writel(1, cio4->regs.power + CIO4_POWER_DP_EN1_T6050);
			}
		}
	}

	if (!ret) {
		cio4->mode = target_mode;
		cio4->dp_link_rate = CIO4_DP_LINK_RATE_IDLE;
		dev_dbg(cio4->dev, "CIO4 DP enabled (mode=%d fixed=%u swap=%u)\n",
			target_mode, cio4->fixed_dp, cio4->swap_lanes);
	}
	return ret;
}

static int cio4_dp_apply_typec_hbr2(struct apple_cio4 *cio4, bool four_lane)
{
	/*
	 * TODO: Decode these bank-0 / bank-1 HBR2 lane-power MMIO step arrays
	 * into named register/bitfield macros before upstreaming.
	 * Note: 0x00120[17:16] and 0x0000c[24:23] reflect bank 0 only.
	 */
	static const struct cio4_mmio_step bank0_pre[] = {
		{ 0x0c03c, 0x00010000, 0x00010000, false },
		{ 0x07000, 0x0000000c, 0x0000000c, false },
		{ 0x00120, 0x00000010, 0x00000010, false },
		{ 0x00120, 0x00010000, 0x00010000, true },
		{ 0x00120, 0x00000001, 0x00000001, false },
		{ 0x00120, 0x00030000, 0x00030000, true },
		{ 0x00120, 0x00000100, 0x00000000, false },
		{ 0x00120, 0x00030000, 0x00030000, true },
	};
	static const struct cio4_mmio_step bank1_pre[] = {
		{ 0x1c03c, 0x00010000, 0x00010000, false },
		{ 0x07000, 0x0000000c, 0x0000000c, false },
		{ 0x00120, 0x00000020, 0x00000020, false },
		{ 0x00120, 0x00000002, 0x00000002, false },
		{ 0x00120, 0x00000200, 0x00000000, false },
	};
	static const struct cio4_mmio_step bank0_mid[] = {
		{ 0x00010, 0x00000010, 0x00000010, false },
		{ 0x00010, 0x00000040, 0x00000040, false },
		{ 0x00010, 0x00000001, 0x00000001, false },
		{ 0x00010, 0x00000004, 0x00000004, false },
		{ 0x0000c, 0x00000400, 0x00000400, false },
		{ 0x0000c, 0x00800000, 0x00800000, true },
		{ 0x0000c, 0x00000040, 0x00000040, false },
		{ 0x0000c, 0x01800000, 0x01800000, true },
		{ 0x0000c, 0x00004000, 0x00000000, false },
		{ 0x0000c, 0x01800000, 0x01800000, true },
	};
	static const struct cio4_mmio_step bank1_mid[] = {
		{ 0x00010, 0x00000020, 0x00000020, false },
		{ 0x00010, 0x00000080, 0x00000080, false },
		{ 0x00010, 0x00000002, 0x00000002, false },
		{ 0x00010, 0x00000008, 0x00000008, false },
		{ 0x0000c, 0x00000800, 0x00000800, false },
		{ 0x0000c, 0x00000080, 0x00000080, false },
		{ 0x0000c, 0x00008000, 0x00000000, false },
	};
	static const struct cio4_mmio_step finish[] = {
		{ 0x07000, 0x00000001, 0x00000000, false },
	};
	unsigned int bank = cio4->swap_lanes ? 0 : 1;
	u32 off = bank * 0x10000;
	const struct cio4_mmio_step *pre = bank ? bank1_pre : bank0_pre;
	size_t pre_len = bank ? ARRAY_SIZE(bank1_pre) : ARRAY_SIZE(bank0_pre);
	const struct cio4_mmio_step *mid = bank ? bank1_mid : bank0_mid;
	size_t mid_len = bank ? ARRAY_SIZE(bank1_mid) : ARRAY_SIZE(bank0_mid);
	int ret;

	ret = cio4_apply_steps(cio4, cio4_dp_typec_hbr2_pll,
			       ARRAY_SIZE(cio4_dp_typec_hbr2_pll));
	if (four_lane) {
		if (!ret)
			ret = cio4_apply_steps(cio4, bank0_pre, ARRAY_SIZE(bank0_pre));
		if (!ret)
			ret = cio4_apply_steps_offset(cio4, cio4_dp_typec_hbr2_tx,
						      ARRAY_SIZE(cio4_dp_typec_hbr2_tx), 0);
		if (!ret)
			ret = cio4_apply_steps(cio4, bank0_mid, ARRAY_SIZE(bank0_mid));
		if (!ret)
			ret = cio4_apply_steps_offset(cio4, cio4_dp_typec_hbr2_post,
						      ARRAY_SIZE(cio4_dp_typec_hbr2_post), 0);
		if (!ret)
			ret = cio4_apply_steps(cio4, bank1_pre, ARRAY_SIZE(bank1_pre));
		if (!ret)
			ret = cio4_apply_steps_offset(cio4, cio4_dp_typec_hbr2_tx,
						      ARRAY_SIZE(cio4_dp_typec_hbr2_tx), 0x10000);
		if (!ret)
			ret = cio4_apply_steps(cio4, bank1_mid, ARRAY_SIZE(bank1_mid));
		if (!ret)
			ret = cio4_apply_steps_offset(cio4, cio4_dp_typec_hbr2_post,
						      ARRAY_SIZE(cio4_dp_typec_hbr2_post), 0x10000);
	} else {
		if (!ret)
			ret = cio4_apply_steps(cio4, pre, pre_len);
		if (!ret)
			ret = cio4_apply_steps_offset(cio4, cio4_dp_typec_hbr2_tx,
						      ARRAY_SIZE(cio4_dp_typec_hbr2_tx), off);
		if (!ret)
			ret = cio4_apply_steps(cio4, mid, mid_len);
		if (!ret)
			ret = cio4_apply_steps_offset(cio4, cio4_dp_typec_hbr2_post,
						      ARRAY_SIZE(cio4_dp_typec_hbr2_post), off);
	}
	if (!ret)
		ret = cio4_apply_steps(cio4, finish, ARRAY_SIZE(finish));
	return ret;
}

/* CIO4 USB3 BIST handoff + PIPE handler */
static int cio4_usb3_bist_handoff(struct apple_cio4 *cio4)
{
	u32 reg;
	int ret;

	core_set32(cio4, CIO4_BIST_CFG1, CIO4_BIST_CFG1_CLOCK_EN);
	writel(CIO4_BIST_OV1_PIPE_RESET_N_OV | FIELD_PREP(CIO4_BIST_OV1_PWR_DOWN_OV, 2),
	       cio4->regs.core + CIO4_BIST_OV1);
	writel(CIO4_BIST_OV2_RESET_N_OV | CIO4_BIST_OV2_PWR_DOWN_OV,
	       cio4->regs.core + CIO4_BIST_OV2);

	core_set32(cio4, CIO4_BIST_CFG1, CIO4_BIST_CFG1_USB_EN);
	ret = readl_poll_timeout(cio4->regs.core + CIO4_BIST_CFG1, reg,
				 reg & CIO4_BIST_CFG1_USB_EN, 10, CIO4_BIST_TIMEOUT_US);
	if (ret) {
		dev_warn(cio4->dev, "Timed out waiting for CIO4 usb_en\n");
		goto out;
	}
	core_clear32(cio4, CIO4_BIST_CFG1, CIO4_BIST_CFG1_USB_EN);
	ret = readl_poll_timeout(cio4->regs.core + CIO4_BIST_STATUS2, reg,
				 !(reg & CIO4_BIST_STATUS2_BUSY), 10, CIO4_BIST_TIMEOUT_US);
	if (ret) {
		dev_warn(cio4->dev, "Timed out waiting for CIO4 BIST busy\n");
		goto out;
	}

	core_set32(cio4, CIO4_BIST_CFG2, CIO4_BIST_CFG2_STATUS_RE);
	udelay(10);
	core_clear32(cio4, CIO4_BIST_CFG2, CIO4_BIST_CFG2_STATUS_RE);
	core_mask32(cio4, CIO4_BIST_OV1, CIO4_BIST_OV1_PWR_DOWN_OV,
		    FIELD_PREP(CIO4_BIST_OV1_PWR_DOWN_OV, 3));

	udelay(10);
	core_set32(cio4, CIO4_BIST_CFG1, CIO4_BIST_CFG1_USB_EN);
	ret = readl_poll_timeout(cio4->regs.core + CIO4_BIST_CFG1, reg,
				 reg & CIO4_BIST_CFG1_USB_EN, 10, CIO4_BIST_TIMEOUT_US);
	if (ret) {
		dev_warn(cio4->dev, "Timed out waiting for CIO4 usb_en (2nd toggle)\n");
		goto out;
	}
	core_clear32(cio4, CIO4_BIST_CFG1, CIO4_BIST_CFG1_USB_EN);
	ret = readl_poll_timeout(cio4->regs.core + CIO4_BIST_STATUS2, reg,
				 !(reg & CIO4_BIST_STATUS2_BUSY), 10, CIO4_BIST_TIMEOUT_US);
	if (ret) {
		dev_warn(cio4->dev, "Timed out waiting for CIO4 BIST busy (2nd time)\n");
		goto out;
	}
	core_set32(cio4, CIO4_BIST_CFG2, CIO4_BIST_CFG2_STATUS_RE);
	udelay(10);
	core_clear32(cio4, CIO4_BIST_CFG2, CIO4_BIST_CFG2_STATUS_RE);

	apple_atc_pipe_clear_nonselected_reset(&cio4->pipe);

	core_clear32(cio4, CIO4_BIST_OV2,
		     CIO4_BIST_OV2_RESET_N_OV | CIO4_BIST_OV2_PWR_DOWN_OV);
	core_set32(cio4, CIO4_BIST_CFG1, CIO4_BIST_CFG1_USB_EN);
	ret = readl_poll_timeout(cio4->regs.core + CIO4_BIST_CFG1, reg,
				 reg & CIO4_BIST_CFG1_USB_EN, 10, CIO4_BIST_TIMEOUT_US);
	if (ret) {
		dev_warn(cio4->dev, "Timed out waiting for CIO4 usb_en (3rd toggle)\n");
		goto out;
	}

out:
	if (ret) {
		dev_err(cio4->dev, "CIO4 USB handoff failed: %d, status %#x\n",
			ret, readl(cio4->regs.core + CIO4_BIST_STATUS2));
		core_clear32(cio4, CIO4_BIST_OV2,
			     CIO4_BIST_OV2_RESET_N_OV | CIO4_BIST_OV2_PWR_DOWN_OV);
	}
	core_clear32(cio4, CIO4_BIST_CFG1, CIO4_BIST_CFG1_USB_EN);
	core_clear32(cio4, CIO4_BIST_CFG1, CIO4_BIST_CFG1_CLOCK_EN);
	return ret;
}

static int cio4_configure_pipe_usb3(struct apple_cio4 *cio4, bool host)
{
	struct apple_atc_pipe *pipe = &cio4->pipe;
	u32 old_override, old_values;
	int ret;

	lockdep_assert_held(&cio4->lock);

	ret = apple_atc_pipe_check(pipe);
	if (ret)
		return ret;

	if (host) {
		old_override = readl(pipe->pipehandler + PIPEHANDLER_OVERRIDE);
		old_values = readl(pipe->pipehandler + PIPEHANDLER_OVERRIDE_VALUES);
		clear32(pipe->pipehandler + PIPEHANDLER_OVERRIDE_VALUES,
			PIPEHANDLER_OVERRIDE_VAL_RXDETECT0 | PIPEHANDLER_OVERRIDE_VAL_RXDETECT1);
		set32(pipe->pipehandler + PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_RXVALID);

		ret = apple_atc_pipe_lock(pipe);
		if (ret) {
			writel(old_values, pipe->pipehandler + PIPEHANDLER_OVERRIDE_VALUES);
			writel(old_override, pipe->pipehandler + PIPEHANDLER_OVERRIDE);
			dev_err(cio4->dev, "Failed to lock pipehandler\n");
			return ret;
		}

		ret = cio4_usb3_bist_handoff(cio4);
		if (ret) {
			apple_atc_pipe_unlock(pipe);
			writel(old_values, pipe->pipehandler + PIPEHANDLER_OVERRIDE_VALUES);
			writel(old_override, pipe->pipehandler + PIPEHANDLER_OVERRIDE);
			return ret;
		}
	}

	apple_atc_pipe_set_mux(pipe, PIPEHANDLER_MUX_CTRL_DATA_USB3,
			       PIPEHANDLER_MUX_CTRL_CLK_USB3);

	clear32(pipe->pipehandler + PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_RXVALID);
	clear32(pipe->pipehandler + PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_RXDETECT);

	if (host) {
		ret = apple_atc_pipe_unlock(pipe);
		if (ret) {
			dev_warn(cio4->dev, "Failed to unlock pipehandler\n");
			return ret;
		}
	}

	return 0;
}

static int cio4_configure_pipehandler(struct apple_cio4 *cio4, bool host)
{
	int ret;

	lockdep_assert_held(&cio4->lock);

	/*
	 * CIO4 Type-C Pin D enables only the DP lanes without booting CIO4
	 * USB3 firmware; keep DWC3's PIPE interface on the dummy backend so
	 * USB2 works without touching USB3 BIST registers on a live DP PHY.
	 */
	switch (cio4->mode) {
	case APPLE_CIO4_MODE_USB3:
		ret = cio4_configure_pipe_usb3(cio4, host);
		if (!ret)
			cio4->pipe.pipehandler_up = true;
		return ret;
	case APPLE_CIO4_MODE_USB4:
		ret = apple_atc_pipe_configure_usb4(&cio4->pipe);
		if (!ret)
			cio4->pipe.pipehandler_up = true;
		return ret;
	case APPLE_CIO4_MODE_OFF:
	case APPLE_CIO4_MODE_DP:
	case APPLE_CIO4_MODE_USB3_DP:
		ret = apple_atc_pipe_configure_dummy(&cio4->pipe, false);
		if (!ret)
			cio4->pipe.pipehandler_up = false;
		return ret;
	}

	return -EINVAL;
}

/* Generic PHY ops */
static int cio4_usb2_set_mode(struct phy *phy, enum phy_mode mode, int submode)
{
	struct apple_cio4 *cio4 = phy_get_drvdata(phy);

	guard(mutex)(&cio4->lock);
	return apple_atc_usb2_set_mode(&cio4->pipe, mode);
}

static const struct phy_ops cio4_usb2_phy_ops = {
	.owner = THIS_MODULE,
	.set_mode = cio4_usb2_set_mode,
};

static int cio4_usb3_power_off(struct phy *phy)
{
	struct apple_cio4 *cio4 = phy_get_drvdata(phy);
	int ret;

	guard(mutex)(&cio4->lock);
	cio4->usb3_host_ready = false;

	ret = apple_atc_pipe_configure_dummy(&cio4->pipe, true);
	if (ret)
		dev_warn(cio4->dev, "Failed to switch pipe to dummy: %d\n", ret);
	cio4->pipe.pipehandler_up = false;

	/*
	 * DWC3 also supplies USB2 sideband while USB4 owns the PHY; its USB3
	 * power-off must only shut down CIO4 when CIO4 is in USB3 mode.
	 */
	if (cio4->mode == APPLE_CIO4_MODE_USB3)
		return cio4_disable(cio4);
	return 0;
}

static int cio4_usb3_set_mode(struct phy *phy, enum phy_mode mode, int submode)
{
	struct apple_cio4 *cio4 = phy_get_drvdata(phy);
	int ret;

	guard(mutex)(&cio4->lock);

	if (cio4->usb3_host_ready && mode == PHY_MODE_USB_HOST)
		return 0;
	if (cio4->pipe.pipehandler_up)
		return 0;

	if (cio4->fixed_usb3 && cio4->mode == APPLE_CIO4_MODE_OFF) {
		if (mode != PHY_MODE_USB_HOST)
			return -EOPNOTSUPP;
		cio4->swap_lanes = cio4->fixed_lane_swap;
		ret = cio4_start_rtkit_mode(cio4, APPLE_CIO4_MODE_USB3);
		if (ret)
			return ret;
	} else if (cio4->mode == APPLE_CIO4_MODE_USB3) {
		if (mode != PHY_MODE_USB_HOST)
			return -EOPNOTSUPP;
		ret = cio4_start_rtkit_mode(cio4, APPLE_CIO4_MODE_USB3);
		if (ret)
			return ret;
	}

	switch (mode) {
	case PHY_MODE_USB_HOST:
		ret = cio4_configure_pipehandler(cio4, true);
		if (!ret)
			cio4->usb3_host_ready = true;
		return ret;
	case PHY_MODE_USB_DEVICE:
		return cio4_configure_pipehandler(cio4, false);
	default:
		return -EINVAL;
	}
}

static const struct phy_ops cio4_usb3_phy_ops = {
	.owner = THIS_MODULE,
	.power_off = cio4_usb3_power_off,
	.set_mode = cio4_usb3_set_mode,
};

static int cio4_dpphy_set_mode(struct phy *phy, enum phy_mode mode, int submode)
{
	struct apple_cio4 *cio4 = phy_get_drvdata(phy);

	guard(mutex)(&cio4->lock);

	if (mode == PHY_MODE_DP && !submode) {
		if (cio4->mode == APPLE_CIO4_MODE_DP ||
		    cio4->mode == APPLE_CIO4_MODE_USB3_DP)
			return 0;
		return cio4_dp_enable(cio4, cio4->fixed_dp ?
				      APPLE_CIO4_MODE_DP : APPLE_CIO4_MODE_USB3_DP);
	}

	if (mode == PHY_MODE_INVALID) {
		if (cio4->powered)
			core_set32(cio4, CIO4_DP_TX_CTRL0, CIO4_DP_PMA_BYTECLK_RESET);
		cio4->mode = APPLE_CIO4_MODE_OFF;
		cio4->dp_link_rate = CIO4_DP_LINK_RATE_IDLE;
		if (cio4->fixed_dp)
			return cio4_power_off(cio4);
		return 0;
	}

	return -EINVAL;
}

static int cio4_dpphy_validate(struct phy *phy, enum phy_mode mode, int submode,
			       union phy_configure_opts *opts_)
{
	struct phy_configure_opts_dp *opts = &opts_->dp;
	struct apple_cio4 *cio4 = phy_get_drvdata(phy);

	if (mode != PHY_MODE_DP || submode != 0)
		return -EINVAL;

	if (!cio4->fixed_dp && cio4->mode == APPLE_CIO4_MODE_USB3_DP &&
	    opts->set_rate && opts->link_rate > 5400)
		opts->link_rate = 5400;

	switch (cio4->mode) {
	case APPLE_CIO4_MODE_USB3_DP:
		opts->lanes = 2;
		break;
	case APPLE_CIO4_MODE_DP:
		opts->lanes = 4;
		break;
	default:
		opts->lanes = 0;
		break;
	}

	return 0;
}

static int cio4_dpphy_configure(struct phy *phy, union phy_configure_opts *opts_)
{
	struct phy_configure_opts_dp *opts = &opts_->dp;
	struct apple_cio4 *cio4 = phy_get_drvdata(phy);
	enum cio4_dp_link_rate target_lr;
	unsigned int lanes;
	bool four_lane;
	int ret;

	guard(mutex)(&cio4->lock);

	if (cio4->mode != APPLE_CIO4_MODE_DP &&
	    cio4->mode != APPLE_CIO4_MODE_USB3_DP) {
		if (opts->set_rate && !opts->link_rate) {
			if (cio4->powered)
				core_set32(cio4, CIO4_DP_TX_CTRL0, CIO4_DP_PMA_BYTECLK_RESET);
			cio4->dp_link_rate = CIO4_DP_LINK_RATE_IDLE;
			return 0;
		}
		dev_warn(cio4->dev, "CIO4 DP configure in non-DP mode %d\n", cio4->mode);
		return -EPIPE;
	}

	four_lane = (cio4->mode == APPLE_CIO4_MODE_DP);
	lanes = four_lane ? 4 : 2;

	if (opts->set_voltages || (opts->set_lanes && opts->lanes != lanes)) {
		dev_warn(cio4->dev,
			 "CIO4 DP unsupported opts (set_voltages=%u set_lanes=%u lanes=%u expected=%u)\n",
			 opts->set_voltages, opts->set_lanes, opts->lanes, lanes);
		return -EOPNOTSUPP;
	}

	if (!opts->set_rate)
		return 0;

	if (!opts->link_rate) {
		if (cio4->powered)
			core_set32(cio4, CIO4_DP_TX_CTRL0, CIO4_DP_PMA_BYTECLK_RESET);
		cio4->dp_link_rate = CIO4_DP_LINK_RATE_IDLE;
		return 0;
	}

	if (opts->link_rate == 8100 && four_lane) {
		target_lr = CIO4_DP_LINK_RATE_HBR3;
	} else if (opts->link_rate == 5400) {
		target_lr = CIO4_DP_LINK_RATE_HBR2;
	} else {
		dev_warn(cio4->dev, "CIO4 DP unsupported link rate %u Mb/s (lanes=%u fixed=%u)\n",
			 opts->link_rate, lanes, cio4->fixed_dp);
		return -EOPNOTSUPP;
	}

	if (cio4->dp_link_rate == target_lr)
		return 0;

	dev_dbg(cio4->dev, "CIO4 DP configuring %u Mb/s (%u lanes, swap=%u, fixed=%u)\n",
		opts->link_rate, lanes, cio4->swap_lanes, cio4->fixed_dp);
	if (target_lr == CIO4_DP_LINK_RATE_HBR3)
		ret = cio4_apply_steps(cio4, cio4_dp_hbr3, ARRAY_SIZE(cio4_dp_hbr3));
	else
		ret = cio4_dp_apply_typec_hbr2(cio4, four_lane);

	if (!ret) {
		cio4->dp_link_rate = target_lr;
		dev_dbg(cio4->dev, "CIO4 DP %u Mb/s PLL locked; %u lanes configured\n",
			opts->link_rate, lanes);
	}
	return ret;
}

static const struct phy_ops cio4_dp_phy_ops = {
	.owner = THIS_MODULE,
	.configure = cio4_dpphy_configure,
	.validate = cio4_dpphy_validate,
	.set_mode = cio4_dpphy_set_mode,
};

static struct phy *cio4_phy_xlate(struct device *dev, const struct of_phandle_args *args)
{
	struct apple_cio4 *cio4 = dev_get_drvdata(dev);

	switch (args->args[0]) {
	case PHY_TYPE_USB2:
		return cio4->phys.usb2 ?: ERR_PTR(-ENODEV);
	case PHY_TYPE_USB3:
		return cio4->phys.usb3 ?: ERR_PTR(-ENODEV);
	case PHY_TYPE_DP:
		return cio4->phys.dp;
	}
	return ERR_PTR(-ENODEV);
}

static int cio4_probe_phy(struct apple_cio4 *cio4)
{
	struct {
		struct phy **phy;
		const struct phy_ops *ops;
	} phys[] = {
		{ &cio4->phys.usb2, &cio4_usb2_phy_ops },
		{ &cio4->phys.usb3, &cio4_usb3_phy_ops },
		{ &cio4->phys.dp, &cio4_dp_phy_ops },
	};

	for (int i = 0; i < ARRAY_SIZE(phys); i++) {
		if (!cio4->pipe.usb2phy && phys[i].phy != &cio4->phys.dp)
			continue;
		*phys[i].phy = devm_phy_create(cio4->dev, NULL, phys[i].ops);
		if (IS_ERR(*phys[i].phy))
			return PTR_ERR(*phys[i].phy);
		phy_set_drvdata(*phys[i].phy, cio4);
	}

	cio4->phy_provider = devm_of_phy_provider_register(cio4->dev, cio4_phy_xlate);
	return PTR_ERR_OR_ZERO(cio4->phy_provider);
}

/* DWC3 reset controller ops */
static int cio4_dwc3_reset_assert(struct reset_controller_dev *rcdev, unsigned long id)
{
	struct apple_atc_pipe *pipe = container_of(rcdev, struct apple_atc_pipe, rcdev);
	struct apple_cio4 *cio4 = container_of(pipe, struct apple_cio4, pipe);
	int ret;

	guard(mutex)(&cio4->lock);

	apple_atc_pipe_dwc3_reset_assert_hw(pipe);
	cio4->usb3_host_ready = false;

	if (pipe->pipehandler_up) {
		ret = apple_atc_pipe_configure_dummy(pipe, false);
		if (ret)
			dev_warn(cio4->dev, "Failed to switch PIPE to dummy: %d\n", ret);
		else
			pipe->pipehandler_up = false;
	}

	apple_atc_usb2_power_off(pipe);
	return 0;
}

static int cio4_dwc3_reset_deassert(struct reset_controller_dev *rcdev, unsigned long id)
{
	struct apple_atc_pipe *pipe = container_of(rcdev, struct apple_atc_pipe, rcdev);
	struct apple_cio4 *cio4 = container_of(pipe, struct apple_cio4, pipe);

	guard(mutex)(&cio4->lock);

	if (cio4->fixed_usb3 && cio4->mode == APPLE_CIO4_MODE_OFF) {
		int ret;

		cio4->swap_lanes = cio4->fixed_lane_swap;
		ret = cio4_start_rtkit_mode(cio4, APPLE_CIO4_MODE_USB3);
		if (ret)
			return ret;
	}

	apple_atc_usb2_power_on(pipe);
	set32(pipe->usb2phy + USB2PHY_SIG, USB2PHY_SIG_HOST);

	clear32(cio4->regs.pipe_clocks + CIO4_PIPE_CLK_GATE0, CIO4_PIPE_CLK_GATE_BIT);
	clear32(cio4->regs.pipe_clocks + CIO4_PIPE_CLK_GATE1, CIO4_PIPE_CLK_GATE_BIT);
	clear32(cio4->regs.pipe_clocks + CIO4_PIPE_CLK_GATE2, CIO4_PIPE_CLK_GATE_BIT);

	apple_atc_pipe_dwc3_reset_deassert_hw(pipe);
	return 0;
}

static const struct reset_control_ops cio4_dwc3_reset_ops = {
	.assert = cio4_dwc3_reset_assert,
	.deassert = cio4_dwc3_reset_deassert,
};

/* Type-C orientation switch and mode mux */
static int cio4_sw_set(struct typec_switch_dev *sw, enum typec_orientation orientation)
{
	struct apple_cio4 *cio4 = typec_switch_get_drvdata(sw);

	guard(mutex)(&cio4->lock);

	switch (orientation) {
	case TYPEC_ORIENTATION_NONE:
		return 0;
	case TYPEC_ORIENTATION_NORMAL:
		cio4->swap_lanes = false;
		return 0;
	case TYPEC_ORIENTATION_REVERSE:
		cio4->swap_lanes = true;
		return 0;
	default:
		return -EINVAL;
	}
}

static void cio4_typec_switch_unregister(void *data)
{
	typec_switch_unregister(data);
}

static int cio4_probe_switch(struct apple_cio4 *cio4)
{
	struct typec_switch_dev *sw;
	struct typec_switch_desc sw_desc = {
		.drvdata = cio4,
		.fwnode = cio4->dev->fwnode,
		.set = cio4_sw_set,
	};

	sw = typec_switch_register(cio4->dev, &sw_desc);
	if (IS_ERR(sw))
		return PTR_ERR(sw);

	return devm_add_action_or_reset(cio4->dev, cio4_typec_switch_unregister, sw);
}

static int cio4_mux_set(struct typec_mux_dev *mux, struct typec_mux_state *state)
{
	struct apple_cio4 *cio4 = typec_mux_get_drvdata(mux);

	guard(mutex)(&cio4->lock);

	if (cio4->fixed_dp) {
		if (state->mode == TYPEC_STATE_SAFE) {
			if (cio4->powered && cio4->mode == APPLE_CIO4_MODE_DP) {
				core_set32(cio4, CIO4_DP_TX_CTRL0, CIO4_DP_PMA_BYTECLK_RESET);
				cio4->dp_link_rate = CIO4_DP_LINK_RATE_IDLE;
			}
			cio4->mode = APPLE_CIO4_MODE_OFF;
			return cio4_power_off(cio4);
		}
		if (state->alt && state->alt->svid == USB_TYPEC_DP_SID &&
		    (state->mode == TYPEC_DP_STATE_C || state->mode == TYPEC_DP_STATE_E))
			return cio4_dp_enable(cio4, APPLE_CIO4_MODE_DP);
		return -EOPNOTSUPP;
	}

	if (state->mode == TYPEC_STATE_SAFE) {
		if (cio4->mode == APPLE_CIO4_MODE_DP ||
		    cio4->mode == APPLE_CIO4_MODE_USB3_DP) {
			core_set32(cio4, CIO4_DP_TX_CTRL0, CIO4_DP_PMA_BYTECLK_RESET);
			cio4->dp_link_rate = CIO4_DP_LINK_RATE_IDLE;
		}
		return cio4_disable(cio4);
	}

	if (state->mode == TYPEC_STATE_USB) {
		if (cio4->pipe.usb2phy) {
			int ret;

			if (cio4->mode != APPLE_CIO4_MODE_USB3) {
				ret = cio4_disable(cio4);
				if (ret)
					return ret;
			}
			return cio4_start_rtkit_mode(cio4, APPLE_CIO4_MODE_USB3);
		}
		return 0;
	}

	if ((!state->alt && state->mode == TYPEC_MODE_USB4) ||
	    (state->alt && state->alt->svid == USB_TYPEC_TBT_SID))
		return cio4_start_rtkit_mode(cio4, APPLE_CIO4_MODE_USB4);

	if (state->alt && state->alt->svid == USB_TYPEC_DP_SID) {
		if (state->mode == TYPEC_DP_STATE_D)
			return cio4_dp_enable(cio4, APPLE_CIO4_MODE_USB3_DP);
		if (state->mode == TYPEC_DP_STATE_C || state->mode == TYPEC_DP_STATE_E)
			return cio4_dp_enable(cio4, APPLE_CIO4_MODE_DP);
	}

	return -EOPNOTSUPP;
}

static void cio4_typec_mux_unregister(void *data)
{
	typec_mux_unregister(data);
}

static int cio4_probe_mux(struct apple_cio4 *cio4)
{
	struct typec_mux_dev *mux;
	struct typec_mux_desc mux_desc = {
		.drvdata = cio4,
		.fwnode = cio4->dev->fwnode,
		.set = cio4_mux_set,
	};

	mux = typec_mux_register(cio4->dev, &mux_desc);
	if (IS_ERR(mux))
		return PTR_ERR(mux);

	return devm_add_action_or_reset(cio4->dev, cio4_typec_mux_unregister, mux);
}

static int cio4_map_resources(struct platform_device *pdev, struct apple_cio4 *cio4)
{
	struct resource *res;

	res = platform_get_resource_byname(pdev, IORESOURCE_MEM, "core");
	cio4->regs.core = devm_ioremap_resource(&pdev->dev, res);
	if (IS_ERR(cio4->regs.core))
		return PTR_ERR(cio4->regs.core);
	cio4->res.core = res;

	cio4->regs.power = devm_platform_ioremap_resource_byname(pdev, "power");
	if (IS_ERR(cio4->regs.power))
		return PTR_ERR(cio4->regs.power);
	cio4->regs.fabric = devm_platform_ioremap_resource_byname(pdev, "fabric");
	if (IS_ERR(cio4->regs.fabric))
		return PTR_ERR(cio4->regs.fabric);
	cio4->regs.common = devm_platform_ioremap_resource_byname(pdev, "common");
	if (IS_ERR(cio4->regs.common))
		return PTR_ERR(cio4->regs.common);

	if (platform_get_resource_byname(pdev, IORESOURCE_MEM, "usb2phy")) {
		cio4->pipe.usb2phy = devm_platform_ioremap_resource_byname(pdev, "usb2phy");
		if (IS_ERR(cio4->pipe.usb2phy))
			return PTR_ERR(cio4->pipe.usb2phy);
		cio4->pipe.pipehandler = devm_platform_ioremap_resource_byname(pdev, "pipehandler");
		if (IS_ERR(cio4->pipe.pipehandler))
			return PTR_ERR(cio4->pipe.pipehandler);
		cio4->regs.pipe_clocks = devm_platform_ioremap_resource_byname(pdev, "pipe-clocks");
		if (IS_ERR(cio4->regs.pipe_clocks))
			return PTR_ERR(cio4->regs.pipe_clocks);
	}

	if (!cio4->fixed_dp) {
		cio4->regs.cpu = devm_platform_ioremap_resource_byname(pdev, "coproc");
		if (IS_ERR(cio4->regs.cpu))
			return PTR_ERR(cio4->regs.cpu);

		res = platform_get_resource_byname(pdev, IORESOURCE_MEM, "sram");
		cio4->regs.sram = devm_ioremap_resource(cio4->dev, res);
		if (IS_ERR(cio4->regs.sram))
			return PTR_ERR(cio4->regs.sram);
		cio4->res.sram = res;

		cio4->tunables.fabric = devm_apple_tunable_parse(cio4->dev, cio4->np,
			"apple,tunable-cio4-fabric",
			platform_get_resource_byname(pdev, IORESOURCE_MEM, "fabric"));
		if (IS_ERR(cio4->tunables.fabric))
			return PTR_ERR(cio4->tunables.fabric);

		cio4->tunables.common = devm_apple_tunable_parse(cio4->dev, cio4->np,
			"apple,tunable-cio4-common",
			platform_get_resource_byname(pdev, IORESOURCE_MEM, "common"));
		if (IS_ERR(cio4->tunables.common))
			return PTR_ERR(cio4->tunables.common);

		cio4->tunables.analog = devm_apple_tunable_parse(cio4->dev, cio4->np,
			"apple,tunable-cio4-analog", cio4->res.core);
		if (IS_ERR(cio4->tunables.analog))
			return PTR_ERR(cio4->tunables.analog);
	}

	return 0;
}

static int cio4_probe(struct platform_device *pdev)
{
	const struct dev_pm_domain_attach_data pd_data = {
		.pd_flags = PD_FLAG_NO_DEV_LINK,
	};
	struct device *dev = &pdev->dev;
	struct apple_cio4 *cio4;
	int ret;

	cio4 = devm_kzalloc(dev, sizeof(*cio4), GFP_KERNEL);
	if (!cio4)
		return -ENOMEM;

	cio4->hw = of_device_get_match_data(dev);
	if (!cio4->hw)
		return -EINVAL;

	cio4->dev = dev;
	cio4->np = dev->of_node;
	cio4->mode = APPLE_CIO4_MODE_OFF;
	cio4->dp_link_rate = CIO4_DP_LINK_RATE_IDLE;
	cio4->fixed_dp = device_property_read_bool(dev, "apple,fixed-dp");
	cio4->fixed_usb3 = device_property_read_bool(dev, "apple,fixed-usb3");
	cio4->fixed_lane_swap = device_property_read_bool(dev, "apple,fixed-lane-swap");

	cio4->pipe.dev = dev;
	cio4->pipe.clk_shift = cio4->hw->pipehandler_clk_shift;
	cio4->pipe.dummy_phy_en = true;
	cio4->pipe.set_default_bit = true;
	cio4->pipe.cio4_usb2_sig = true;

	mutex_init(&cio4->lock);
	init_completion(&cio4->drain_completion);
	platform_set_drvdata(pdev, cio4);

	ret = devm_pm_domain_attach_list(dev, &pd_data, &cio4->pd_list);
	if (ret < 0)
		return dev_err_probe(dev, ret, "Failed to attach CIO4 power domains\n");
	if (ret < 4 || ret > 5)
		return dev_err_probe(dev, -EINVAL,
				     "CIO4 requires four or five power domains\n");

	ret = cio4_map_resources(pdev, cio4);
	if (ret)
		return ret;

	guard(mutex)(&cio4->lock);

	if (cio4->pipe.usb2phy) {
		apple_atc_pipe_dwc3_reset_assert_hw(&cio4->pipe);
		apple_atc_usb2_power_off(&cio4->pipe);
		apple_atc_pipe_setup(&cio4->pipe);
		ret = apple_atc_pipe_register_reset(&cio4->pipe, THIS_MODULE,
						    &cio4_dwc3_reset_ops);
		if (ret)
			return dev_err_probe(dev, ret, "Failed to register DWC3 reset\n");
	}

	if (!cio4->fixed_usb3) {
		ret = cio4_probe_mux(cio4);
		if (ret)
			return dev_err_probe(dev, ret, "Failed to register Type-C mux\n");
		if (!cio4->fixed_dp) {
			ret = cio4_probe_switch(cio4);
			if (ret)
				return dev_err_probe(dev, ret,
						     "Failed to register Type-C switch\n");
		}
	}

	return cio4_probe_phy(cio4);
}

static void cio4_remove(struct platform_device *pdev)
{
	struct apple_cio4 *cio4 = platform_get_drvdata(pdev);
	int ret;

	guard(mutex)(&cio4->lock);
	ret = cio4_disable(cio4);
	if (ret && cio4->rtk) {
		dev_warn(cio4->dev, "CIO4 shutdown failed during removal: %d\n", ret);
		apple_rtkit_free(cio4->rtk);
		cio4->rtk = NULL;
	}
}

static int cio4_suspend(struct device *dev)
{
	struct apple_cio4 *cio4 = dev_get_drvdata(dev);

	guard(mutex)(&cio4->lock);

	if (pm_suspend_target_state == PM_SUSPEND_TO_IDLE &&
	    cio4->mode != APPLE_CIO4_MODE_OFF) {
		device_set_awake_path(dev);
		if (cio4->pd_list && cio4->powered) {
			for (unsigned int i = 0; i < cio4->pd_list->num_pds; i++) {
				if (cio4->pd_list->pd_links[i])
					device_set_awake_path(cio4->pd_list->pd_devs[i]);
			}
		}
	}

	return 0;
}

static DEFINE_SIMPLE_DEV_PM_OPS(cio4_pm_ops, cio4_suspend, NULL);

static const struct cio4_hw cio4_hw_t6040 = {
	.iso_reg = 0x28,
	.pipehandler_clk_shift = 3,
};

static const struct cio4_hw cio4_hw_t6050 = {
	.iso_reg = 0x2c,
	.pipehandler_clk_shift = 4,
	.has_dp_power_enable_regs = true,
};

static const struct of_device_id cio4_match[] = {
	{ .compatible = "apple,t6050-atcphy", .data = &cio4_hw_t6050 },
	{ .compatible = "apple,t6040-atcphy", .data = &cio4_hw_t6040 },
	{},
};
MODULE_DEVICE_TABLE(of, cio4_match);

static struct platform_driver cio4_driver = {
	.driver = {
		.name = "phy-apple-cio4",
		.of_match_table = cio4_match,
		.pm = pm_sleep_ptr(&cio4_pm_ops),
	},
	.probe = cio4_probe,
	.remove = cio4_remove,
};
module_platform_driver(cio4_driver);

MODULE_DESCRIPTION("Apple Silicon CIO4 Type-C / HDMI PHY driver");
MODULE_LICENSE("GPL");
