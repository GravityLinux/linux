// SPDX-License-Identifier: GPL-2.0-only OR MIT
/* Copyright (C) The Asahi Linux Contributors */

#include <drm/drm_atomic.h>
#include <drm/drm_crtc.h>
#include <drm/drm_drv.h>
#include <drm/drm_modeset_lock.h>

#include <linux/backlight.h>
#include <linux/completion.h>
#include <linux/delay.h>
#include "linux/jiffies.h"

#include "dcp.h"
#include "dcp-internal.h"

#define MAX_BRIGHTNESS_LEGACY_NITS 509U

static int dcp_get_brightness(struct backlight_device *bd)
{
	struct apple_dcp *dcp = bl_get_data(bd);

	if (dcp_rs_backlight_model(dcp->chip_profile) ==
	    DCP_RS_BL_LINEAR_NITS_WITH_PLANES &&
	    dcp->brightness.actual_nits >= 0)
		return min_t(int, dcp->brightness.actual_nits,
			     bd->props.max_brightness);
	return dcp->brightness.nits;
}

static int drm_crtc_set_brightness(struct apple_dcp *dcp)
{
	struct drm_atomic_commit *commit;
	struct drm_crtc_state *crtc_state;
	struct drm_modeset_acquire_ctx ctx;
	struct drm_crtc *crtc = &dcp->crtc->base;
	int ret;

	commit = drm_atomic_commit_alloc(crtc->dev);
	if (!commit)
		return -ENOMEM;

	drm_modeset_acquire_init(&ctx, DRM_MODESET_ACQUIRE_INTERRUPTIBLE);
	commit->acquire_ctx = &ctx;
retry:
	ret = drm_modeset_lock(&crtc->mutex, &ctx);
	if (ret)
		goto out;

	if (!dcp->brightness.update)
		goto out;

	crtc_state = drm_atomic_get_crtc_state(commit, crtc);
	if (IS_ERR(crtc_state)) {
		ret = PTR_ERR(crtc_state);
		goto out;
	}

	crtc_state->color_mgmt_changed |= true;
	if (dcp_rs_backlight_model(dcp->chip_profile) ==
	    DCP_RS_BL_LINEAR_NITS_WITH_PLANES) {
		/* These brightness swaps need the active surfaces even when
		 * their contents are unchanged. Reuse their existing buffers. */
		ret = drm_atomic_add_affected_planes(commit, crtc);
		if (ret)
			goto out;
	}

	ret = drm_atomic_commit(commit);
out:
	if (ret == -EDEADLK) {
		drm_atomic_commit_clear(commit);
		ret = drm_modeset_backoff(&ctx);
		if (!ret)
			goto retry;
	}

	drm_atomic_commit_put(commit);
	drm_modeset_drop_locks(&ctx);
	drm_modeset_acquire_fini(&ctx);

	return ret;
}

int dcp_backlight_update(struct apple_dcp *dcp)
{
	/*
	 * Do not actively try to change brightness if no mode is set.
	 * TODO: should this be reflected the in backlight's power property?
	 *       defer this hopefully until it becomes irrelevant due to proper
	 *       drm integrated backlight handling
	 */
	if (!dcp->valid_mode)
		return 0;

	/* Wait 1 vblank cycle in the hope an atomic swap has already updated
	 * the brightness */
	msleep((1001 + 23) / 24); // 42ms for 23.976 fps

	return drm_crtc_set_brightness(dcp);
}

static int dcp_set_brightness(struct backlight_device *bd)
{
	struct apple_dcp *dcp = bl_get_data(bd);
	int brightness = backlight_get_brightness(bd);
	int ret;

	ret = drm_modeset_lock_single_interruptible(&dcp->crtc->base.mutex);
	if (ret)
		return ret;

	if (dcp_rs_backlight_model(dcp->chip_profile) != DCP_RS_BL_LEGACY_DAC)
		dcp->brightness.nits = brightness;
	else
		dcp->brightness.dac = dcp_rs_backlight_calc_dac(brightness);
	dcp->brightness.update = true;

	drm_modeset_unlock(&dcp->crtc->base.mutex);

	return dcp_backlight_update(dcp);
}

static const struct backlight_ops dcp_backlight_ops = {
	.options = BL_CORE_SUSPENDRESUME,
	.get_brightness = dcp_get_brightness,
	.update_status = dcp_set_brightness,
};

int dcp_backlight_register(struct apple_dcp *dcp)
{
	struct device *dev = dcp->dev;
	struct backlight_device *bl_dev;
	struct backlight_properties props = {
		.type = BACKLIGHT_PLATFORM,
		.brightness = dcp->brightness.nits,
		.scale = BACKLIGHT_SCALE_LINEAR,
	};
	if (dcp_rs_backlight_model(dcp->chip_profile) != DCP_RS_BL_LEGACY_DAC)
		props.max_brightness = dcp->brightness.maximum;
	else
		props.max_brightness = min(dcp->brightness.maximum,
					  MAX_BRIGHTNESS_LEGACY_NITS);

	bl_dev = devm_backlight_device_register(dev, "apple-panel-bl", dev, dcp,
						&dcp_backlight_ops, &props);
	if (IS_ERR(bl_dev))
		return PTR_ERR(bl_dev);

	dcp->brightness.bl_dev = bl_dev;
	if (!dcp_fw_is_26_6(dcp))
		dcp->brightness.dac = dcp_rs_backlight_calc_dac(dcp->brightness.nits);

	return 0;
}
