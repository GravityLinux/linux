/* SPDX-License-Identifier: GPL-2.0-only OR MIT */
#ifndef __APPLE_COLOR_H__
#define __APPLE_COLOR_H__

#include <linux/types.h>

struct apple_dcp;
struct drm_edid;
struct drm_atomic_commit;
struct drm_connector;
struct drm_crtc;
struct drm_plane_state;
struct platform_device;

const struct drm_edid *apple_color_panel_edid(struct apple_dcp *dcp);
u64 apple_color_fixed_to_binary64(u64 value, unsigned int fraction_bits);
bool apple_color_panel_hdr_supported(struct platform_device *pdev);
bool apple_color_ext_hdr_supported(struct platform_device *pdev);
bool apple_color_hdr_supported(struct platform_device *pdev);
bool apple_color_crtc_hdr_requested(struct drm_crtc *crtc,
				    struct drm_atomic_commit *commit);
int apple_color_connector_init(struct drm_connector *connector);
int apple_color_connector_check(struct drm_connector *connector,
				struct drm_atomic_commit *commit);
int apple_color_plane_check(struct drm_plane_state *state,
			    struct drm_atomic_commit *commit);
#endif
