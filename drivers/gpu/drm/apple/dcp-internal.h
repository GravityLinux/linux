// SPDX-License-Identifier: GPL-2.0-only OR MIT
/* Copyright 2021 Alyssa Rosenzweig */

#ifndef __APPLE_DCP_INTERNAL_H__
#define __APPLE_DCP_INTERNAL_H__

#include <asm/sysreg.h>

#include <linux/backlight.h>
#include <linux/device.h>
#include <linux/ioport.h>
#include <linux/mutex.h>
#include <linux/of.h>
#include <linux/wait.h>
#include <linux/mux/consumer.h>
#include <linux/phy/phy.h>
#include <linux/platform_device.h>
#include <linux/scatterlist.h>
#include <linux/usb/typec_mux.h>

#include "dptxep.h"
#include "iomfb.h"
#include "iomfb_v12_3.h"
#include "iomfb_v13_3.h"
#include "iomfb_v14_7.h"
#include "iomfb_v26_6.h"
#include "iomfb_v26_6_t8140.h"
#include "iomfb_v27_2_t8142.h"
#include "epic/dpavservep.h"
#include "version_utils.h"

#define DCP_MAX_PLANES 4

/* DCP uses Apple's 24 MHz timebase, independent of CNTFRQ_EL0.
 * On M4 the architectural counter runs at 1 GHz.
 */
static inline u64 dcp_read_firmware_time(void)
{
	return read_sysreg_s(sys_reg(3, 4, 15, 10, 6));
}

struct apple_dcp;
struct apple_fixed_dp;
struct dcp_retirement;
struct apple_dcp_afkep;

extern bool dcp_disable_rt_bandwidth;
extern bool dcp_force_vrr;

struct dcpav_service_epic;

enum {
	SYSTEM_ENDPOINT = 0x20,
	TEST_ENDPOINT = 0x21,
	DCP_EXPERT_ENDPOINT = 0x22,
	DISP0_ENDPOINT = 0x23,
	DPAVCTRL_ENDPOINT = 0x24,
	EPIC25_ENDPOINT = 0x25,
	DPSAC_ENDPOINT = 0x26,
	DPDEV_ENDPOINT = 0x27,
	DPAVSERV_ENDPOINT = 0x28,
	AV_ENDPOINT = 0x29,
	DPTX_ENDPOINT = 0x2a,
	HDCP_ENDPOINT = 0x2b,
	EPIC2C_ENDPOINT = 0x2c,
	REMOTE_ALLOC_ENDPOINT = 0x2d,
	IOMFB_ENDPOINT = 0x37,
};

/* Temporary backing for a chunked transfer via setDCPAVPropStart/Chunk/End */
struct dcp_chunks {
	size_t length;
	void *data;
};

#define DCP_MAX_MAPPINGS (128) /* should be enough */
#define MAX_DISP_REGISTERS (7)

struct dcp_mem_descriptor {
	size_t size;
	void *buf;
	dma_addr_t dva;
	struct sg_table map;
	u64 reg;
};

/* Limit on call stack depth (arbitrary). Some nesting is required */
#define DCP_MAX_CALL_DEPTH 8

typedef void (*dcp_callback_t)(struct apple_dcp *, void *, void *);

struct dcp_channel {
	dcp_callback_t callbacks[DCP_MAX_CALL_DEPTH];
	void *cookies[DCP_MAX_CALL_DEPTH];
	void *output[DCP_MAX_CALL_DEPTH];
	u16 end[DCP_MAX_CALL_DEPTH];

	/* Current depth of the call stack. Less than DCP_MAX_CALL_DEPTH */
	u8 depth;
	/* Already warned about busy channel */
	bool warned_busy;
};

struct dcp_fb_reference {
	struct list_head head;
	struct drm_framebuffer *fb;
	u32 swap_id;
};

#define MAX_NOTCH_HEIGHT 160

struct dcp_brightness {
	struct backlight_device *bl_dev;
	u32 maximum;
	u32 dac;
	int nits;
	int actual_nits;
	int scale;
	bool update;
	bool initialized;
};

/* Firmware IOMFBDisplayRefresh limits, in the native counter's ticks. */
struct dcp_refresh_intervals {
	u64 minimum;
	u64 maximum;
	u64 step;
};

struct audiosrv_data;

/** laptop/AiO integrated panel parameters from DT */
struct dcp_panel {
	/// panel width in millimeter
	int width_mm;
	/// panel height in millimeter
	int height_mm;
	/// panel has a mini-LED backlight
	bool has_mini_led;
};

struct apple_dcp_hw_data {
	u32 num_dptx_ports;
	/* Zero retains the existing generation's endpoint selection. */
	u32 dptx_endpoint;
};

/* TODO: move IOMFB members to its own struct */
struct apple_dcp {
	struct device *dev;
	struct platform_device *piodma;
	struct iommu_domain *iommu_dom;
	struct apple_rtkit *rtk;
	struct dcp_retirement *retirement;
	struct device *fe_pm_dev, *cpu_pm_dev;
	struct device_link *fe_pm_link, *cpu_pm_link;
	bool fe_pm_held, cpu_pm_held;
	struct apple_crtc *crtc;
	struct apple_connector *connector;

	struct apple_dcp_hw_data hw;

	/* firmware version and compatible firmware version */
	enum dcp_firmware_version fw_compat;
	bool hdr_active;

	/* Coprocessor control register */
	void __iomem *coproc_reg;

	/* DCP has crashed */
	bool crashed;

	DECLARE_BITMAP(iomfb_surfaces, DCP_MAX_PLANES);

	/************* IOMFB **************************************************
	 * everything below is mostly used inside IOMFB but it could make     *
	 * sense to keep some of the members in apple_dcp.                    *
	 **********************************************************************/

	/* clock rate request by dcp in */
	struct clk *clk;

	/* DCP shared memory */
	void *shmem;

	/* Display registers mappable to the DCP */
	struct resource *disp_registers[MAX_DISP_REGISTERS];
	unsigned int nr_disp_registers;

	struct resource disp_bw_scratch_res;
	struct resource disp_bw_doorbell_res;
	u32 disp_bw_scratch_index;
	u32 disp_bw_scratch_offset;
	u32 disp_bw_doorbell_index;
	u32 disp_bw_doorbell_offset;

	u32 index;

	/* Bitmap of memory descriptors used for mappings made by the DCP */
	DECLARE_BITMAP(memdesc_map, DCP_MAX_MAPPINGS);

	/* Indexed table of memory descriptors */
	struct dcp_mem_descriptor memdesc[DCP_MAX_MAPPINGS];

	struct dcp_channel ch_cmd, ch_oobcmd;
	struct dcp_channel ch_cb, ch_oobcb, ch_async, ch_oobasync;

	/* iomfb EP callback handlers */
	const iomfb_cb_handler *cb_handlers;

	/* Active chunked transfer. There can only be one at a time. */
	struct dcp_chunks chunks;

	/* Queued swap. Owned by the DCP to avoid per-swap memory allocation */
	union {
		struct dcp_swap_submit_req_v12_3 v12_3;
		struct dcp_swap_submit_req_v13_3 v13_3;
		struct dcp_swap_submit_req_v14_7_0 v14_7_0;
		struct dcp_swap_submit_req_v26_6_0 v26_6_0;
		struct dcp_swap_submit_req_v26_6_t8140 v26_6_t8140;
		struct dcp_swap_submit_req_v27_2_t8142 v27_2_t8142;
	} swap;

	/* swap id of the last completed swap */
	u32 last_swap_id;
	ktime_t swap_start;

	/* Neo mode changes wait for the clear-frame callback to be ACKed. */
	wait_queue_head_t swap_ack_wait;
	u64 swap_ack_sequence;
	u32 swap_acked_id;
	u32 modeset_blank_id;
	bool modeset_blank_valid;

	/* Current display mode */
	bool during_modeset;
	bool valid_mode;
	/*
	 * Diagnostic 26.6 external-hotplug path: the link can disappear while
	 * IOMFB remains powered.  Remember that atomic_disable deliberately
	 * skipped the firmware power-off sequence so atomic_enable does not send
	 * a mismatched power-on sequence on reconnect.
	 */
	bool hotplug_keepalive;
	bool use_timestamps;
	/* Firmware-capable mode; independent of the KMS presentation hint. */
	bool vrr_active;
	u64 last_fw_present_ticks;
	struct dcp_refresh_intervals refresh_intervals;
	struct dcp_set_digital_out_mode_req mode;

	/* completion for active turning true */
	struct completion start_done;

	/* Is the DCP booted? */
	bool active;
	/* Keep firmware running until component teardown has stopped its endpoints. */
	bool unbinding;

	/* eDP display without DP-HDMI conversion */
	bool main_display;

	/* clear all surfaces on init */
	bool surfaces_cleared;

	/* enable CRC calculation */
	bool crc_enabled;

	/* Modes valid for the connected display */
	struct dcp_display_mode *modes;
	unsigned int nr_modes;

	/* Attributes of the connector */
	int connector_type;

	/* Attributes of the connected display */
	int width_mm, height_mm;

	unsigned notch_height;

	/* Workqueue for sending vblank events when a dcp swap is not possible */
	struct work_struct vblank_wq;

	/* List of referenced drm_framebuffers which can be unreferenced
	 * on the next successfully completed swap.
	 */
	struct list_head swapped_out_fbs;

	struct dcp_brightness brightness;
	/* Workqueue for updating the initial brightness */
	struct work_struct bl_register_wq;
	struct mutex bl_register_mutex;
	/* Workqueue for updating the brightness */
	struct work_struct bl_update_wq;

	/* integrated panel if present */
	struct dcp_panel panel;

	struct apple_dcp_afkep *systemep;
	struct apple_dcp_afkep *diag_aux_eps[IOMFB_ENDPOINT - SYSTEM_ENDPOINT];
	bool diag_idle_done;
	bool diag_idle_complete;
	bool diag_unused_host_quiesced;
	bool diag_unused_host_awake;
	bool panel_client_opened;
	struct completion systemep_done;

	struct apple_dcp_afkep *ibootep;
	struct apple_epic_service *iboot_service;
	struct apple_dcp_afkep *dpavctrlep;
	struct apple_dcp_afkep *dpdevep;
	struct apple_epic_service *dpdev_service;
	struct completion dpdev_ready;
	struct apple_dcp_afkep *avauxep;
	struct apple_dcp_afkep *dpsacep;
	struct apple_dcp_afkep *remoteallocep;
	struct apple_dcp_afkep *epicep2c;
	struct apple_dcp_afkep *expertep;
	struct apple_dcp_afkep *epicep25;
	struct apple_dcp_afkep *hdcpep;
	struct completion hdcp_ready;
	struct apple_epic_service *hdcp_service[2];
	u32 hdcp_teardown_interface;
	bool hdcp_mprime_attempted;
	struct completion dpavctrl_ready;
	struct apple_epic_service *dpavctrl_av_controller[2];
	struct apple_epic_service *dpavctrl_late_service;
	struct apple_dcp_afkep *dcpavservep;
	struct apple_epic_service *panel_sac_service;
	struct completion panel_sac_ready;
	struct completion panel_sac_callbacks_done;
	unsigned int panel_sac_callbacks;
	/* Private bounded record of advertised SAC profiles, not calibration data. */

	struct dcpavserv dcpavserv;

	struct apple_dcp_afkep *avep;
	struct audiosrv_data *audiosrv;

	struct apple_dcp_afkep *dptxep;

	struct dptx_port dptxport[2];

	/* debugfs entries */
	struct dentry *ep_debugfs[0x20];

	/* these fields are output port specific */
	struct phy *phy;
	struct mux_control *xbar;
	u32 xbar_mux_index;
	bool xbar_selected;
	bool hdmi_phy_active;
	/* Permanent Type-C wiring, protected by the lifecycle mutex. */
	struct apple_fixed_dp *fixed_dp;
	bool typec_routing_ready;
	struct typec_mux *typec_mux;
	/* Type-C notifications can precede RTKit/IOMFB startup. */
	struct typec_mux_dev *typec_hpd_mux;
	spinlock_t typec_hpd_lock;
	struct work_struct typec_hpd_work;
	bool typec_hpd_ready;
	bool typec_hpd_level;
	bool typec_hpd_irq;
	u32 typec_hpd_seq;

	struct gpio_desc *hdmi_hpd;
	struct gpio_desc *hdmi_pwren;
	struct gpio_desc *dp2hdmi_pwren;

	struct mutex hpd_mutex;

	u32 dptx_phy;
	u32 dptx_die;
	int hdmi_hpd_irq;
};

void dcp_drm_crtc_page_flip(struct apple_dcp *dcp, ktime_t now);

int dcp_backlight_register(struct apple_dcp *dcp);
int dcp_backlight_update(struct apple_dcp *dcp);
bool dcp_has_panel(struct apple_dcp *dcp);

#define DCP_AUDIO_MAX_CHANS 15

/* T8132 keeps the DCP protocol details it was qualified with. */
static inline bool dcp_is_t8132(const struct apple_dcp *dcp)
{
	return of_device_is_compatible(dcp->dev->of_node, "apple,t8132-dcp") ||
	       of_device_is_compatible(dcp->dev->of_node, "apple,t8132-dcpext");
}

static inline bool dcp_fw_is_26_6(const struct apple_dcp *dcp)
{
	return dcp->fw_compat == DCP_FIRMWARE_V_26_6 ||
	       dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140 ||
	       dcp->fw_compat == DCP_FIRMWARE_V_27_2_T8142;
}

static inline bool dcp_typec_managed(const struct apple_dcp *dcp)
{
	return READ_ONCE(dcp->fixed_dp) ||
	       of_property_present(dcp->dev->of_node, "apple,typec-connector") ||
	       of_property_present(dcp->dev->of_node, "apple,dp-altmode");
}

void dcp_typec_set_ready(struct apple_dcp *dcp, bool ready);
bool dcp_fixed_dp_hpd(struct apple_dcp *dcp);
bool dcp_fixed_dp_settled(struct apple_dcp *dcp);

#endif /* __APPLE_DCP_INTERNAL_H__ */

int neo_diag_display_transport_init(struct apple_dcp *dcp);
