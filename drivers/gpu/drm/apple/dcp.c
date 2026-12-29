// SPDX-License-Identifier: GPL-2.0-only OR MIT
/* Copyright 2021 Alyssa Rosenzweig */

#include <linux/align.h>
#include <linux/bitmap.h>
#include <linux/clk.h>
#include <linux/completion.h>
#include <linux/component.h>
#include <linux/delay.h>
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/gpio/consumer.h>
#include <linux/iommu.h>
#include <linux/iopoll.h>
#include <linux/jiffies.h>
#include <linux/kconfig.h>
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/of_address.h>
#include <linux/of_device.h>
#include <linux/of_platform.h>
#include <linux/pm_runtime.h>
#include <linux/pm_domain.h>
#include <linux/overflow.h>
#include <linux/unaligned.h>
#include <linux/pm_runtime.h>
#include <linux/slab.h>
#include <linux/soc/apple/rtkit.h>
#include <linux/string.h>
#include <linux/usb/typec_altmode.h>
#include <linux/usb/typec_dp.h>
#include <linux/usb/typec_mux.h>
#include <linux/vmalloc.h>
#include <linux/suspend.h>
#include <linux/workqueue.h>

#include <drm/drm_fb_dma_helper.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_module.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_print.h>
#include <drm/drm_vblank.h>

#include "afk.h"
#include "av.h"
#include "retirement.h"
#include "dcp.h"
#include "dcp-internal.h"
#include "iomfb.h"
#include "parser.h"
#include "trace.h"

#define APPLE_DCP_COPROC_CPU_CONTROL	 0x44
#define APPLE_DCP_COPROC_CPU_CONTROL_RUN BIT(4)
#define APPLE_DCP_COPROC_CPU_STATUS 0x48
#define APPLE_DCP_COPROC_CPU_STATUS_STOPPED BIT(1)
#define APPLE_DCP_RETAINED_STOP_TIMEOUT_US 100000

#define DCP_BOOT_TIMEOUT msecs_to_jiffies(1000)

static bool show_notch;
module_param(show_notch, bool, 0644);
MODULE_PARM_DESC(show_notch, "Use the full display height and shows the notch");

bool dcp_force_vrr;
module_param_named(force_vrr, dcp_force_vrr, bool, 0644);
MODULE_PARM_DESC(force_vrr,
		 "Force variable presentation scheduling on supported panels");

bool hdmi_audio = true;
module_param(hdmi_audio, bool, 0644);
MODULE_PARM_DESC(hdmi_audio, "Enable unstable HDMI audio support");

static bool enable_hdcp;
module_param(enable_hdcp, bool, 0644);
MODULE_PARM_DESC(enable_hdcp,
		 "Enable experimental 26.6 HDCP endpoint support");

static bool enable_dpavctrl;
module_param(enable_dpavctrl, bool, 0644);
MODULE_PARM_DESC(enable_dpavctrl,
		 "Activate experimental 26.6 DPAV link-control services");

bool dcp_disable_rt_bandwidth;
module_param_named(disable_rt_bandwidth, dcp_disable_rt_bandwidth, bool, 0644);
MODULE_PARM_DESC(disable_rt_bandwidth,
		 "Return no Dashboard registers from the D003 RT-bandwidth callback");

static bool unstable_edid = true;
module_param(unstable_edid, bool, 0644);
MODULE_PARM_DESC(unstable_edid, "Enable unstable EDID retrival support");

/* Send the pending event now, with the last vblank's count and time. */
void dcp_drm_crtc_vblank(struct apple_crtc *crtc)
{
	unsigned long flags;
	bool put = false;

	if (!crtc)
		return;

	spin_lock_irqsave(&crtc->base.dev->event_lock, flags);
	if (crtc->event) {
		drm_crtc_send_vblank_event(&crtc->base, crtc->event);
		crtc->event = NULL;
		put = crtc->event_vblank_ref;
		crtc->event_vblank_ref = false;
	}
	spin_unlock_irqrestore(&crtc->base.dev->event_lock, flags);

	if (put)
		drm_crtc_vblank_put(&crtc->base);
}

/* Send the pending event at the next vblank, for a commit without a swap. */
void dcp_drm_crtc_vblank_next(struct apple_crtc *crtc)
{
	unsigned long flags;

	if (!crtc)
		return;

	spin_lock_irqsave(&crtc->base.dev->event_lock, flags);
	if (crtc->event && crtc->event_vblank_ref) {
		/* The event takes over the vblank reference. */
		drm_crtc_arm_vblank_event(&crtc->base, crtc->event);
		crtc->event = NULL;
		crtc->event_vblank_ref = false;
	}
	spin_unlock_irqrestore(&crtc->base.dev->event_lock, flags);

	dcp_drm_crtc_vblank(crtc);
}

/* A swap completed: update the vblank grid and retire the flip event. */
void dcp_drm_crtc_page_flip(struct apple_dcp *dcp, ktime_t present,
			    bool from_hw_ts)
{
	struct apple_crtc *crtc = dcp->crtc;

	if (!crtc)
		return;

	apple_crtc_vblank_completion(crtc, present, from_hw_ts);
	drm_crtc_handle_vblank(&crtc->base);
	dcp_drm_crtc_vblank(crtc);
}

void dcp_set_dimensions(struct apple_dcp *dcp)
{
	int i;
	int width_mm = dcp->width_mm;
	int height_mm = dcp->height_mm;

	if (width_mm == 0 || height_mm == 0) {
		width_mm = dcp->panel.width_mm;
		height_mm = dcp->panel.height_mm;
	}

	/* Set the connector info */
	if (dcp->connector) {
		struct drm_connector *connector = &dcp->connector->base;

		mutex_lock(&connector->dev->mode_config.mutex);
		connector->display_info.width_mm = width_mm;
		connector->display_info.height_mm = height_mm;
		mutex_unlock(&connector->dev->mode_config.mutex);
	}

	/*
	 * Fix up any probed modes. Modes are created when parsing
	 * TimingElements, dimensions are calculated when parsing
	 * DisplayAttributes, and TimingElements may be sent first
	 */
	for (i = 0; i < dcp->nr_modes; ++i) {
		dcp->modes[i].mode.width_mm = width_mm;
		dcp->modes[i].mode.height_mm = height_mm;
	}
}

bool dcp_has_panel(struct apple_dcp *dcp)
{
	return dcp->panel.width_mm > 0;
}

int dcp_set_crc(struct drm_crtc *crtc, bool enabled)
{
	struct apple_crtc *ac = to_apple_crtc(crtc);
	struct apple_dcp *dcp = platform_get_drvdata(ac->dcp);

	dcp->crc_enabled = enabled;

	return 0;
}

static void dcp_recv_msg(void *cookie, u8 endpoint, u64 message)
{
	struct apple_dcp *dcp = cookie;

	trace_dcp_recv_msg(dcp, endpoint, message);
	if (endpoint >= SYSTEM_ENDPOINT && endpoint < IOMFB_ENDPOINT &&
	    dcp->diag_aux_eps[endpoint - SYSTEM_ENDPOINT]) {
		afk_receive_message(
			dcp->diag_aux_eps[endpoint - SYSTEM_ENDPOINT], message);
		return;
	}

	switch (endpoint) {
	case IOMFB_ENDPOINT:
		return iomfb_recv_msg(dcp, message);
	case AV_ENDPOINT:
		afk_receive_message(dcp->avauxep ?: dcp->avep, message);
		return;
	case SYSTEM_ENDPOINT:
		afk_receive_message(dcp->systemep, message);
		return;
	case DISP0_ENDPOINT:
		afk_receive_message(dcp->ibootep, message);
		return;
	case DPAVCTRL_ENDPOINT:
		afk_receive_message(dcp->dpavctrlep, message);
		return;
	case DPDEV_ENDPOINT:
		afk_receive_message(dcp->dpdevep, message);
		return;
	case DPSAC_ENDPOINT:
		afk_receive_message(dcp->dpsacep, message);
		return;
	case REMOTE_ALLOC_ENDPOINT:
		afk_receive_message(dcp->remoteallocep, message);
		return;
	case EPIC2C_ENDPOINT:
		/* Neo and T6041/T6050 external firmware expose DPTX on 0x2c. */
		if ((dcp->phy || dcp_typec_managed(dcp)) &&
		    (dcp->hw.dptx_endpoint == EPIC2C_ENDPOINT ||
		     dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140))
			afk_receive_message(dcp->dptxep, message);
		else
			afk_receive_message(dcp->epicep2c, message);
		return;
	case DCP_EXPERT_ENDPOINT:
		afk_receive_message(dcp->expertep, message);
		return;
	case EPIC25_ENDPOINT:
		afk_receive_message(dcp->epicep25, message);
		return;
	case HDCP_ENDPOINT:
		if (dcp->hdcpep)
			afk_receive_message(dcp->hdcpep, message);
		return;
	case DPAVSERV_ENDPOINT:
		afk_receive_message(dcp->dcpavservep, message);
		return;
	case DPTX_ENDPOINT:
		afk_receive_message(dcp->dptxep, message);
		return;
	default:
		WARN(endpoint, "unknown DCP endpoint %hhu\n", endpoint);
	}
}

static void dcp_rtk_crashed(void *cookie, const void *crashlog, size_t crashlog_size)
{
	struct apple_dcp *dcp = cookie;

	dcp->crashed = true;
	if (dcp->dpdevep)
		afk_cancel_commands(dcp->dpdevep);
	dev_err(dcp->dev, "DCP has crashed\n");
	if (dcp->connector) {
		dcp->connector->connected = 0;
		drm_edid_free(dcp->connector->drm_edid);
		dcp->connector->drm_edid = NULL;
		schedule_work(&dcp->connector->hotplug_wq);
	}
	complete(&dcp->start_done);
}

static int dcp_vmap_wc(phys_addr_t phys, size_t size,
		       void __iomem **iomem, void **map_base)
{
	unsigned long offset = offset_in_page(phys);
	unsigned long first_pfn = PHYS_PFN(phys);
	phys_addr_t last;
	size_t span, nr_pages;
	unsigned int count, i;
	void *base;

	if (!size)
		return -EINVAL;
	if (check_add_overflow(phys, (phys_addr_t)size - 1, &last) ||
	    check_add_overflow(size, offset, &span))
		return -EOVERFLOW;
	if (last > PHYS_MASK)
		return -EOVERFLOW;
	nr_pages = (span - 1) / PAGE_SIZE + 1;
	if (nr_pages > UINT_MAX)
		return -E2BIG;
	count = nr_pages;

	if (pfn_valid(first_pfn)) {
		struct page **pages = kmalloc_array(count, sizeof(*pages), GFP_KERNEL);

		if (!pages)
			return -ENOMEM;
		for (i = 0; i < count; i++) {
			if (!pfn_valid(first_pfn + i)) {
				kfree(pages);
				return -EINVAL;
			}
			pages[i] = pfn_to_page(first_pfn + i);
		}
		base = vmap(pages, count, VM_MAP, pgprot_writecombine(PAGE_KERNEL));
		kfree(pages);
	} else {
		unsigned long *pfns = kmalloc_array(count, sizeof(*pfns), GFP_KERNEL);

		if (!pfns)
			return -ENOMEM;
		for (i = 0; i < count; i++) {
			if (pfn_valid(first_pfn + i)) {
				kfree(pfns);
				return -EINVAL;
			}
			pfns[i] = first_pfn + i;
		}
		/* Retained firmware carveouts need not have struct page entries.
		 * vmap_pfn preserves WC without manufacturing invalid pages. */
		base = vmap_pfn(pfns, count, pgprot_writecombine(PAGE_KERNEL));
		kfree(pfns);
	}
	if (!base)
		return -ENOMEM;

	*map_base = base;
	*iomem = (void __iomem *)(base + offset);
	return 0;
}

static int dcp_rtk_shmem_setup(void *cookie, struct apple_rtkit_shmem *bfr)
{
	struct apple_dcp *dcp = cookie;

	if (bfr->iova) {
		struct iommu_domain *domain =
			iommu_get_domain_for_dev(dcp->dev);
		phys_addr_t phy_addr;
		size_t offset;
		int ret;

		if (!domain)
			return -ENODEV;

		if (!bfr->size)
			return -EINVAL;
		if (bfr->size - 1 > (dma_addr_t)-1 - bfr->iova)
			return -EOVERFLOW;
		phy_addr = iommu_iova_to_phys(domain, bfr->iova);
		if (!phy_addr)
			return -EINVAL;
		if (offset_in_page(phy_addr) != offset_in_page(bfr->iova))
			return -EINVAL;
		if (phy_addr > PHYS_MASK || bfr->size - 1 > PHYS_MASK - phy_addr)
			return -EOVERFLOW;
		/* The CPU alias is contiguous; verify the entire retained mapping,
		 * not just the first DART page. */
		for (offset = PAGE_SIZE - offset_in_page(bfr->iova);
		     offset < bfr->size; offset += PAGE_SIZE) {
			if (iommu_iova_to_phys(domain, bfr->iova + offset) != phy_addr + offset)
				return -EINVAL;
		}

		/* Retained DCP buffers may be accessed through a realtime path.
		 * A WB alias creates AMCC directory state that can fault when DCP
		 * subsequently accesses the same memory. */
		ret = dcp_vmap_wc(phy_addr, bfr->size, &bfr->iomem, &bfr->private);
		if (ret)
			return ret;

		bfr->is_mapped = true;
		dev_info(dcp->dev,
			 "shmem_setup: iova: %lx -> pa: %lx -> iomem: %lx\n",
			 (uintptr_t)bfr->iova, (uintptr_t)phy_addr,
			 (uintptr_t)bfr->iomem);
	} else {
		bfr->buffer = dma_alloc_coherent(dcp->dev, bfr->size,
						 &bfr->iova, GFP_KERNEL);
		if (!bfr->buffer)
			return -ENOMEM;

		dev_info(dcp->dev, "shmem_setup: iova: %lx, buffer: %lx\n",
			 (uintptr_t)bfr->iova, (uintptr_t)bfr->buffer);
	}

	return 0;
}

static void dcp_rtk_shmem_destroy(void *cookie, struct apple_rtkit_shmem *bfr)
{
	struct apple_dcp *dcp = cookie;

	if (bfr->is_mapped)
		vunmap(bfr->private);
	else
		dma_free_coherent(dcp->dev, bfr->size, bfr->buffer, bfr->iova);
}

static struct apple_rtkit_ops rtkit_ops = {
	.crashed = dcp_rtk_crashed,
	.recv_message = dcp_recv_msg,
	.shmem_setup = dcp_rtk_shmem_setup,
	.shmem_destroy = dcp_rtk_shmem_destroy,
};

static struct apple_rtkit_ops neo_rtkit_ops = {
	.crashed = dcp_rtk_crashed,
	.recv_message = dcp_recv_msg,
	.shmem_setup = dcp_rtk_shmem_setup,
	.shmem_destroy = dcp_rtk_shmem_destroy,
	.quirks = APPLE_RTKIT_QUIRK_OSLOG_ACK,
};

void dcp_send_message(struct apple_dcp *dcp, u8 endpoint, u64 message)
{
	trace_dcp_send_msg(dcp, endpoint, message);
	apple_rtkit_send_message(dcp->rtk, endpoint, message, NULL,
				 true);
}

int dcp_crtc_atomic_check(struct drm_crtc *crtc, struct drm_atomic_commit *commit)
{
	struct platform_device *pdev = to_apple_crtc(crtc)->dcp;
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	struct drm_crtc_state *crtc_state;
	struct drm_plane *plane;
	const struct drm_plane_state *plane_state;
	u32 max_layers;
	u32 active_layers = 0;
	bool needs_modeset;

	crtc_state = drm_atomic_get_new_crtc_state(commit, crtc);
	/* A failed auxiliary DCP must not poison atomic transactions for the
	 * other display pipelines.  Reject attempts to drive the crashed DCP,
	 * but permit its already-disabled CRTC to remain disabled. */
	if ((dcp_retirement_is_retired(dcp) || dcp_retirement_failed(dcp)) &&
	    crtc_state->active)
		return -EHOSTDOWN;

	if (dcp->crashed && crtc_state->active)
		return -EINVAL;

	if (!of_property_read_u32(pdev->dev.of_node, "apple,iomfb-max-layers",
				  &max_layers)) {
		drm_atomic_crtc_state_for_each_plane_state(plane, plane_state,
						     crtc_state) {
			if (plane_state->fb && plane_state->visible)
				active_layers++;
		}
		if (active_layers > max_layers) {
			drm_dbg_kms(crtc->dev,
				    "rejecting %u active DCP layers (maximum %u)\n",
				    active_layers, max_layers);
			return -EINVAL;
		}
	}

	needs_modeset = drm_atomic_crtc_needs_modeset(crtc_state) || !dcp->valid_mode;
	if (crtc_state->active && !needs_modeset && !dcp->connector->connected) {
		dev_err(dcp->dev, "crtc_atomic_check: disconnected but no modeset\n");
		return -EINVAL;
	}

	return 0;
}

bool dcp_is_unhealthy(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	if (!dcp)
		return true;

	return dcp->crashed || dcp_retirement_is_retired(dcp) ||
	       dcp_retirement_failed(dcp);
}

bool dcp_is_disconnected_external(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	if (!dcp || dcp->main_display)
		return false;

	return dcp->connector && !dcp->connector->connected;
}

int dcp_get_connector_type(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	return (dcp->connector_type);
}

#define DPTX_CONNECT_TIMEOUT msecs_to_jiffies(2000)

static int dcp_hdmi_phy_set(struct apple_dcp *dcp, bool on)
{
	int ret = 0;

	if (!dcp->hdmi_hpd || !dcp->typec_mux)
		return 0;

	if (on) {
		if (!dcp->hdmi_phy_active) {
			struct typec_altmode alt = {
				.svid = USB_TYPEC_DP_SID,
			};
			struct typec_mux_state state = {
				.alt = &alt,
				.mode = TYPEC_DP_STATE_C,
			};

			ret = typec_mux_set(dcp->typec_mux, &state);
			if (ret) {
				dev_warn(dcp->dev, "HDMI PHY enable failed: %d\n", ret);
				return ret;
			}
			dcp->hdmi_phy_active = true;
		}
		if (dcp->xbar && !dcp->xbar_selected) {
			ret = mux_control_select(dcp->xbar, dcp->xbar_mux_index);
			if (ret)
				dev_warn(dcp->dev, "mux_control_select failed: %d\n", ret);
			else
				dcp->xbar_selected = true;
		}
	} else {
		if (dcp->xbar && dcp->xbar_selected) {
			mux_control_deselect(dcp->xbar);
			dcp->xbar_selected = false;
		}
		if (dcp->hdmi_phy_active) {
			struct typec_mux_state state = {
				.mode = TYPEC_STATE_SAFE,
			};

			ret = typec_mux_set(dcp->typec_mux, &state);
			if (ret)
				dev_warn(dcp->dev, "HDMI PHY disable failed: %d\n", ret);
			dcp->hdmi_phy_active = false;
		}
	}

	return ret;
}

static int dcp_dptx_connect(struct apple_dcp *dcp, u32 port)
{
	int ret = 0;
	bool managed = dcp_typec_managed(dcp);

	if (port >= dcp->hw.num_dptx_ports)
		return -EINVAL;
	if (!dcp->phy) {
		dev_warn(dcp->dev, "dcp_dptx_connect: missing phy\n");
		return -ENODEV;
	}
	dev_info(dcp->dev, "%s(port=%d)\n", __func__, port);

	mutex_lock(&dcp->hpd_mutex);
	if (!dcp->dptxport[port].enabled) {
		dev_warn(dcp->dev, "dcp_dptx_connect: dptx service for port %d not enabled\n", port);
		ret = -ENODEV;
		goto out_unlock;
	}

	if (dcp->dptxport[port].connected)
		goto out_unlock;

	if (dcp->hdmi_hpd && dcp->typec_mux) {
		ret = dcp_hdmi_phy_set(dcp, true);
		if (ret)
			goto out_unlock;
	} else if (managed) {
		union phy_configure_opts limits = {};

		/*
		 * Never touch a Type-C display crossbar unless the lane PHY
		 * has actually powered up in DP mode (typec_mux_set ignores
		 * -EOPNOTSUPP from the lane PHY and still delivers HPD).
		 */
		ret = phy_validate(dcp->phy, PHY_MODE_DP, 0, &limits);
		if (ret || !limits.dp.lanes) {
			ret = ret ?: -ENOLINK;
			goto out_unlock;
		}
		if (dcp->xbar && !dcp->xbar_selected) {
			ret = mux_control_select(dcp->xbar, dcp->xbar_mux_index);
			if (ret) {
				dev_warn(dcp->dev, "mux_control_select failed: %d\n", ret);
				goto out_unlock;
			}
			dcp->xbar_selected = true;
		}
	}

	reinit_completion(&dcp->dptxport[port].linkcfg_completion);
	dcp->dptxport[port].atcphy = dcp->phy;
	if (dcp->fixed_dp || dcp->floating_port) {
		union phy_configure_opts limits = {};

		ret = phy_validate(dcp->phy, PHY_MODE_DP, 0, &limits);
		if (ret || !limits.dp.lanes) {
			ret = ret ?: -ENOLINK;
			goto out_xbar;
		}
		dcp->dptxport[port].lane_count = limits.dp.lanes;
	}
	dev_info(dcp->dev, "DPTX port %d: connecting remote port\n", port);
	if (managed) {
		ret = dptxport_validate_connection(dcp->dptxport[port].service, 0,
					 dcp->dptx_phy, dcp->dptx_die);
		if (ret)
			goto out_xbar;
	}
	ret = dptxport_connect(dcp->dptxport[port].service, 0,
			       dcp->dptx_phy, dcp->dptx_die);
	if (ret) {
		dev_warn(dcp->dev, "DPTX port %d: connect failed: %d\n",
			 port, ret);
		goto out_xbar;
	}

	dev_info(dcp->dev, "DPTX port %d: requesting display\n", port);
	ret = dptxport_request_display(dcp->dptxport[port].service);
	if (ret) {
		dev_warn(dcp->dev, "DPTX port %d: display request failed: %d\n",
			 port, ret);
		goto out_xbar;
	}
	dcp->dptxport[port].connected = true;
	/* Firmware starts AUX discovery/training only after HPD is asserted. */
	if (managed) {
		ret = dptxport_set_hpd(dcp->dptxport[port].service, true);
		if (ret)
			goto out_release;
	}

	mutex_unlock(&dcp->hpd_mutex);
	ret = wait_for_completion_timeout(&dcp->dptxport[port].linkcfg_completion,
				    managed ? msecs_to_jiffies(8000) : DPTX_CONNECT_TIMEOUT);
	if (!ret && managed) {
		dev_warn(dcp->dev, "DPTX port %u: link configuration timed out\n", port);
		mutex_lock(&dcp->hpd_mutex);
		ret = -ETIMEDOUT;
		goto out_release;
	}
	if (ret < 0)
		return ret;
	else
		dev_dbg(dcp->dev, "dcp_dptx_connect: waited %d ms for link\n",
			jiffies_to_msecs(DPTX_CONNECT_TIMEOUT - ret));

	usleep_range(5, 10);

	if (!managed && dcp->connector_type == DRM_MODE_CONNECTOR_DisplayPort)
		dptxport_set_hpd(dcp->dptxport[port].service, true);

	if (dcp->avep)
		av_service_connect(dcp);

	return 0;

out_release:
	dptxport_set_hpd(dcp->dptxport[port].service, false);
	dptxport_release_display(dcp->dptxport[port].service);
	dcp->dptxport[port].connected = false;
out_xbar:
	if (managed && dcp->xbar && dcp->xbar_selected) {
		mux_control_deselect(dcp->xbar);
		dcp->xbar_selected = false;
	}
out_unlock:
	mutex_unlock(&dcp->hpd_mutex);
	return ret;
}

static void disconnected_hpd_event(struct apple_connector *con)
{
	if (con && con->connected) {
		con->connected = 0;
		drm_kms_helper_connector_hotplug_event(&con->base);
	}
}

static int dcp_dptx_disconnect(struct apple_dcp *dcp, u32 port)
{
	int ret = 0;

	dev_info(dcp->dev, "%s(port=%d)\n", __func__, port);

	mutex_lock(&dcp->hpd_mutex);
	if (dcp->dptxport[port].enabled && dcp->dptxport[port].connected) {
		ret = dptxport_release_display(dcp->dptxport[port].service);
		if (!ret)
			dcp->dptxport[port].connected = false;
	}
	if (dcp->hdmi_hpd && dcp->typec_mux) {
		dcp_hdmi_phy_set(dcp, false);
	} else if (dcp_typec_managed(dcp) && dcp->xbar && dcp->xbar_selected) {
		mux_control_deselect(dcp->xbar);
		dcp->xbar_selected = false;
	}
	mutex_unlock(&dcp->hpd_mutex);

	return ret;
}

int dcp_dptx_connect_oob(struct platform_device *pdev, u32 port)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	return dcp_dptx_connect(dcp, port);
}

int dcp_dptx_phy_activate_oob(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	if (!dcp->phy)
		return -ENODEV;

	return phy_set_mode_ext(dcp->phy, PHY_MODE_DP, dcp->index);
}

int dcp_dptx_disconnect_oob(struct platform_device *pdev, u32 port)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	int ret;

	if (dcp->avep)
		av_service_unplug(dcp);

	/*
	 * Quiesce DCP's display/PIODMA pipeline before notifying DRM of the
	 * disconnect; otherwise userspace can disable the CRTC and unmap the
	 * active scanout buffer before shutdown_link_gated finishes.
	 */
	if (dcp->dptxport[port].enabled)
		dptxport_set_hpd(dcp->dptxport[port].service, false);

	ret = dcp_dptx_disconnect(dcp, port);

	disconnected_hpd_event(dcp->connector);

	return ret;
}

void dcp_hotplug_mark_disconnected_oob(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	disconnected_hpd_event(dcp->connector);
}

void dcp_av_disconnect_oob(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	if (dcp->avep)
		av_service_disconnect(dcp);
}

int dcp_dptx_set_hpd_oob(struct platform_device *pdev, u32 port, bool hpd)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	if (port >= dcp->hw.num_dptx_ports || !dcp->dptxport[port].enabled)
		return -ENODEV;

	dev_info(dcp->dev, "%s(port=%u, hpd=%d)\n", __func__, port, hpd);
	return dptxport_set_hpd(dcp->dptxport[port].service, hpd);
}

int dcp_dptx_release_oob(struct platform_device *pdev, u32 port)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	if (port >= dcp->hw.num_dptx_ports)
		return -EINVAL;

	return dcp_dptx_disconnect(dcp, port);
}

/* This is an HPD consumer; ATC remains the Type-C lane/orientation mux. */
static void dcp_typec_hpd_work(struct work_struct *work)
{
	struct apple_dcp *dcp = container_of(work, struct apple_dcp, typec_hpd_work);
	bool hpd, irq;
	u32 seq;
	int ret = 0;

	for (;;) {
		spin_lock_irq(&dcp->typec_hpd_lock);
		if (!dcp->typec_hpd_ready) {
			spin_unlock_irq(&dcp->typec_hpd_lock);
			return;
		}
		hpd = dcp->typec_hpd_level;
		irq = dcp->typec_hpd_irq;
		dcp->typec_hpd_irq = false;
		seq = dcp->typec_hpd_seq;
		spin_unlock_irq(&dcp->typec_hpd_lock);

		dcp_lifecycle_lock();
		if (!hpd) {
			if (dcp->dptxport[0].connected)
				ret = dcp_dptx_disconnect_oob(to_platform_device(dcp->dev), 0);
			if (!ret)
				dcp_retirement_unplug_locked(dcp);
		} else {
			ret = dcp_retirement_restart_locked(dcp);
			if (!ret) {
				if (!dcp->dptxport[0].connected)
					ret = dcp_dptx_connect(dcp, 0);
				else if (irq)
					ret = dptxport_hpd_irq(dcp->dptxport[0].service);
			}
		}
		dcp_lifecycle_unlock();
		if (ret)
			dev_warn(dcp->dev, "Type-C HPD=%u IRQ=%u sequence=%u failed: %d\n",
				 hpd, irq, seq, ret);

		spin_lock_irq(&dcp->typec_hpd_lock);
		if (seq == dcp->typec_hpd_seq) {
			spin_unlock_irq(&dcp->typec_hpd_lock);
			return;
		}
		spin_unlock_irq(&dcp->typec_hpd_lock);
	}
}

static int dcp_typec_hpd_set(struct typec_mux_dev *mux, struct typec_mux_state *state)
{
	struct apple_dcp *dcp = typec_mux_get_drvdata(mux);
	const struct typec_displayport_data *dp = state->data;
	bool hpd = false, irq = false;

	if (state->alt && state->alt->svid == USB_TYPEC_DP_SID && dp) {
		hpd = !!(dp->status & DP_STATUS_HPD_STATE);
		irq = hpd && !!(dp->status & DP_STATUS_IRQ_HPD);
	}
	spin_lock_irq(&dcp->typec_hpd_lock);
	dcp->typec_hpd_level = hpd;
	dcp->typec_hpd_irq |= irq;
	dcp->typec_hpd_seq++;
	spin_unlock_irq(&dcp->typec_hpd_lock);
	queue_work(system_unbound_wq, &dcp->typec_hpd_work);
	return 0;
}

static void dcp_typec_hpd_unregister(void *data)
{
	struct apple_dcp *dcp = data;

	typec_mux_unregister(dcp->typec_hpd_mux);
	cancel_work_sync(&dcp->typec_hpd_work);
}

static int dcp_typec_hpd_register(struct apple_dcp *dcp)
{
	struct typec_mux_desc desc = {
		.fwnode = dev_fwnode(dcp->dev),
		.set = dcp_typec_hpd_set,
		.drvdata = dcp,
	};

	spin_lock_init(&dcp->typec_hpd_lock);
	INIT_WORK(&dcp->typec_hpd_work, dcp_typec_hpd_work);
	dcp->typec_hpd_mux = typec_mux_register(dcp->dev, &desc);
	if (IS_ERR(dcp->typec_hpd_mux))
		return PTR_ERR(dcp->typec_hpd_mux);
	return devm_add_action_or_reset(dcp->dev, dcp_typec_hpd_unregister, dcp);
}

static irqreturn_t dcp_dp2hdmi_hpd(int irq, void *data)
{
	struct apple_dcp *dcp = data;
	bool connected = gpiod_get_value_cansleep(dcp->hdmi_hpd);

	/* do nothing on disconnect and trust that dcp detects it itself.
	 * Parallel disconnect HPDs result drm disabling the CRTC even when it
	 * should not.
	 * The interrupt should be changed to rising but for now the disconnect
	 * IRQs might be helpful for debugging.
	 */
	dev_info(dcp->dev, "DP2HDMI HPD irq, connected:%d\n", connected);

	if (connected) {
		msleep(500);
		connected = gpiod_get_value_cansleep(dcp->hdmi_hpd);
		dev_info(dcp->dev, "DP2HDMI HPD irq, 500ms debounce: connected:%d\n", connected);
	}

	dcp_lifecycle_lock();
	if (connected) {
		int ret = dcp_retirement_restart_locked(dcp);

		if (ret)
			dev_err(dcp->dev, "Failed to restart retired engine on HDMI HPD: %d\n",
				ret);
		else
			dcp_dptx_connect(dcp, 0);
	} else {
		dcp_retirement_unplug_locked(dcp);
		dcp_typec_kick_waiters_locked();
	}
	dcp_lifecycle_unlock();

	return IRQ_HANDLED;
}

void dcp_link(struct platform_device *pdev, struct apple_crtc *crtc,
	      struct apple_connector *connector)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	dcp->crtc = crtc;
	dcp->connector = connector;
}


bool dcp_fw_compat_is_12_x(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	return !dcp_rs_supports_l10r(dcp->chip_profile);
}

unsigned long* dcp_get_iomfb_surfaces(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	return dcp->iomfb_surfaces;
}

static void dcp_compact_aux_init(struct apple_epic_service *service,
				 const char *name, const char *class, s64 unit)
{
	struct apple_dcp *dcp = service->ep->dcp;

	if (service->ep->endpoint == DPDEV_ENDPOINT && name &&
	    !strcmp(name, "dcpdp-device-epic")) {
		if (dcp->dpdev_service && dcp->dpdev_service != service)
			dcp->dpdev_service->enabled = false;
		dcp->dpdev_service = service;
		complete_all(&dcp->dpdev_ready);
	}

	dev_dbg(service->ep->dcp->dev,
		"AFK[ep:%02x]: compact auxiliary service %s (%s, unit %lld)\n",
		service->ep->endpoint, name ?: "", class ?: "", unit);
}

static int dcp_compact_aux_call(struct apple_epic_service *service, u16 group,
				u32 idx,
				const void *data, size_t data_size,
				void *reply, size_t reply_size)
{
	if (group)
		return -ENOSYS;

	if (reply && reply_size)
		memset(reply, 0, reply_size);
	return 0;
}

/* Initialize the Neo panel SAC service before starting IOMFB. */
#define PANEL_SAC_CALLBACK_GROUP 1
#define PANEL_SAC_CALLBACK_COMMAND 0
#define PANEL_SAC_OPEN_COMMAND 7
#define PANEL_SAC_OBSERVED_INITIAL_CALLBACKS 2
static int panel_sac_call(struct apple_epic_service *service, u16 group,
			  u32 command, const void *data, size_t size,
			  void *reply, size_t reply_size)
{
	struct apple_dcp *dcp = service->ep->dcp;

	if (group != PANEL_SAC_CALLBACK_GROUP ||
	    command != PANEL_SAC_CALLBACK_COMMAND)
		return dcp_compact_aux_call(service, group, command, data, size,
					    reply, reply_size);
	if (size < sizeof(__le32) || reply_size < size)
		return -EMSGSIZE;
	/*
	 * Native replies preserve the opaque firmware table, clearing only the
	 * leading word. Do not replay captured timing/calibration contents.
	 */
	memcpy(reply, data, size);
	memset(reply, 0, sizeof(__le32));
	dcp->panel_sac_callbacks++;
	dev_info(
		dcp->dev,
		"panel SAC callback %u:%u bytes=%zu acknowledged preserving payload (%u)\n",
		group, command, size, dcp->panel_sac_callbacks);
	if (dcp->panel_sac_callbacks >= PANEL_SAC_OBSERVED_INITIAL_CALLBACKS)
		complete(&dcp->panel_sac_callbacks_done);
	return 0;
}
static void panel_sac_init(struct apple_epic_service *service, const char *name,
			   const char *class, s64 unit)
{
	struct apple_dcp *dcp = service->ep->dcp;

	service->defer_start = false;
	dcp->panel_sac_service = service;
	complete(&dcp->panel_sac_ready);
}
static const struct apple_epic_service_ops panel_sac_ops[] = {
	{ .name = "dcpav-sac-epic",
	  .init = panel_sac_init,
	  .call = panel_sac_call },
	{},
};
static int panel_sac_start(struct apple_dcp *dcp)
{
	u8 request[16] = { 0 }, response[16] = { 0 };
	int ret;

	if (dcp->dcpavservep)
		return -EALREADY;
	if (!apple_rtkit_has_endpoint(dcp->rtk, DPAVSERV_ENDPOINT))
		return -ENODEV;
	init_completion(&dcp->panel_sac_ready);
	init_completion(&dcp->panel_sac_callbacks_done);
	dcp->panel_sac_callbacks = 0;
	dcp->dcpavservep = afk_init(dcp, DPAVSERV_ENDPOINT, panel_sac_ops);
	if (IS_ERR(dcp->dcpavservep)) {
		ret = PTR_ERR(dcp->dcpavservep);
		dcp->dcpavservep = NULL;
		return ret;
	}
	ret = afk_start(dcp->dcpavservep);
	if (ret)
		return ret;
	if (!wait_for_completion_timeout(&dcp->panel_sac_ready,
					 msecs_to_jiffies(1000)))
		return -ETIMEDOUT;
	flush_workqueue(dcp->dcpavservep->wq);
	ret = afk_service_call(dcp->panel_sac_service, 0,
			       PANEL_SAC_OPEN_COMMAND, request, sizeof(request),
			       0, response, sizeof(response), 0);
	dev_info(dcp->dev, "panel SAC native open returned %d reply=%*phN\n",
		 ret, 16, response);
	if (ret)
		return ret;
	if (!wait_for_completion_timeout(&dcp->panel_sac_callbacks_done,
					 msecs_to_jiffies(1000)))
		return -ETIMEDOUT;
	flush_workqueue(dcp->dcpavservep->wq);
	dev_info(
		dcp->dev,
		"panel SAC initialization callbacks complete before IOMFB start\n");
	return 0;
}

static int dcp_hdcp_read_mprime(struct apple_dcp *dcp)
{
	__le64 request[12] = { 0 };
	u8 response[sizeof(request)] = { 0 };
	int ret;

	if (!dcp->dpdev_service)
		return -ENODEV;

	request[0] = cpu_to_le64(0x69473);
	request[2] = cpu_to_le64(0x20);
	request[4] = cpu_to_le64(0x1f4);

	ret = afk_service_call(dcp->dpdev_service, 1, 6,
			       request, sizeof(request), 0,
			       response, sizeof(response), 0);
	if (ret) {
		dev_err(dcp->dev, "HDCP teardown MPRIME read failed: %d\n", ret);
		return ret;
	}

	/*
	 * This call is on the time-critical unplug path.  In particular, do not
	 * dump the response here: synchronous console printing can delay the
	 * following HDCP notification long enough for the link teardown to fail.
	 */
	dev_dbg(dcp->dev, "HDCP teardown MPRIME read completed\n");
	return 0;
}

static int dcp_hdcp_notify_dpdev(struct apple_dcp *dcp)
{
	__le64 request[2] = { 0 };
	__le64 response[2] = { 0 };
	int ret;

	if (!dcp->dpdev_service)
		return -ENODEV;

	/*
	 * Native 26.6 performs this DPDEV transaction synchronously while
	 * handling command 8 for each half of an HDCP auth-session pair.  In
	 * particular it happens before the command 8 reply on unplug.  Skipping
	 * it lets the services tear down, but DCP subsequently asserts while
	 * finishing link shutdown.
	 */
	ret = afk_service_call(dcp->dpdev_service, 0, 5,
			       request, sizeof(request), 0,
			       response, sizeof(response), 0);
	if (ret)
		dev_err(dcp->dev, "HDCP DPDEV notification failed: %d\n", ret);

	return ret;
}

static int dcp_hdcp_call(struct apple_epic_service *service, u16 group, u32 idx,
			 const void *data, size_t data_size,
			 void *reply, size_t reply_size)
{
	struct apple_dcp *dcp = service->ep->dcp;
	__le64 ready = cpu_to_le64(1);

	if (group)
		return -ENOSYS;

	if (reply && reply_size) {
		memset(reply, 0, reply_size);
		if (data && data_size)
			memcpy(reply, data, min(data_size, reply_size));
	}

	/*
	 * Command 7 asks whether the upper half of an auth-session pair is
	 * ready.  Native 26.6 returns one in the third u64; returning an all-zero
	 * blob leaves firmware polling this callback forever and prevents it
	 * from publishing the active 9/11 session pair.
	 */
	if (idx == 7 && (service->channel & 3) == 3 &&
	    reply && reply_size >= 3 * sizeof(ready))
		memcpy(reply + 2 * sizeof(ready), &ready, sizeof(ready));

	/* Keep the nested DPDEV notification ahead of the command 8 reply. */
	if (idx == 8)
		dcp_hdcp_notify_dpdev(dcp);

	/*
	 * Native 26.6 reads the HDCP2 MPRIME register through DPDEV while
	 * handling command 11 on the upper interface of the active auth-session
	 * pair.  Keep the nested DPDEV call ahead of the command 11 reply.
	 */
	if (idx == 11 && service->channel == dcp->hdcp_teardown_interface &&
	    !dcp->hdcp_mprime_attempted) {
		dcp->hdcp_mprime_attempted = true;
		dcp_hdcp_read_mprime(dcp);
	}

	return 0;
}

static const struct apple_epic_service_ops dcp_compact_aux_ops[] = {
	{
		.name = "*",
		.init = dcp_compact_aux_init,
		.call = dcp_compact_aux_call,
	},
	{},
};

static void dcp_hdcp_service_init(struct apple_epic_service *service,
				  const char *name, const char *class,
				  s64 unit)
{
	struct apple_dcp *dcp = service->ep->dcp;

	/*
	 * Interfaces 1 and 3 are the two HDCP controllers.  Native 26.6
	 * activates both, on opposite sides of IOMFB startup.
	 */
	if (service->channel == 1 || service->channel == 3) {
		dcp->hdcp_service[service->channel >> 1] = service;
		if (dcp->hdcp_service[0] &&
		    (dcp->hdcp_service[1] ||
		     (dcp_has_panel(dcp) && !enable_hdcp &&
		      dcp_retirement_transport_required(dcp))))
			complete_all(&dcp->hdcp_ready);
	}

	if (name && strstr(name, "hdcp-auth-sess") &&
	    (service->channel & 3) == 3) {
		dcp->hdcp_teardown_interface = service->channel;
		dcp->hdcp_mprime_attempted = false;
	}
}

static const struct apple_epic_service_ops dcp_hdcp_ops[] = {
	{
		.name = "*",
		.init = dcp_hdcp_service_init,
		.call = dcp_hdcp_call,
	},
	{},
};

static void dcp_dpavctrl_service_init(struct apple_epic_service *service,
				      const char *name, const char *class,
				      s64 unit)
{
	struct apple_dcp *dcp = service->ep->dcp;
	const char *service_class = class ?: name;

	/* Neo has one AV/DP pair on interfaces 1/3, rather than M4's quartet.
	 * The native host opens AV first, then releases the deferred DP service. */
	if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140 && dcp->phy) {
		if (service_class && strstr(service_class, "dcpav-controller-epic"))
			dcp->dpavctrl_av_controller[0] = service;
		if (service_class && strstr(service_class, "dcpdp-controller-epic")) {
			service->defer_start = true;
			dcp->dpavctrl_late_service = service;
		}
		if (dcp->dpavctrl_av_controller[0] && dcp->dpavctrl_late_service)
			complete_all(&dcp->dpavctrl_ready);
		return;
	}

	if (service_class && strstr(service_class, "dcpav-controller-epic"))
		dcp->dpavctrl_av_controller[!!(service->channel & BIT(2))] =
			service;

	if ((service->channel & 7) == 7) {
		service->defer_start = true;
		dcp->dpavctrl_late_service = service;
	}

	/* The internal panel announces only the AV controller on interface 5
	 * and the deferred DP controller on interface 7, not the HDMI quartet. */
	if (dcp_has_panel(dcp)) {
		if (dcp->dpavctrl_av_controller[1] && dcp->dpavctrl_late_service)
			complete_all(&dcp->dpavctrl_ready);
	} else if (service->ep->num_channels >= 4) {
		complete_all(&dcp->dpavctrl_ready);
	}
}

static const struct apple_epic_service_ops dcp_dpavctrl_ops[] = {
	{
		.name = "AppleDCPDPTXController",
		.init = dcp_dpavctrl_service_init,
		.call = dcp_compact_aux_call,
	},
	{
		.name = "dcpav-controller-epic",
		.init = dcp_dpavctrl_service_init,
		.call = dcp_compact_aux_call,
	},
	{
		.name = "dcpdp-controller-epic",
		.init = dcp_dpavctrl_service_init,
		.call = dcp_compact_aux_call,
	},
	{},
};

static int dcp_start_aux_ep(struct apple_dcp *dcp, u32 endpoint,
			    struct apple_dcp_afkep **out)
{
	int ret;

	*out = afk_init(dcp, endpoint, dcp_compact_aux_ops);
	if (IS_ERR(*out)) {
		ret = PTR_ERR(*out);
		*out = NULL;
		return ret;
	}

	ret = afk_start(*out);
	if (ret) {
		afk_shutdown(*out);
		*out = NULL;
	}

	return ret;
}

static int dcp_start_hdcp(struct apple_dcp *dcp)
{
	unsigned long timeout;
	int ret;

	init_completion(&dcp->hdcp_ready);
	dcp->hdcp_service[0] = NULL;
	dcp->hdcp_service[1] = NULL;
	dcp->hdcp_teardown_interface = 0;
	dcp->hdcp_mprime_attempted = false;
	dcp->hdcpep = afk_init(dcp, HDCP_ENDPOINT, dcp_hdcp_ops);
	if (IS_ERR(dcp->hdcpep)) {
		ret = PTR_ERR(dcp->hdcpep);
		dcp->hdcpep = NULL;
		return ret;
	}

	ret = afk_start(dcp->hdcpep);
	if (ret)
		return ret;

	timeout = wait_for_completion_timeout(&dcp->hdcp_ready,
					      msecs_to_jiffies(1000));
	if (!timeout)
		return -ETIMEDOUT;

	/* Ensure afk_recv_handle_compact_init() has started the service. */
	flush_workqueue(dcp->hdcpep->wq);
	return 0;
}

static int dcp_activate_hdcp(struct apple_dcp *dcp, unsigned int controller)
{
	__le64 request[4] = { 0, 0, cpu_to_le64(3), 0 };

	if (controller >= ARRAY_SIZE(dcp->hdcp_service) ||
	    !dcp->hdcp_service[controller])
		return -ENODEV;

	return afk_service_call(dcp->hdcp_service[controller], 4, 6,
				request, sizeof(request), 0,
				NULL, 0, sizeof(request));
}

static int dcp_start_dpavctrl(struct apple_dcp *dcp)
{
	unsigned long timeout;
	int ret;

	init_completion(&dcp->dpavctrl_ready);
	dcp->dpavctrlep = afk_init(dcp, DPAVCTRL_ENDPOINT,
				    dcp_dpavctrl_ops);
	if (IS_ERR(dcp->dpavctrlep)) {
		ret = PTR_ERR(dcp->dpavctrlep);
		dcp->dpavctrlep = NULL;
		return ret;
	}

	ret = afk_start(dcp->dpavctrlep);
	if (ret)
		return ret;

	timeout = wait_for_completion_timeout(&dcp->dpavctrl_ready,
					      msecs_to_jiffies(1000));
	if (!timeout)
		return -ETIMEDOUT;

	return 0;
}

static int dcp_activate_dpavctrl(struct apple_dcp *dcp)
{
	int i, ret;

	if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140 && dcp_has_panel(dcp)) {
		u8 request[32] = {}, response[32] = {};

		if (!dcp->dpavctrl_av_controller[1] ||
		    !dcp->dpavctrl_late_service)
			return -ENODEV;
		ret = afk_service_call(dcp->dpavctrl_av_controller[1], 0, 12,
				       request, sizeof(request), 0, response,
				       sizeof(response), 0);
		dev_info(
			dcp->dev,
			"private panel AV controller open result=%d reply=%*phN\n",
			ret, 32, response);
		if (ret)
			return ret;
		ret = afk_start_service(dcp->dpavctrl_late_service);
		dev_info(
			dcp->dev,
			"private panel deferred DP controller start result=%d\n",
			ret);
		return ret;
	}

	if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140 && dcp->phy) {
		u8 request[32] = { };

		if (!dcp->dpavctrl_av_controller[0] || !dcp->dpavctrl_late_service)
			return -ENODEV;
		ret = afk_service_call(dcp->dpavctrl_av_controller[0], 0, 12,
				       request, sizeof(request), 32, NULL, 0, 32);
		if (ret)
			return ret;
		dev_info(dcp->dev, "Neo AV controller opened; starting DP controller\n");
		return afk_start_service(dcp->dpavctrl_late_service);
	}

	/* The two AV controllers must be opened before the deferred interface. */
	for (i = 1; i >= 0; i--) {
		if (!dcp->dpavctrl_av_controller[i])
			return -ENODEV;
		ret = afk_service_call(dcp->dpavctrl_av_controller[i], 0, 12,
				       NULL, 0, 32, NULL, 0, 32);
		if (ret)
			return ret;
	}

	if (!dcp->dpavctrl_late_service)
		return -ENODEV;

	return afk_start_service(dcp->dpavctrl_late_service);
}

static void dcp_panel_aux_init(struct apple_epic_service *service,
			       const char *name, const char *class, s64 unit)
{
	/*
	 * PRIVATE: start only the service classes observed starting natively.
	 * Keep the test and disp0 notification services deferred.
	 */
	static const char *const native_classes[] = {
		"dcpexpert-service",	     "md-manager",
		"dcpav-power-epic",	     "dcpav-device-epic",
		"dcpdp-device-epic",	     "dcpav-sac-epic",
		"dcpav-video-interface-epi", "dcpav-service-epic",
		"dcpdp-service-epic",	     "dcpdptx-hdcp-interface",
	};
	service->defer_start = true;
	for (unsigned int i = 0; i < ARRAY_SIZE(native_classes); i++)
		if (strstr(name, native_classes[i])) {
			service->defer_start = false;
			break;
		}
}

static const struct apple_epic_service_ops dcp_panel_aux_ops[] = {
	{ .name = "*",
	  .init = dcp_panel_aux_init,
	  .call = dcp_compact_aux_call },
	{},
};

static struct apple_dcp_afkep *neo_existing_afk(struct apple_dcp *dcp, u32 ep)
{
	switch (ep) {
	case SYSTEM_ENDPOINT:
		return dcp->systemep;
	case DCP_EXPERT_ENDPOINT:
		return dcp->expertep;
	case DISP0_ENDPOINT:
		return dcp->ibootep;
	case DPAVCTRL_ENDPOINT:
		return dcp->dpavctrlep;
	case EPIC25_ENDPOINT:
		return dcp->epicep25;
	case DPDEV_ENDPOINT:
		return dcp->dpdevep;
	case DPSAC_ENDPOINT:
		return dcp->dpsacep;
	case DPAVSERV_ENDPOINT:
		return dcp->dcpavservep;
	case AV_ENDPOINT:
		return dcp->avauxep ?: dcp->avep;
	case DPTX_ENDPOINT:
		return dcp->dptxep;
	case HDCP_ENDPOINT:
		return dcp->hdcpep;
	case EPIC2C_ENDPOINT:
		if ((dcp->phy || dcp_typec_managed(dcp)) &&
		    (dcp->hw.dptx_endpoint == EPIC2C_ENDPOINT ||
		     dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140))
			return dcp->dptxep;
		return dcp->epicep2c;
	case REMOTE_ALLOC_ENDPOINT:
		return dcp->remoteallocep;
	default:
		return NULL;
	}
}

static int neo_diag_start_all(struct apple_dcp *dcp)
{
	int ret;

	if (dcp->fw_compat != DCP_FIRMWARE_V_26_6_T8140)
		return 0;
	for (unsigned int ep = SYSTEM_ENDPOINT + 1; ep < IOMFB_ENDPOINT; ep++) {
		struct apple_dcp_afkep **out =
			&dcp->diag_aux_eps[ep - SYSTEM_ENDPOINT];
		if (!apple_rtkit_has_endpoint(dcp->rtk, ep) ||
		    neo_existing_afk(dcp, ep) || *out)
			continue;
		*out = afk_init(dcp, ep, dcp_panel_aux_ops);
		if (IS_ERR(*out)) {
			ret = PTR_ERR(*out);
			*out = NULL;
			return ret;
		}
		ret = afk_start(*out);
		if (ret)
			return ret;
		flush_workqueue((*out)->wq);
	}
	dev_info(
		dcp->dev,
		"private all native AFK transports started with original AV/SAC owners retained\n");
	return 0;
}

static int neo_diag_idle_protected_peer(void *cookie)
{
	return neo_diag_quiesce_unused_host(cookie);
}
static int neo_diag_idle_one(struct apple_dcp *dcp)
{
	int ret;

	if (dcp->diag_idle_done)
		return -EALREADY;
	dcp->diag_idle_done = true;
	ret = iomfb_panel_prepare_idle(dcp);
	if (ret)
		return ret;
	for (int ep = IOMFB_ENDPOINT - 1; ep >= SYSTEM_ENDPOINT; ep--) {
		struct apple_dcp_afkep *afk = neo_existing_afk(dcp, ep);

		if (!afk)
			afk = dcp->diag_aux_eps[ep - SYSTEM_ENDPOINT];
		if (!afk)
			continue;
		ret = afk_set_idle(afk, true);
		if (ret)
			return ret;
		flush_workqueue(afk->wq);
	}
	ret = apple_rtkit_idle_with_peer(dcp->rtk, neo_diag_idle_protected_peer,
					 dcp);
	if (!ret)
		ret = apple_rtkit_suspend_retained(dcp->rtk);
	if (!ret) {
		u32 status;

		ret = readl_poll_timeout(
			dcp->coproc_reg + APPLE_DCP_COPROC_CPU_STATUS, status,
			status & APPLE_DCP_COPROC_CPU_STATUS_STOPPED, 10,
			APPLE_DCP_RETAINED_STOP_TIMEOUT_US);
		dev_info(
			dcp->dev,
			"private retained stop readiness status=%#x result=%d\n",
			status, ret);
	}
	if (!ret) {
		u32 control =
			readl(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		writel(control & ~APPLE_DCP_COPROC_CPU_CONTROL_RUN,
		       dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		dev_info(dcp->dev, "private retained CPU stop: control=%#x\n",
			 readl(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL));
		{
			ret = pm_runtime_put_sync_suspend(dcp->dev);
			dev_info(
				dcp->dev,
				"private DCP domain suspend result=%d suspended=%u\n",
				ret, pm_runtime_suspended(dcp->dev));
			if (ret < 0)
				return ret;
		}
		dcp->diag_idle_complete = true;
	}
	dev_info(dcp->dev,
		 "private complete idle with matched service opens result=%d\n",
		 ret);
	return ret;
}

static int neo_diag_resume_one(struct apple_dcp *dcp)
{
	int ret;

	if (!dcp->diag_idle_done)
		return 0;
	if (!dcp->diag_idle_complete)
		return -EIO;
	{
		ret = pm_runtime_resume_and_get(dcp->dev);
		dev_info(dcp->dev,
			 "private DCP domain resume result=%d active=%u\n", ret,
			 pm_runtime_active(dcp->dev));
		if (ret < 0)
			return ret;
		ret = neo_diag_pmgr_order_status(dcp);
		if (ret)
			return ret;
	}
	ret = apple_rtkit_prepare_retained_resume(dcp->rtk);
	if (ret)
		return ret;
	{
		u32 control =
			readl(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		writel(control | APPLE_DCP_COPROC_CPU_CONTROL_RUN,
		       dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		readl(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
	}
	ret = apple_rtkit_boot(dcp->rtk);
	dev_info(dcp->dev,
		 "private retained CPU restart/RTKit boot result=%d\n", ret);
	if (ret)
		return ret;
	/*
	 * CPU restart publishes a new HELLO to every host. Complete the unused
	 * protected host handshake again before allowing display work to resume.
	 */
	if (dcp_has_panel(dcp)) {
		ret = neo_diag_resume_unused_host(dcp);
		dev_info(
			dcp->dev,
			"private protected host rehandshake after restart result=%d\n",
			ret);
		if (ret)
			return ret;
	}
	for (int ep = SYSTEM_ENDPOINT; ep < IOMFB_ENDPOINT; ep++) {
		struct apple_dcp_afkep *afk = neo_existing_afk(dcp, ep);

		if (!afk)
			afk = dcp->diag_aux_eps[ep - SYSTEM_ENDPOINT];
		if (!afk)
			continue;
		ret = afk_set_idle(afk, false);
		if (ret)
			return ret;
		flush_workqueue(afk->wq);
	}
	dcp->diag_idle_done = false;
	dcp->diag_idle_complete = false;
	dev_info(dcp->dev, "private retained transport resume complete\n");
	return 0;
}

static int neo_diag_idle_secondary(void)
{
	struct device_node *n = of_find_node_by_path("/soc/dcp@416e00000");
	struct platform_device *pdev;
	struct apple_dcp *other;
	int ret;

	if (!n)
		return -ENODEV;
	pdev = of_find_device_by_node(n);
	of_node_put(n);
	if (!pdev)
		return -ENODEV;
	other = platform_get_drvdata(pdev);
	if (!other || dcp_has_panel(other) || !other->connector ||
	    other->connector->connected)
		ret = -EBUSY;
	else if (other->retirement || other->diag_idle_complete ||
		 other->cpu_pm_dev)
		ret = 0;
	else
		ret = neo_diag_idle_one(other);
	dev_info(&pdev->dev, "private secondary idle result=%d\n", ret);
	put_device(&pdev->dev);
	return ret;
}

int dcp_start(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	bool v26_6 = dcp_fw_is_26_6(dcp);
	int ret;

	init_completion(&dcp->start_done);

	/*
	 * Do not wake RTKit from component bind.  All DCP components are bound
	 * before appledrm starts their application endpoints, and newer firmware
	 * does not tolerate being left running with those endpoints unserviced.
	 * Wake each coprocessor only once its endpoint handlers are ready to run.
	 */
	ret = apple_rtkit_wake(dcp->rtk);
	if (ret)
		return dev_err_probe(dcp->dev, ret,
				     "Failed to acquire RTKit: %d\n", ret);

	for (unsigned int ep = 0x20; ep < 0x40; ep++)
		if (apple_rtkit_has_endpoint(dcp->rtk, ep))
			dev_info(dcp->dev, "Advertised application endpoint: 0x%02x\n", ep);

	/* start RTKit endpoints */
	ret = systemep_init(dcp);
	if (ret)
		dev_warn(dcp->dev, "Failed to start system endpoint: %d\n", ret);

	/* 26.6 starts the IOMFB transport before constructing its HDMI controller
	 * graph, but does not bind shared memory until the graph is complete. */
	if (v26_6) {
		ret = apple_rtkit_start_ep(dcp->rtk, IOMFB_ENDPOINT);
		if (ret)
			return dev_err_probe(dcp->dev, ret,
					     "Failed to start IOMFB transport endpoint\n");

	}

	if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140 && dcp_has_panel(dcp)) {
		ret = dcp_start_dpavctrl(dcp);
		if (!ret) {
			flush_workqueue(dcp->dpavctrlep->wq);
			ret = dcp_activate_dpavctrl(dcp);
		}
		if (ret)
			dev_warn(
				dcp->dev,
				"private panel AV initialization incomplete: %d\n",
				ret);
		ret = panel_sac_start(dcp);
		if (ret)
			dev_warn(
				dcp->dev,
				"private panel SAC initialization incomplete: %d\n",
				ret);
	}

	if (v26_6 && dcp->fw_compat != DCP_FIRMWARE_V_26_6_T8140) {
		init_completion(&dcp->dpdev_ready);
		dcp->dpdev_service = NULL;
		if (apple_rtkit_has_endpoint(dcp->rtk, DPDEV_ENDPOINT)) {
			ret = dcp_start_aux_ep(dcp, DPDEV_ENDPOINT, &dcp->dpdevep);
			if (ret)
				return dev_err_probe(dcp->dev, ret,
						     "Failed to start DPDEV endpoint\n");
		}

		ret = dcp_start_dpavctrl(dcp);
		if (ret)
			return dev_err_probe(dcp->dev, ret,
					     "Failed to initialize DPAVCTRL endpoint\n");

		if (apple_rtkit_has_endpoint(dcp->rtk, DPSAC_ENDPOINT)) {
			ret = dcp_start_aux_ep(dcp, DPSAC_ENDPOINT, &dcp->dpsacep);
			if (ret)
				return dev_err_probe(dcp->dev, ret,
						     "Failed to start DPSAC endpoint\n");
		}

		/*
		 * The 26.6 AV endpoint is compact, but its audio service still uses
		 * the established DCPAV command ABI.  Let the audio-aware endpoint
		 * own 0x29 when requested; starting the generic endpoint here would
		 * make the later avep_init() call a permanent no-op.
		 */
#if IS_ENABLED(CONFIG_DRM_APPLE_AUDIO)
		if (hdmi_audio && dcp_rs_audio_cmds(dcp->chip_profile, NULL))
			ret = avep_init(dcp);
		else
#endif
			ret = dcp_start_aux_ep(dcp, AV_ENDPOINT, &dcp->avauxep);
		if (ret)
			return dev_err_probe(dcp->dev, ret,
					     "Failed to start AV endpoint\n");

		ret = dcp_start_aux_ep(dcp, REMOTE_ALLOC_ENDPOINT,
				       &dcp->remoteallocep);
		if (ret)
			return dev_err_probe(dcp->dev, ret,
					     "Failed to start REMOTEALLOC endpoint\n");
	}

	if (!v26_6 && unstable_edid && !dcp_has_panel(dcp)) {
		ret = dpavservep_init(dcp);
		if (ret)
			dev_warn(dcp->dev, "Failed to start DPAVSERV endpoint: %d",
				 ret);
	}

	if ((dcp->phy || dcp_typec_managed(dcp)) &&
	    dcp->fw_compat >= DCP_FIRMWARE_V_13_5) {
		ret = ibootep_init(dcp);
		if (ret)
			dev_warn(dcp->dev, "Failed to start IBOOT endpoint: %d\n",
				 ret);

		if (v26_6) {
			if (dcp->fw_compat != DCP_FIRMWARE_V_26_6_T8140 &&
			    dcp->hw.dptx_endpoint != EPIC2C_ENDPOINT) {
				ret = dcp_start_aux_ep(dcp, EPIC2C_ENDPOINT,
						       &dcp->epicep2c);
				if (ret)
					return dev_err_probe(dcp->dev, ret,
							     "Failed to start EPIC2C endpoint\n");
			}

			if (unstable_edid && !dcp_has_panel(dcp)) {
				ret = dpavservep_init(dcp);
				if (ret)
					return dev_err_probe(dcp->dev, ret,
							     "Failed to start DPAVSERV endpoint\n");
			}

			ret = dcp_start_aux_ep(dcp, DCP_EXPERT_ENDPOINT,
					       &dcp->expertep);
			if (ret)
				return dev_err_probe(dcp->dev, ret,
						     "Failed to start DCP expert endpoint\n");

			ret = dcp_start_aux_ep(dcp, EPIC25_ENDPOINT,
					       &dcp->epicep25);
			if (ret)
				return dev_err_probe(dcp->dev, ret,
						     "Failed to start EPIC25 endpoint\n");
		}

		if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140) {
			ret = dcp_start_dpavctrl(dcp);
			if (ret)
				return dev_err_probe(dcp->dev, ret,
						     "Failed to initialize Neo AV controllers\n");
		}

		/*
		 * An internal eDP panel driven through the DPTX PHY (M4 MacBook
		 * Air) needs the PHY powered, but its firmware runs the panel as
		 * disp0 and offers no dcpdptx-port services: waiting for them
		 * only times out.
		 */
		ret = dcp_has_panel(dcp) &&
		      dcp->fw_compat != DCP_FIRMWARE_V_26_6_T8140 ?
		      0 : dptxep_init(dcp);
		if (ret) {
			dev_warn(dcp->dev, "Failed to start DPTX endpoint: %d\n",
				 ret);
#ifdef DCP_DPTX_DISCONNECT_ON_INIT
		/*
		 * This disconnect / connect cycle on init is only necessary
		 * when using dcp0 on j473, j474s and presumedly j475c.
		 * Since dcp0 is not used at the moment let's avoid this
		 * since it is possibly the cause for startup issues.
		 */
		} else if (dcp->dptxport[0].enabled) {
			bool connected;
			/* force disconnect on start - necessary if the display
			 * is already up from m1n1
			 */
			dptxport_set_hpd(dcp->dptxport[0].service, false);
			dptxport_release_display(dcp->dptxport[0].service);
			usleep_range(10 * USEC_PER_MSEC, 25 * USEC_PER_MSEC);

			connected = gpiod_get_value_cansleep(dcp->hdmi_hpd);
			dev_info(dcp->dev, "%s: DP2HDMI HPD connected:%d\n", __func__, connected);

			// necessary on j473/j474 but not on j314c
			if (connected)
				dcp_dptx_connect(dcp, 0);
#endif
		}
		/*
		 * A Type-C link starts only after PD has configured the PHY and
		 * HPD; a fixed HDMI port with an HPD GPIO likewise starts only
		 * when a sink is actually connected.
		 */
		if (v26_6 && !ret && dcp->dptxport[0].enabled &&
		    !dcp_typec_managed(dcp) &&
		    (!dcp->hdmi_hpd || gpiod_get_value_cansleep(dcp->hdmi_hpd))) {
			ret = dcp_dptx_connect(dcp, 0);
			if (ret)
				dev_warn(dcp->dev,
					 "Failed to connect DPTX port during startup: %d\n",
					 ret);
		}
		if (v26_6 && (enable_hdcp ||
			     dcp_retirement_transport_required(dcp))) {
			if (dcp->hw.dptx_endpoint == EPIC2C_ENDPOINT && !enable_hdcp) {
				/*
				 * On SoCs whose DPTX port lives on 0x2c, HDCP
				 * interfaces sit on 0x2d (already started as
				 * remoteallocep). Still start 0x2b if advertised
				 * so retained retirement quiesces every active
				 * transport.
				 */
				if (apple_rtkit_has_endpoint(dcp->rtk, HDCP_ENDPOINT)) {
					ret = dcp_start_aux_ep(dcp, HDCP_ENDPOINT,
							       &dcp->hdcpep);
					if (ret)
						return dev_err_probe(dcp->dev, ret,
								     "Failed to start HDCP endpoint\n");
				}
			} else {
				ret = dcp_start_hdcp(dcp);
				if (ret)
					return dev_err_probe(dcp->dev, ret,
							     "Failed to start HDCP endpoint\n");

				/* Retirement needs the complete retained transport set, not
				 * content protection or an active HDCP controller.
				 */
				ret = enable_hdcp ? dcp_activate_hdcp(dcp, 0) : 0;
				if (ret)
					return dev_err_probe(dcp->dev, ret,
							     "Failed to activate first HDCP controller\n");
			}
		}
		if (v26_6 && (enable_dpavctrl || dcp_typec_managed(dcp) ||
			     dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140)) {
			/*
			 * DPAV owns link-control services used during ordinary plug and
			 * unplug, even when content protection is disabled.  Keeping its
			 * activation under enable_hdcp leaves the deferred controller
			 * unopened and DCP asserts while stopping the upstream link.
			 */
			ret = dcp_activate_dpavctrl(dcp);
			if (ret)
				return dev_err_probe(dcp->dev, ret,
						     "Failed to activate DPAV controllers\n");
		}
	} else if (dcp->phy) {
		dev_warn(dcp->dev, "OS firmware incompatible with dptxport EP\n");
	}

	ret = neo_diag_start_all(dcp);
	if (ret)
		return ret;
	ret = iomfb_start_rtkit(dcp);
	if (ret)
		dev_err(dcp->dev, "Failed to start IOMFB endpoint: %d\n", ret);
	else if (v26_6 && enable_hdcp && dcp->hdcpep) {
		ret = dcp_activate_hdcp(dcp, 1);
		if (ret)
			dev_err(dcp->dev, "Failed to activate second HDCP controller: %d\n",
				ret);
	}

#if IS_ENABLED(CONFIG_DRM_APPLE_AUDIO)
	if (hdmi_audio && !dcp->avep && !dcp->avauxep &&
	    dcp_rs_audio_cmds(dcp->chip_profile, NULL)) {
		ret = avep_init(dcp);
		if (ret)
			dev_warn(dcp->dev, "Failed to start AV endpoint: %d", ret);
		ret = 0;
	}
#endif

	return ret;
}

static void _dcp_poweroff(struct apple_dcp *dcp)
{
	iomfb_poweroff(dcp);
}

static int dcp_enable_dp2hdmi_hpd(struct apple_dcp *dcp)
{
	// check HPD state before enabling the edge triggered IRQ
	if (dcp->hdmi_hpd) {
		bool connected = gpiod_get_value_cansleep(dcp->hdmi_hpd);
		dev_info(dcp->dev, "%s: DP2HDMI HPD connected:%d\n", __func__, connected);

		if (connected)
			dcp_dptx_connect(dcp, 0);
		else if (!dcp_retirement_transport_required(dcp))
			_dcp_poweroff(dcp);
	}

	if (dcp->hdmi_hpd_irq)
		enable_irq(dcp->hdmi_hpd_irq);

	if (dcp_retirement_is_primary(dcp)) {
		dcp_lifecycle_lock();
		dcp_retirement_ready_locked(dcp);
		dcp_lifecycle_unlock();
	}
	dcp_typec_set_ready(dcp, true);
	if (dcp->typec_hpd_mux) {
		spin_lock_irq(&dcp->typec_hpd_lock);
		dcp->typec_hpd_ready = true;
		spin_unlock_irq(&dcp->typec_hpd_lock);
		queue_work(system_unbound_wq, &dcp->typec_hpd_work);
	}

	return 0;
}

int dcp_wait_ready(struct platform_device *pdev, u64 timeout)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	int ret;

	if (dcp->crashed)
		return -ENODEV;
	if (dcp->active) {
		ret = neo_diag_display_transport_init(dcp);
		if (ret)
			return ret;
		return dcp_enable_dp2hdmi_hpd(dcp);
	}
	if (timeout <= 0)
		return -ETIMEDOUT;

	ret = wait_for_completion_timeout(&dcp->start_done, timeout);
	if (ret < 0)
		return ret;

	if (dcp->crashed)
		return -ENODEV;

	if (dcp->active) {
		ret = neo_diag_display_transport_init(dcp);
		if (ret)
			return ret;
		dcp_enable_dp2hdmi_hpd(dcp);
	}

	return dcp->active ? 0 : -ETIMEDOUT;
}

static void __maybe_unused dcp_sleep(struct apple_dcp *dcp)
{
	iomfb_sleep(dcp);
}

void dcp_poweron(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	if (dcp->diag_idle_done) {
		int ret = neo_diag_resume_one(dcp);

		if (ret) {
			dev_err(dcp->dev,
				"private retained resume failed: %d; reboot required\n",
				ret);
			return;
		}
	}

	dcp_retirement_note_use(dcp);

	if (dcp->hotplug_keepalive) {
		dev_info(dcp->dev,
			 "reusing live IOMFB state after external hotplug\n");
		dcp->hotplug_keepalive = false;
		dcp->valid_mode = false;
		return;
	}

	if (dcp->hdmi_hpd) {
		bool connected = gpiod_get_value_cansleep(dcp->hdmi_hpd);
		dev_info(dcp->dev, "%s: DP2HDMI HPD connected:%d\n", __func__, connected);

		if (connected)
			dcp_dptx_connect(dcp, 0);
	}

	iomfb_poweron(dcp);

	if (dcp->avep)
		av_service_connect(dcp);
}

void dcp_poweroff(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	if (dcp->diag_idle_done)
		return;

	if (dcp_retirement_defer_poweroff(dcp))
		return;

	/*
	 * Keep the 26.6 external IOMFB instance alive while isolating the HPD
	 * crash.  The DPTX/AV link has already been released by the out-of-band
	 * disconnect path, but the firmware's display-power-off sequence crashes
	 * after disabling ALPM on T8132.  A later atomic enable must modeset the
	 * still-live instance instead of sending a second power-on sequence.
	 */
	if (dcp_fw_is_26_6(dcp) && !dcp->main_display &&
	    dcp->connector && !dcp->connector->connected) {
		dev_info(dcp->dev,
			 "keeping IOMFB alive across external connector disconnect\n");
		dcp->hotplug_keepalive = true;
		dcp->valid_mode = false;
		if (dcp->hdmi_hpd && !gpiod_get_value_cansleep(dcp->hdmi_hpd))
			dcp_dptx_disconnect(dcp, 0);
		dcp_retirement_crtc_off(dcp);
		return;
	}

	if (dcp->avep)
		av_service_disconnect(dcp);

	_dcp_poweroff(dcp);
	if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140 && dcp_has_panel(dcp) &&
	    !dcp->diag_idle_done && !dcp->unbinding) {
		int idle_result = neo_diag_idle_secondary();

		if (!idle_result)
			idle_result = neo_diag_idle_one(dcp);
		dev_info(dcp->dev,
			 "private off-only matched-open idle overall=%d\n",
			 idle_result);
	}

	if (dcp->hdmi_hpd) {
		bool connected = gpiod_get_value_cansleep(dcp->hdmi_hpd);
		if (!connected) {
			disconnected_hpd_event(dcp->connector);
			dcp_dptx_disconnect(dcp, 0);
		}
	}
}

static void dcp_work_register_backlight(struct work_struct *work)
{
	int ret;
	struct apple_dcp *dcp;

	dcp = container_of(work, struct apple_dcp, bl_register_wq);

	mutex_lock(&dcp->bl_register_mutex);
	if (dcp->brightness.bl_dev)
		goto out_unlock;

	/* try to register backlight device, */
	ret = dcp_backlight_register(dcp);
	if (ret) {
		dev_err(dcp->dev, "Unable to register backlight device\n");
		dcp->brightness.maximum = 0;
	}

out_unlock:
	mutex_unlock(&dcp->bl_register_mutex);
}

static void dcp_work_update_backlight(struct work_struct *work)
{
	struct apple_dcp *dcp;

	dcp = container_of(work, struct apple_dcp, bl_update_wq);

	dcp_backlight_update(dcp);
}

static int dcp_create_piodma_iommu_dev(struct apple_dcp *dcp)
{
	int ret;
	struct device_node *node __free(device_node) = of_get_child_by_name(dcp->dev->of_node, "piodma");

	if (!node)
		return dev_err_probe(dcp->dev, -ENODEV,
				     "Failed to get piodma child DT node\n");

	dcp->piodma = of_platform_device_create(node, NULL, dcp->dev);
	if (!dcp->piodma)
		return dev_err_probe(dcp->dev, -ENODEV, "Failed to create piodma pdev for %pOF\n", node);

	ret = dma_set_mask_and_coherent(&dcp->piodma->dev, DMA_BIT_MASK(42));
	if (ret)
		goto err_destroy_pdev;

	ret = of_dma_configure(&dcp->piodma->dev, node, true);
	if (ret) {
		ret = dev_err_probe(dcp->dev, ret,
			"Failed to configure IOMMU child DMA\n");
		goto err_destroy_pdev;
	}

	dcp->iommu_dom = iommu_get_domain_for_dev(&dcp->piodma->dev);
	if (IS_ERR(dcp->iommu_dom)) {
		ret = dev_err_probe(dcp->dev, PTR_ERR(dcp->iommu_dom),
				    "Failed to get default iommu domain for "
				    "piodma device\n");
		dcp->iommu_dom = NULL;
		goto err_destroy_pdev;
	}

	return 0;
err_destroy_pdev:
	of_platform_device_destroy(&dcp->piodma->dev, NULL);
	return ret;
}

static int dcp_get_bw_scratch_reg(struct apple_dcp *dcp, u32 expected)
{
	struct of_phandle_args ph_args;
	u32 addr_idx, disp_idx, offset;
	int ret;

	ret = of_parse_phandle_with_args(dcp->dev->of_node, "apple,bw-scratch",
				   "#apple,bw-scratch-cells", 0, &ph_args);
	if (ret < 0) {
		dev_err(dcp->dev, "Failed to read 'apple,bw-scratch': %d\n", ret);
		return ret;
	}

	if (ph_args.args_count != 3) {
		dev_err(dcp->dev, "Unexpected 'apple,bw-scratch' arg count %d\n",
			ph_args.args_count);
		ret = -EINVAL;
		goto err_of_node_put;
	}

	addr_idx = ph_args.args[0];
	disp_idx = ph_args.args[1];
	offset = ph_args.args[2];

	if (disp_idx != expected || disp_idx >= MAX_DISP_REGISTERS) {
		dev_err(dcp->dev, "Unexpected disp_reg value in 'apple,bw-scratch': %d\n",
			disp_idx);
		ret = -EINVAL;
		goto err_of_node_put;
	}

	ret = of_address_to_resource(ph_args.np, addr_idx, &dcp->disp_bw_scratch_res);
	if (ret < 0) {
		dev_err(dcp->dev, "Failed to get 'apple,bw-scratch' resource %d from %pOF\n",
			addr_idx, ph_args.np);
		goto err_of_node_put;
	}
	if (offset > resource_size(&dcp->disp_bw_scratch_res) - 4) {
		ret = -EINVAL;
		goto err_of_node_put;
	}

	dcp->disp_registers[disp_idx] = &dcp->disp_bw_scratch_res;
	dcp->disp_bw_scratch_index = disp_idx;
	dcp->disp_bw_scratch_offset = offset;
	ret = 0;

err_of_node_put:
	of_node_put(ph_args.np);
	return ret;
}

static int dcp_get_bw_doorbell_reg(struct apple_dcp *dcp, u32 expected)
{
	struct of_phandle_args ph_args;
	u32 addr_idx, disp_idx;
	int ret;

	ret = of_parse_phandle_with_args(dcp->dev->of_node, "apple,bw-doorbell",
				   "#apple,bw-doorbell-cells", 0, &ph_args);
	if (ret < 0) {
		dev_err(dcp->dev, "Failed to read 'apple,bw-doorbell': %d\n", ret);
		return ret;
	}

	if (ph_args.args_count != 2) {
		dev_err(dcp->dev, "Unexpected 'apple,bw-doorbell' arg count %d\n",
			ph_args.args_count);
		ret = -EINVAL;
		goto err_of_node_put;
	}

	addr_idx = ph_args.args[0];
	disp_idx = ph_args.args[1];

	if (disp_idx != expected || disp_idx >= MAX_DISP_REGISTERS) {
		dev_err(dcp->dev, "Unexpected disp_reg value in 'apple,bw-doorbell': %d\n",
			disp_idx);
		ret = -EINVAL;
		goto err_of_node_put;
	}

	ret = of_address_to_resource(ph_args.np, addr_idx, &dcp->disp_bw_doorbell_res);
	if (ret < 0) {
		dev_err(dcp->dev, "Failed to get 'apple,bw-doorbell' resource %d from %pOF\n",
			addr_idx, ph_args.np);
		goto err_of_node_put;
	}
	dcp->disp_bw_doorbell_index = disp_idx;
	dcp->disp_registers[disp_idx] = &dcp->disp_bw_doorbell_res;
	ret = 0;

err_of_node_put:
	of_node_put(ph_args.np);
	return ret;
}

static int dcp_get_disp_regs(struct apple_dcp *dcp)
{
	struct platform_device *pdev = to_platform_device(dcp->dev);
	int count = pdev->num_resources - 1;
	int i, ret;

	if (count <= 0 || count > MAX_DISP_REGISTERS)
		return -EINVAL;

	for (i = 0; i < count; ++i) {
		dcp->disp_registers[i] =
			platform_get_resource(pdev, IORESOURCE_MEM, 1 + i);
	}

	/* load pmgr bandwidth scratch resource and offset */
	ret = dcp_get_bw_scratch_reg(dcp, count);
	if (ret < 0)
		return ret;
	count += 1;

	/* load pmgr bandwidth doorbell resource if present (only on t8103) */
	if (of_property_present(dcp->dev->of_node, "apple,bw-doorbell")) {
		ret = dcp_get_bw_doorbell_reg(dcp, count);
		if (ret < 0)
			return ret;
		count += 1;
	}

	dcp->nr_disp_registers = count;
	return 0;
}

#define DCP_FW_VERSION_MIN_LEN	3
#define DCP_FW_VERSION_MAX_LEN	5
#define DCP_FW_VERSION_STR_LEN	(DCP_FW_VERSION_MAX_LEN * 4)

static int dcp_read_fw_version(struct device *dev, const char *name,
			       char *version_str)
{
	u32 ver[DCP_FW_VERSION_MAX_LEN];
	int len_str;
	int len;

	len = of_property_read_variable_u32_array(dev->of_node, name, ver,
						  DCP_FW_VERSION_MIN_LEN,
						  DCP_FW_VERSION_MAX_LEN);

	switch (len) {
	case 3:
		len_str = scnprintf(version_str, DCP_FW_VERSION_STR_LEN,
				    "%d.%d.%d", ver[0], ver[1], ver[2]);
		break;
	case 4:
		len_str = scnprintf(version_str, DCP_FW_VERSION_STR_LEN,
				    "%d.%d.%d.%d", ver[0], ver[1], ver[2],
				    ver[3]);
		break;
	case 5:
		len_str = scnprintf(version_str, DCP_FW_VERSION_STR_LEN,
				    "%d.%d.%d.%d.%d", ver[0], ver[1], ver[2],
				    ver[3], ver[4]);
		break;
	default:
		len_str = strscpy(version_str, "UNKNOWN",
				  DCP_FW_VERSION_STR_LEN);
		if (len >= 0)
			len = -EOVERFLOW;
		break;
	}

	if (len_str >= DCP_FW_VERSION_STR_LEN)
		dev_warn(dev, "'%s' truncated: '%s'\n", name, version_str);

	return len;
}

static enum dcp_firmware_version dcp_check_firmware_version(struct device *dev,
							    u32 *chip_profile_out)
{
	char compat_str[DCP_FW_VERSION_STR_LEN] = {};
	char fw_str[DCP_FW_VERSION_STR_LEN] = {};
	struct property *prop;
	const char *dt_compat = NULL;
	const char *selected_compat = NULL;
	bool matched_soc = false;
	u32 chip = DCP_RS_CHIP_UNKNOWN;

	dcp_read_fw_version(dev, "apple,firmware-version", fw_str);
	dcp_read_fw_version(dev, "apple,firmware-compat", compat_str);

	of_property_for_each_string(dev->of_node, "compatible", prop, dt_compat) {
		if (!selected_compat)
			selected_compat = dt_compat;
		if (dcp_rs_is_soc_compat(dt_compat)) {
			selected_compat = dt_compat;
			matched_soc = true;
			chip = dcp_rs_select_chip(dt_compat, fw_str, compat_str);
			break;
		}
	}
	if (!matched_soc)
		chip = dcp_rs_select_chip(selected_compat ?: "", fw_str, compat_str);
	dt_compat = selected_compat;
	if (chip_profile_out)
		*chip_profile_out = chip;

	switch (chip) {
	case DCP_RS_CHIP_M1_V12_3:
		return DCP_FIRMWARE_V_12_3;
	case DCP_RS_CHIP_M1_V13_5:
		return DCP_FIRMWARE_V_13_5;
	case DCP_RS_CHIP_M1_V14_7:
		return DCP_FIRMWARE_V_14_7;
	case DCP_RS_CHIP_M4:
	case DCP_RS_CHIP_M4_MAX:
		return DCP_FIRMWARE_V_26_6;
	case DCP_RS_CHIP_A18_PRO:
		return DCP_FIRMWARE_V_26_6_T8140;
	case DCP_RS_CHIP_M5:
		return DCP_FIRMWARE_V_27_3_T8142;
	default:
		dev_err(dev, "DCP compat %s (FW: %s, compat: %s) is not supported\n",
			dt_compat ?: "<none>", fw_str, compat_str);
		return DCP_FIRMWARE_UNKNOWN;
	}
}

static int dcp_comp_bind(struct device *dev, struct device *main, void *data)
{
	struct device_node *panel_np;
	struct apple_dcp *dcp = dev_get_drvdata(dev);
	u32 cpu_ctrl;
	int ret;

	dcp->unbinding = false;

	ret = dma_set_mask_and_coherent(dev, DMA_BIT_MASK(42));
	if (ret)
		return ret;

	dcp->coproc_reg = devm_platform_ioremap_resource_byname(to_platform_device(dev), "coproc");
	if (IS_ERR(dcp->coproc_reg))
		return PTR_ERR(dcp->coproc_reg);

	of_property_read_u32(dev->of_node, "apple,dcp-index",
					   &dcp->index);
	of_property_read_u32(dev->of_node, "apple,dptx-phy",
					   &dcp->dptx_phy);
	of_property_read_u32(dev->of_node, "apple,dptx-die",
					   &dcp->dptx_die);
	if (dcp->index || dcp->dptx_phy || dcp->dptx_die)
		dev_info(dev, "DCP index:%u dptx target phy: %u dptx die: %u\n",
			 dcp->index, dcp->dptx_phy, dcp->dptx_die);
	mutex_init(&dcp->hpd_mutex);

	if (!show_notch)
		ret = of_property_read_u32(dev->of_node, "apple,notch-height",
					   &dcp->notch_height);

	if (dcp->notch_height > MAX_NOTCH_HEIGHT)
		dcp->notch_height = MAX_NOTCH_HEIGHT;
	if (dcp->notch_height > 0)
		dev_info(dev, "Detected display with notch of %u pixel\n", dcp->notch_height);

	/* initialize brightness scale to a sensible default to avoid divide by 0*/
	dcp->brightness.scale = 65536;
	dcp->brightness.actual_nits = -1;
	panel_np = of_get_compatible_child(dev->of_node, "apple,panel-mini-led");
	if (panel_np)
		dcp->panel.has_mini_led = true;
	else
		panel_np = of_get_compatible_child(dev->of_node, "apple,panel");

	if (panel_np) {
		const char height_prop[2][16] = { "adj-height-mm", "height-mm" };

		if (of_device_is_available(panel_np)) {
			ret = of_property_read_u32(panel_np, "apple,max-brightness",
						   &dcp->brightness.maximum);
			if (ret)
				dev_err(dev, "Missing property 'apple,max-brightness'\n");
		}

		of_property_read_u32(panel_np, "width-mm", &dcp->panel.width_mm);
		/* use adjusted height as long as the notch is hidden */
		of_property_read_u32(panel_np, height_prop[!dcp->notch_height],
				     &dcp->panel.height_mm);

		of_node_put(panel_np);
		dcp->connector_type = DRM_MODE_CONNECTOR_eDP;
		INIT_WORK(&dcp->bl_register_wq, dcp_work_register_backlight);
		mutex_init(&dcp->bl_register_mutex);
		INIT_WORK(&dcp->bl_update_wq, dcp_work_update_backlight);
	} else if (of_property_match_string(dev->of_node, "apple,connector-type", "HDMI-A") >= 0)
		dcp->connector_type = DRM_MODE_CONNECTOR_HDMIA;
	else if (of_property_match_string(dev->of_node, "apple,connector-type", "DP") >= 0)
		dcp->connector_type = DRM_MODE_CONNECTOR_DisplayPort;
	else if (of_property_match_string(dev->of_node, "apple,connector-type", "USB-C") >= 0)
		dcp->connector_type = DRM_MODE_CONNECTOR_USB;
	else
		dcp->connector_type = DRM_MODE_CONNECTOR_Unknown;

	ret = dcp_create_piodma_iommu_dev(dcp);
	if (ret || !dcp->iommu_dom)
		return dev_err_probe(dev, ret,
				"Failed to created PIODMA iommu child device");

	ret = dcp_get_disp_regs(dcp);
	if (ret) {
		dev_err(dev, "failed to find display registers\n");
		return ret;
	}

	dcp->clk = devm_clk_get(dev, NULL);
	if (IS_ERR(dcp->clk))
		return dev_err_probe(dev, PTR_ERR(dcp->clk),
				     "Unable to find clock\n");

	bitmap_zero(dcp->memdesc_map, DCP_MAX_MAPPINGS);
	// TDOD: mem_desc IDs start at 1, for simplicity just skip '0' entry
	set_bit(0, dcp->memdesc_map);

	dcp->swapped_out_fbs =
		(struct list_head)LIST_HEAD_INIT(dcp->swapped_out_fbs);

	cpu_ctrl =
		readl_relaxed(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
	writel_relaxed(cpu_ctrl | APPLE_DCP_COPROC_CPU_CONTROL_RUN,
		       dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
	readl_relaxed(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);

	dcp->rtk = devm_apple_rtkit_init(
		dev, dcp, "mbox", 0,
		dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140 ? &neo_rtkit_ops :
							      &rtkit_ops);
	if (IS_ERR(dcp->rtk))
		return dev_err_probe(dev, PTR_ERR(dcp->rtk),
				     "Failed to initialize RTKit\n");
	/* The crash callback can run before dcp_start() initializes IOMFB. */
	init_completion(&dcp->start_done);
	init_waitqueue_head(&dcp->swap_ack_wait);
	ret = dcp_retirement_init(dcp);
	if (ret)
		return ret;
	if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140 && !dcp->retirement) {
		if (!pm_runtime_enabled(dev)) {
			pm_suspend_ignore_children(dev, true);
			pm_runtime_get_noresume(dev);
			ret = pm_runtime_set_active(dev);
			if (ret) {
				pm_runtime_put_noidle(dev);
				return ret;
			}
			ret = devm_pm_runtime_enable(dev);
			if (ret) {
				pm_runtime_put_noidle(dev);
				return ret;
			}
		}
		if (dcp_has_panel(dcp)) {
			ret = neo_diag_pmgr_order_init(dcp);
			if (ret)
				return ret;
		}
	}

	return 0;
}

int dcp_prepare_unbind(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	int ret;

	if (!dcp)
		return 0;

	ret = neo_diag_resume_one(dcp);
	if (ret)
		return ret;

	ret = dcp_retirement_prepare_unbind(dcp);
	if (ret)
		return ret;

	/* Final blanking must leave the transport available for shutdown. */
	dcp->unbinding = true;
	return 0;
}

/*
 * We need to shutdown DCP before tearing down the display subsystem. Otherwise
 * the DCP will crash and briefly flash a green screen of death.
 */
static void dcp_comp_unbind(struct device *dev, struct device *main, void *data)
{
	struct apple_dcp *dcp = dev_get_drvdata(dev);

	if (!dcp)
		return;

	dcp_retirement_stop(dcp);
	dcp_typec_set_ready(dcp, false);
	if (dcp->typec_hpd_mux) {
		spin_lock_irq(&dcp->typec_hpd_lock);
		dcp->typec_hpd_ready = false;
		spin_unlock_irq(&dcp->typec_hpd_lock);
		cancel_work_sync(&dcp->typec_hpd_work);
	}
	if (dcp->hdmi_hpd_irq)
		disable_irq(dcp->hdmi_hpd_irq);

	if (dcp->dpdevep)
		afk_cancel_commands(dcp->dpdevep);

	typec_mux_put(dcp->typec_mux);

	if (dcp->avep) {
		av_service_disconnect(dcp);
		afk_shutdown(dcp->avep);
		dcp->avep = NULL;
	}

	if (dcp->avauxep) {
		afk_shutdown(dcp->avauxep);
		dcp->avauxep = NULL;
	}

	for (unsigned int i = 0; i < ARRAY_SIZE(dcp->diag_aux_eps); i++) {
		if (dcp->diag_aux_eps[i]) {
			afk_shutdown(dcp->diag_aux_eps[i]);
			dcp->diag_aux_eps[i] = NULL;
		}
	}
	if (dcp->dpavctrlep) {
		afk_shutdown(dcp->dpavctrlep);
		dcp->dpavctrlep = NULL;
	}

	if (dcp->dpdevep) {
		afk_shutdown(dcp->dpdevep);
		dcp->dpdevep = NULL;
		dcp->dpdev_service = NULL;
	}

	if (dcp->dpsacep) {
		afk_shutdown(dcp->dpsacep);
		dcp->dpsacep = NULL;
	}

	if (dcp->remoteallocep) {
		afk_shutdown(dcp->remoteallocep);
		dcp->remoteallocep = NULL;
	}

	if (dcp->epicep2c) {
		afk_shutdown(dcp->epicep2c);
		dcp->epicep2c = NULL;
	}

	if (dcp->expertep) {
		afk_shutdown(dcp->expertep);
		dcp->expertep = NULL;
	}

	if (dcp->epicep25) {
		afk_shutdown(dcp->epicep25);
		dcp->epicep25 = NULL;
	}

	if (dcp->hdcpep) {
		afk_shutdown(dcp->hdcpep);
		dcp->hdcpep = NULL;
	}

	if (dcp->dptxep) {
		afk_shutdown(dcp->dptxep);
		dcp->dptxep = NULL;
	}

	if (dcp->ibootep) {
		afk_shutdown(dcp->ibootep);
		dcp->ibootep = NULL;
	}

	if (dcp->systemep) {
		afk_shutdown(dcp->systemep);
		dcp->systemep = NULL;
	}

	if (dcp->dcpavservep) {
		afk_shutdown(dcp->dcpavservep);
		dcp->dcpavservep = NULL;
	}

	if (dcp->shmem && !dcp_retirement_is_retired(dcp))
		iomfb_shutdown(dcp);

	if (dcp->piodma) {
		dcp->iommu_dom = NULL;
		of_platform_device_destroy(&dcp->piodma->dev, NULL);
		dcp->piodma = NULL;
	}

	if (dcp->connector_type == DRM_MODE_CONNECTOR_eDP) {
		cancel_work_sync(&dcp->bl_register_wq);
		cancel_work_sync(&dcp->bl_update_wq);
	}

	devm_clk_put(dev, dcp->clk);
	dcp->clk = NULL;
	dcp_retirement_fini(dcp);
	iomfb_destroy(dcp);
}

static const struct component_ops dcp_comp_ops = {
	.bind	= dcp_comp_bind,
	.unbind	= dcp_comp_unbind,
};

static void dcp_phy_power_off(void *data)
{
	struct phy *phy = data;

	phy_power_off(phy);
	phy_exit(phy);
}

static void dcp_detach_power_domains(void *data)
{
	struct apple_dcp *dcp = data;

	if (dcp->cpu_pm_link)
		device_link_del(dcp->cpu_pm_link);
	if (dcp->fe_pm_link)
		device_link_del(dcp->fe_pm_link);
	if (dcp->cpu_pm_dev) {
		if (dcp->cpu_pm_held)
			pm_runtime_put_noidle(dcp->cpu_pm_dev);
		dev_pm_domain_detach(dcp->cpu_pm_dev, false);
	}
	if (dcp->fe_pm_dev) {
		if (dcp->fe_pm_held)
			pm_runtime_put_noidle(dcp->fe_pm_dev);
		dev_pm_domain_detach(dcp->fe_pm_dev, false);
	}
}

static int dcp_attach_power_domains(struct apple_dcp *dcp)
{
	int ret;

	if (of_property_match_string(dcp->dev->of_node, "power-domain-names", "cpu") < 0)
		return 0;
	dcp->fe_pm_dev = dev_pm_domain_attach_by_name(dcp->dev, "fe");
	if (IS_ERR_OR_NULL(dcp->fe_pm_dev)) {
		ret = dcp->fe_pm_dev ? PTR_ERR(dcp->fe_pm_dev) : -ENODEV;
		dcp->fe_pm_dev = NULL;
		return ret;
	}
	ret = pm_runtime_resume_and_get(dcp->fe_pm_dev);
	if (ret < 0)
		goto err;
	dcp->fe_pm_held = true;
	dcp->cpu_pm_dev = dev_pm_domain_attach_by_name(dcp->dev, "cpu");
	if (IS_ERR_OR_NULL(dcp->cpu_pm_dev)) {
		ret = dcp->cpu_pm_dev ? PTR_ERR(dcp->cpu_pm_dev) : -ENODEV;
		dcp->cpu_pm_dev = NULL;
		goto err;
	}
	ret = pm_runtime_resume_and_get(dcp->cpu_pm_dev);
	if (ret < 0)
		goto err;
	dcp->cpu_pm_held = true;
	/*
	 * System-PM ordering only: lifecycle controls the runtime votes
	 * explicitly. The virtual domain devices never bind a driver, so a
	 * managed link would stay dormant through probe; keep the links
	 * stateless and drop them before the domains are detached.
	 */
	dcp->fe_pm_link = device_link_add(dcp->dev, dcp->fe_pm_dev, DL_FLAG_STATELESS);
	dcp->cpu_pm_link = device_link_add(dcp->dev, dcp->cpu_pm_dev, DL_FLAG_STATELESS);
	if (!dcp->fe_pm_link || !dcp->cpu_pm_link) {
		ret = -ENOMEM;
		goto err;
	}
	return devm_add_action_or_reset(dcp->dev, dcp_detach_power_domains, dcp);
err:
	dcp_detach_power_domains(dcp);
	dcp->cpu_pm_link = dcp->fe_pm_link = NULL;
	dcp->cpu_pm_dev = dcp->fe_pm_dev = NULL;
	return ret;
}

static int dcp_platform_probe(struct platform_device *pdev)
{
	enum dcp_firmware_version fw_compat;
	struct device *dev = &pdev->dev;
	struct apple_dcp *dcp;
	int surf, num_surfs;
	u32 surf_en;
	u32 mux_index;
	u32 chip_profile = DCP_RS_CHIP_UNKNOWN;

	fw_compat = dcp_check_firmware_version(dev, &chip_profile);
	if (fw_compat == DCP_FIRMWARE_UNKNOWN)
		return -ENODEV;

	/* Check for "apple,bw-scratch" to avoid probing appledrm with outdated
	 * device trees. This prevents replacing simpledrm and ending up without
	 * display.
	 */
	if (!of_property_present(dev->of_node, "apple,bw-scratch"))
		return dev_err_probe(dev, -ENODEV, "Incompatible devicetree! "
			"Use devicetree matching this kernel.\n");

	dcp = devm_kzalloc(dev, sizeof(*dcp), GFP_KERNEL);
	if (!dcp)
		return -ENOMEM;

	dcp->fw_compat = fw_compat;
	dcp->chip_profile = chip_profile;
	dcp->dev = dev;
	dcp->hw = *(struct apple_dcp_hw_data *)of_device_get_match_data(dev);

	platform_set_drvdata(pdev, dcp);
	{
		int ret = dcp_attach_power_domains(dcp);

		if (ret)
			return dev_err_probe(dev, ret, "Failed to attach display power domains\n");
	}


	dcp->phy = devm_phy_optional_get(dev, "dp-phy");
	if (IS_ERR(dcp->phy)) {
		dev_err(dev, "Failed to get dp-phy: %ld\n", PTR_ERR(dcp->phy));
		return PTR_ERR(dcp->phy);
	}
	if (dcp->phy) {
		int ret;

		ret = phy_init(dcp->phy);
		if (ret)
			return dev_err_probe(dev, ret, "Failed to initialize dp-phy\n");

		ret = phy_power_on(dcp->phy);
		if (ret) {
			phy_exit(dcp->phy);
			return dev_err_probe(dev, ret, "Failed to power on dp-phy\n");
		}

		ret = devm_add_action_or_reset(dev, dcp_phy_power_off, dcp->phy);
		if (ret)
			return ret;

		/* Match the settling time used by the working cold-boot sequence. */
		msleep(25);
	}

	bitmap_zero(dcp->iomfb_surfaces, DCP_MAX_PLANES);
	if (!of_property_present(dev->of_node, "apple,iomfb-surfaces"))
		num_surfs = 0;
	else
		num_surfs = of_property_count_elems_of_size(dev->of_node,
						    "apple,iomfb-surfaces",
						    sizeof(u32));

	if (num_surfs == 0 || num_surfs == -ENODATA) {
		set_bit(0, dcp->iomfb_surfaces);
		set_bit(1, dcp->iomfb_surfaces);
	} else if (num_surfs < 0) {
		return num_surfs;
	} else if (num_surfs > DCP_MAX_PLANES) {
		dev_err(dev, "Number of iomfb-surfaces (%d) exceeds DCP_MAX_PLANES\n",
			num_surfs);
		return -EINVAL;
	}

	surf = 0;
	of_property_for_each_u32(dev->of_node, "apple,iomfb-surfaces", surf_en) {
		if (surf_en)
			set_bit(surf, dcp->iomfb_surfaces);
		surf++;
	}

	if (dcp->phy) {
		int ret;
		/*
		 * Request DP2HDMI related GPIOs as optional for DP-altmode
		 * compatibility. J180D misses a dp2hdmi-pwren GPIO in the
		 * template ADT. TODO: check device ADT
		 */
		dcp->hdmi_hpd = devm_gpiod_get_optional(dev, "hdmi-hpd", GPIOD_IN);
		if (IS_ERR(dcp->hdmi_hpd))
			return PTR_ERR(dcp->hdmi_hpd);
		if (dcp->hdmi_hpd) {
			int irq = gpiod_to_irq(dcp->hdmi_hpd);
			if (irq < 0) {
				dev_err(dev, "failed to translate HDMI hpd GPIO to IRQ\n");
				return irq;
			}
			dcp->hdmi_hpd_irq = irq;

			ret = devm_request_threaded_irq(dev, dcp->hdmi_hpd_irq,
						NULL, dcp_dp2hdmi_hpd,
						IRQF_ONESHOT | IRQF_NO_AUTOEN |
						IRQF_TRIGGER_RISING | IRQF_TRIGGER_FALLING,
						"dp2hdmi-hpd-irq", dcp);
			if (ret < 0) {
				dev_err(dev, "failed to request HDMI hpd irq %d: %d\n",
					irq, ret);
				return ret;
			}
		}

		/*
		 * Power DP2HDMI on as it is required for the HPD irq.
		 * TODO: check if one is sufficient for the hpd to save power
		 *       on battery powered Macbooks.
		 */
		dcp->hdmi_pwren = devm_gpiod_get_optional(dev, "hdmi-pwren", GPIOD_OUT_HIGH);
		if (IS_ERR(dcp->hdmi_pwren))
			return PTR_ERR(dcp->hdmi_pwren);

		dcp->dp2hdmi_pwren = devm_gpiod_get_optional(dev, "dp2hdmi-pwren", GPIOD_OUT_HIGH);
		if (IS_ERR(dcp->dp2hdmi_pwren))
			return PTR_ERR(dcp->dp2hdmi_pwren);

		/* The converter rails must be stable before DCP requests the link. */
		if (dcp->hdmi_pwren || dcp->dp2hdmi_pwren)
			msleep(100);

		ret = of_property_read_u32(dev->of_node, "mux-index", &mux_index);
		if (!ret) {
			dcp->xbar_mux_index = mux_index;
			dcp->xbar = devm_mux_control_get(dev, "dp-xbar");
			if (IS_ERR(dcp->xbar)) {
				dev_err(dev, "Failed to get dp-xbar: %ld\n", PTR_ERR(dcp->xbar));
				return PTR_ERR(dcp->xbar);
			}

			/*
			 * Switch atcphy to DP-only. should move to a Macbook Pro
			 * 14-/16-inch specific DP-to-HDMI drm_bridge.
			 */
			if (of_property_present(dev->of_node, "apple,typec-connector")) {
				ret = dcp_typec_hpd_register(dcp);
				if (ret)
					return ret;
				return component_add(&pdev->dev, &dcp_comp_ops);
			}

			dcp->typec_mux = fwnode_typec_mux_get(dev_fwnode(dcp->dev));
			if (IS_ERR_OR_NULL(dcp->typec_mux)) {
				dev_info(dev, "fwnode_typec_mux_get() returned: %ld\n",
						IS_ERR(dcp->typec_mux) ? PTR_ERR(dcp->typec_mux) : 0);
				dcp->typec_mux = NULL;
			}

			if (dcp->hdmi_hpd && dcp->typec_mux) {
				if (gpiod_get_value_cansleep(dcp->hdmi_hpd))
					dcp_hdmi_phy_set(dcp, true);
			} else {
				ret = mux_control_select(dcp->xbar, mux_index);
				if (ret)
					dev_warn(dev, "mux_control_select failed: %d\n", ret);
				else
					dcp->xbar_selected = true;
				if (dcp->typec_mux) {
					struct typec_altmode alt = {
						.svid = USB_TYPEC_DP_SID,
					};
					struct typec_mux_state state = {
						.alt = &alt,
						.mode = TYPEC_DP_STATE_C,
					};
					int ret = typec_mux_set(dcp->typec_mux, &state);
					dev_info(dev, "typec_mux_set() returned: %d\n", ret);
				}
			}
		}
	}

	if (of_device_is_compatible(dev->of_node, "apple,t8140-dcp") &&
	    !pm_runtime_enabled(dev)) {
		int ret;

		pm_suspend_ignore_children(dev, true);
		pm_runtime_get_noresume(dev);
		ret = pm_runtime_set_active(dev);
		if (ret) {
			pm_runtime_put_noidle(dev);
			return ret;
		}
		ret = devm_pm_runtime_enable(dev);
		if (ret) {
			pm_runtime_put_noidle(dev);
			return ret;
		}
	}

	return component_add(&pdev->dev, &dcp_comp_ops);
}

static void dcp_platform_remove(struct platform_device *pdev)
{
	component_del(&pdev->dev, &dcp_comp_ops);
}

static void dcp_platform_shutdown(struct platform_device *pdev)
{
	component_del(&pdev->dev, &dcp_comp_ops);
}

static int dcp_platform_suspend(struct device *dev)
{
	struct apple_dcp *dcp = dev_get_drvdata(dev);
	int ret = dcp_retirement_suspend(dcp);

	if (ret)
		return ret < 0 ? ret : 0;

	if (dcp->diag_idle_done)
		return 0;

	if (pm_suspend_target_state == PM_SUSPEND_MEM &&
	    dcp->rtk && !dcp->crashed) {
		u32 status, control;

		if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140 &&
		    dcp_has_panel(dcp)) {
			ret = neo_diag_idle_one(dcp);
			if (ret) {
				dev_err(dev, "s2r: T8140 primary DCP idle failed: %d\n",
					ret);
				return ret;
			}
			dcp->s2r_diag_idled = true;
			return 0;
		}

		if (dcp->hdmi_hpd_irq) {
			disable_irq(dcp->hdmi_hpd_irq);
			if (dcp->avep)
				av_service_unplug(dcp);
			disconnected_hpd_event(dcp->connector);
			dcp_dptx_disconnect(dcp, 0);
			dcp->s2r_hdmi_disabled = true;
		} else if (dcp_typec_managed(dcp) && dcp->dptxport[0].connected) {
			/*
			 * Release active Type-C DisplayPort links before ATC
			 * PHY power is lost in deep sleep. PM_POST_SUSPEND
			 * re-runs fixed_dp_work()/floating_dp_work() to train
			 * a clean link once the PHY and DCP have resumed.
			 */
			dcp_dptx_disconnect_oob(to_platform_device(dev), 0);
		}

		if (dcp_fw_is_26_6(dcp)) {
			ret = iomfb_panel_prepare_idle(dcp);
			if (ret)
				dev_warn(dev, "s2r: panel_prepare_idle=%d\n", ret);
		}
		for (int ep = IOMFB_ENDPOINT - 1; ep >= SYSTEM_ENDPOINT; ep--) {
			struct apple_dcp_afkep *afk = neo_existing_afk(dcp, ep);

			if (!afk)
				afk = dcp->diag_aux_eps[ep - SYSTEM_ENDPOINT];
			if (!afk)
				continue;
			ret = afk_set_idle(afk, true);
			if (ret)
				dev_warn(dev, "s2r: afk ep %#x idle=%d\n", ep, ret);
			flush_workqueue(afk->wq);
		}
		ret = apple_rtkit_idle_ap(dcp->rtk);
		if (ret) {
			dev_err(dev, "s2r: DCP RTKit idle_ap failed: %d\n", ret);
			return ret;
		}
		ret = apple_rtkit_idle_iop(dcp->rtk);
		if (ret) {
			dev_err(dev, "s2r: DCP RTKit idle_iop failed: %d\n", ret);
			apple_rtkit_wake_ap(dcp->rtk);
			return ret;
		}
		ret = apple_rtkit_park(dcp->rtk);
		if (ret) {
			dev_err(dev, "s2r: DCP RTKit park failed: %d\n", ret);
			return ret;
		}
		readl_poll_timeout(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_STATUS,
				   status,
				   status & APPLE_DCP_COPROC_CPU_STATUS_STOPPED,
				   10, APPLE_DCP_RETAINED_STOP_TIMEOUT_US);
		control = readl(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		writel(control & ~APPLE_DCP_COPROC_CPU_CONTROL_RUN,
		       dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		readl(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		dcp->s2r_suspended = true;
		dev_info(dev, "s2r: DCP cleanly idled (status=%#x)\n", status);
		return 0;
	}

	if (dcp->avep) {
		if (dcp->hdmi_hpd_irq)
			av_service_unplug(dcp);
		else
			av_service_disconnect(dcp);
	}

	if (dcp->hdmi_hpd_irq) {
		disable_irq(dcp->hdmi_hpd_irq);
		disconnected_hpd_event(dcp->connector);
		dcp_dptx_disconnect(dcp, 0);
	}
	/*
	 * Set the device as a wakeup device, which forces its power
	 * domains to stay on. We need this as we do not support full
	 * shutdown properly yet.
	 */
	device_set_wakeup_path(dev);
	/* Multi-domain devices have separate virtual consumers with no parent. */
	if (dcp->fe_pm_dev)
		device_set_wakeup_path(dcp->fe_pm_dev);
	if (dcp->cpu_pm_dev)
		device_set_wakeup_path(dcp->cpu_pm_dev);

	return 0;
}

static int dcp_platform_resume(struct device *dev)
{
	struct apple_dcp *dcp = dev_get_drvdata(dev);
	int ret = dcp_retirement_resume(dcp);

	if (ret)
		return ret < 0 ? ret : 0;

	if (dcp->s2r_diag_idled) {
		dcp->s2r_diag_idled = false;
		ret = neo_diag_resume_one(dcp);
		if (ret) {
			dev_err(dev, "s2r: T8140 primary DCP resume failed: %d\n",
				ret);
			return ret;
		}
		return 0;
	}

	if (dcp->diag_idle_done)
		return 0;

	if (dcp->s2r_suspended) {
		u32 control;

		dcp->s2r_suspended = false;
		ret = apple_rtkit_rearm_retained(dcp->rtk);
		if (ret) {
			dev_err(dev, "s2r: DCP rearm_retained=%d\n", ret);
			return ret;
		}
		control = readl(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		writel(control | APPLE_DCP_COPROC_CPU_CONTROL_RUN,
		       dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		readl(dcp->coproc_reg + APPLE_DCP_COPROC_CPU_CONTROL);
		ret = apple_rtkit_boot_retained(dcp->rtk);
		if (ret) {
			dev_err(dev, "s2r: DCP retained boot failed: %d\n", ret);
			return ret;
		}
		for (int ep = SYSTEM_ENDPOINT; ep < IOMFB_ENDPOINT; ep++) {
			struct apple_dcp_afkep *afk = neo_existing_afk(dcp, ep);

			if (!afk)
				afk = dcp->diag_aux_eps[ep - SYSTEM_ENDPOINT];
			if (!afk)
				continue;
			ret = afk_set_idle(afk, false);
			if (ret)
				dev_warn(dev, "s2r: afk ep %#x wake=%d\n", ep, ret);
			flush_workqueue(afk->wq);
		}
		dev_info(dev, "s2r: DCP resumed cleanly\n");
		if (dcp->s2r_hdmi_disabled) {
			dcp->s2r_hdmi_disabled = false;
			enable_irq(dcp->hdmi_hpd_irq);
			if (dcp->avep)
				av_service_connect(dcp);
			if (dcp->hdmi_hpd) {
				bool connected = gpiod_get_value_cansleep(dcp->hdmi_hpd);

				dcp_lifecycle_lock();
				if (connected) {
					dcp_dptx_connect(dcp, 0);
				} else {
					dcp_retirement_unplug_locked(dcp);
					dcp_typec_kick_waiters_locked();
				}
				dcp_lifecycle_unlock();
			}
		}
		return 0;
	}

	if (dcp->hdmi_hpd_irq)
		enable_irq(dcp->hdmi_hpd_irq);

	if (dcp->avep)
		av_service_connect(dcp);

	/*
	 * dcp_platform_suspend() disconnects fixed HDMI ports and powers down
	 * their PHY. Because hdmi_hpd_irq is edge-triggered, a display that
	 * stayed plugged in across sleep will not raise a new edge on wake:
	 * re-check the HPD GPIO and reconnect (or retire if unplugged).
	 */
	if (dcp->hdmi_hpd_irq && dcp->hdmi_hpd) {
		bool connected = gpiod_get_value_cansleep(dcp->hdmi_hpd);

		dcp_lifecycle_lock();
		if (connected) {
			dcp_dptx_connect(dcp, 0);
		} else {
			dcp_retirement_unplug_locked(dcp);
			dcp_typec_kick_waiters_locked();
		}
		dcp_lifecycle_unlock();
	}

	return 0;
}

static const struct dev_pm_ops dcp_platform_pm_ops = {
	SYSTEM_SLEEP_PM_OPS(dcp_platform_suspend, dcp_platform_resume)
	RUNTIME_PM_OPS(dcp_retirement_runtime_suspend, dcp_retirement_runtime_resume, NULL)
};


static const struct apple_dcp_hw_data apple_dcp_hw_t6020 = {
	.num_dptx_ports = 1,
};

static const struct apple_dcp_hw_data apple_dcp_hw_t8112 = {
	.num_dptx_ports = 2,
};

static const struct apple_dcp_hw_data apple_dcp_hw_t8132 = {
	.num_dptx_ports = 2,
};

static const struct apple_dcp_hw_data apple_dcp_hw_dcp = {
	.num_dptx_ports = 0,
};

static const struct apple_dcp_hw_data apple_dcp_hw_t8140_dcpext = {
	.num_dptx_ports = 1,
	/* Native 26.6.2 announces dcpdptx-port-epic on 0x2c. */
	.dptx_endpoint = EPIC2C_ENDPOINT,
};

static const struct apple_dcp_hw_data apple_dcp_hw_dcpext = {
	.num_dptx_ports = 2,
};

static const struct apple_dcp_hw_data apple_dcp_hw_t6041_dcpext = {
	.num_dptx_ports = 2,
	/* Native 26.6.2 announces dcpdptx-port-epic on 0x2c. */
	.dptx_endpoint = EPIC2C_ENDPOINT,
};

static const struct of_device_id of_match[] = {
	{ .compatible = "apple,t6041-dcp", .data = &apple_dcp_hw_dcp,    },
	{ .compatible = "apple,t6041-dcpext", .data = &apple_dcp_hw_t6041_dcpext, },
	{ .compatible = "apple,t6020-dcp", .data = &apple_dcp_hw_t6020,  },
	{ .compatible = "apple,t8112-dcp", .data = &apple_dcp_hw_t8112,  },
	{ .compatible = "apple,t8132-dcp", .data = &apple_dcp_hw_t8132,  },
	{ .compatible = "apple,t8140-dcp", .data = &apple_dcp_hw_dcp, },
	{ .compatible = "apple,t6050-dcp", .data = &apple_dcp_hw_dcp, },
	{ .compatible = "apple,t6050-dcpext", .data = &apple_dcp_hw_t6041_dcpext, },
	{ .compatible = "apple,t8142-dcp", .data = &apple_dcp_hw_dcp, },
	{ .compatible = "apple,t8142-dcpext", .data = &apple_dcp_hw_dcpext, },
	{ .compatible = "apple,t8140-dcpext", .data = &apple_dcp_hw_t8140_dcpext, },
	{ .compatible = "apple,dcp",       .data = &apple_dcp_hw_dcp,    },
	{ .compatible = "apple,dcpext",    .data = &apple_dcp_hw_dcpext, },
	{}
};
MODULE_DEVICE_TABLE(of, of_match);

static struct platform_driver apple_platform_driver = {
	.probe		= dcp_platform_probe,
	.remove		= dcp_platform_remove,
	.shutdown	= dcp_platform_shutdown,
	.driver	= {
		.name = "apple-dcp",
		.of_match_table	= of_match,
		.pm = pm_ptr(&dcp_platform_pm_ops),
	},
};

void __init dcp_register(void)
{
	platform_driver_register(&apple_platform_driver);
}

void dcp_unregister(void)
{
	platform_driver_unregister(&apple_platform_driver);
}
