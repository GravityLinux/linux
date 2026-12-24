// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * Shared USB2 PHY, PIPE handler, and DWC3 reset helpers for Apple Type-C PHYs
 * (CIO3 / ATCPHY and CIO4).
 *
 * Copyright (C) The Asahi Linux Contributors
 * Copyright (C) Gravity Linux Contributors
 */

#ifndef _PHY_APPLE_ATC_PIPE_H
#define _PHY_APPLE_ATC_PIPE_H

#include <linux/bits.h>
#include <linux/io.h>
#include <linux/phy/phy.h>
#include <linux/reset-controller.h>
#include <linux/types.h>

struct device;
struct module;

/* PIPE handler registers */
#define PIPEHANDLER_OVERRIDE			0x00
#define PIPEHANDLER_OVERRIDE_RXVALID		BIT(0)
#define PIPEHANDLER_OVERRIDE_RXDETECT		BIT(2)

#define PIPEHANDLER_OVERRIDE_VALUES		0x04
#define PIPEHANDLER_OVERRIDE_VAL_RXDETECT0	BIT(1)
#define PIPEHANDLER_OVERRIDE_VAL_RXDETECT1	BIT(2)
#define PIPEHANDLER_OVERRIDE_VAL_PHY_STATUS	BIT(4)

#define PIPEHANDLER_MUX_CTRL			0x0c
#define PIPEHANDLER_MUX_CTRL_CLK		GENMASK(5, 3)
#define PIPEHANDLER_MUX_CTRL_DATA		GENMASK(2, 0)
#define PIPEHANDLER_MUX_CTRL_CLK_OFF		0
#define PIPEHANDLER_MUX_CTRL_CLK_USB3		1
#define PIPEHANDLER_MUX_CTRL_CLK_USB4		2
#define PIPEHANDLER_MUX_CTRL_CLK_DUMMY		4

#define PIPEHANDLER_MUX_CTRL_DATA_USB3		0
#define PIPEHANDLER_MUX_CTRL_DATA_USB4		1
#define PIPEHANDLER_MUX_CTRL_DATA_DUMMY		2

#define PIPEHANDLER_LOCK_REQ			0x10
#define PIPEHANDLER_LOCK_ACK			0x14
#define PIPEHANDLER_LOCK_EN			BIT(0)

#define PIPEHANDLER_AON_GEN			0x1c
#define PIPEHANDLER_AON_GEN_DWC3_FORCE_CLAMP_EN	BIT(4)
#define PIPEHANDLER_AON_GEN_DWC3_RESET_N	BIT(0)

#define PIPEHANDLER_NONSELECTED_OVERRIDE	0x20
#define PIPEHANDLER_NATIVE_RESET		BIT(12)
#define PIPEHANDLER_DUMMY_PHY_EN		BIT(15)
#define PIPEHANDLER_NATIVE_POWER_DOWN		GENMASK(3, 0)

#define PIPEHANDLER_DEFAULT			0x44
#define PIPEHANDLER_DEFAULT_UNK2		BIT(2)

#define PIPEHANDLER_LOCK_ACK_TIMEOUT_US		1000

/* PIPE clock gate registers (T6040/T8142/T6050) */
#define PIPE_CLK_GATE0				0x08
#define PIPE_CLK_GATE1				0x14
#define PIPE_CLK_GATE2				0x20
#define PIPE_CLK_GATE_BIT			BIT(15)

/* USB2 PHY registers */
#define USB2PHY_USBCTL				0x00
#define USB2PHY_USBCTL_USB_MODE			0x7
#define USB2PHY_USBCTL_RUN			2
#define USB2PHY_USBCTL_ISOLATION		4

#define USB2PHY_CTL				0x04
#define USB2PHY_CTL_RESET			BIT(0)
#define USB2PHY_CTL_PORT_RESET			BIT(1)
#define USB2PHY_CTL_APB_RESET_N			BIT(2)
#define USB2PHY_CTL_SIDDQ			BIT(3)

#define USB2PHY_SIG				0x08
#define USB2PHY_SIG_VBUSDET_FORCE_VAL		BIT(0)
#define USB2PHY_SIG_VBUSDET_FORCE_EN		BIT(1)
#define USB2PHY_SIG_VBUSVLDEXT_FORCE_VAL	BIT(2)
#define USB2PHY_SIG_VBUSVLDEXT_FORCE_EN		BIT(3)
#define USB2PHY_SIG_HOST			(7 << 12)

#define USB2PHY_MISCTUNE			0x1c
#define USB2PHY_MISCTUNE_APBCLK_GATE_OFF	BIT(29)
#define USB2PHY_MISCTUNE_REFCLK_GATE_OFF	BIT(30)

static inline void mask32(void __iomem *reg, u32 mask, u32 set)
{
	u32 value = readl(reg);

	value &= ~mask;
	value |= set;
	writel(value, reg);
}

static inline void set32(void __iomem *reg, u32 set)
{
	mask32(reg, 0, set);
}

static inline void clear32(void __iomem *reg, u32 clear)
{
	mask32(reg, clear, 0);
}

struct apple_atc_pipe {
	struct device *dev;
	void __iomem *usb2phy;
	void __iomem *pipehandler;
	struct reset_controller_dev rcdev;

	bool usb2_up;
	bool pipehandler_up;

	u8 clk_shift;
	u32 lock_timeout_us;
	bool dummy_phy_en;
	bool set_default_bit;
	bool cio4_usb2_sig;
	void (*usb2_post_port_reset)(struct apple_atc_pipe *pipe);
};

int apple_atc_pipe_check(struct apple_atc_pipe *pipe);
int apple_atc_pipe_lock(struct apple_atc_pipe *pipe);
int apple_atc_pipe_unlock(struct apple_atc_pipe *pipe);
void apple_atc_pipe_set_mux(struct apple_atc_pipe *pipe, u32 data, u32 clk);
void apple_atc_pipe_clear_nonselected_reset(struct apple_atc_pipe *pipe);
void apple_atc_pipe_setup(struct apple_atc_pipe *pipe);
int apple_atc_pipe_configure_dummy(struct apple_atc_pipe *pipe, bool teardown);
int apple_atc_pipe_configure_usb4(struct apple_atc_pipe *pipe);
void apple_atc_pipe_dwc3_reset_assert_hw(struct apple_atc_pipe *pipe);
void apple_atc_pipe_dwc3_reset_deassert_hw(struct apple_atc_pipe *pipe);
void apple_atc_pipe_ungate_clocks(void __iomem *pipe_clocks);
int apple_atc_pipe_register_reset(struct apple_atc_pipe *pipe, struct module *owner,
				  const struct reset_control_ops *ops);

void apple_atc_usb2_power_on(struct apple_atc_pipe *pipe);
void apple_atc_usb2_power_off(struct apple_atc_pipe *pipe);
int apple_atc_usb2_set_mode(struct apple_atc_pipe *pipe, enum phy_mode mode);

#endif /* _PHY_APPLE_ATC_PIPE_H */
