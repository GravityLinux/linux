// SPDX-License-Identifier: GPL-2.0-only OR MIT
/* DRM color state is validated before any DCP RPC or scanout state changes. */
#include <linux/hdmi.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/unaligned.h>
#include <drm/drm_edid.h>
#include <drm/drm_atomic.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_connector.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_plane.h>
#include <drm/drm_print.h>

#include "color.h"
#include "dcp.h"
#include "dcp-internal.h"
#include "iomfb_internal.h"
#include "plane.h"

/* Experimental HDR10 scanout (mini-LED panels + external links); opt-out via appledrm.hdr=0. */
static bool hdr = true;
module_param(hdr, bool, 0444);
MODULE_PARM_DESC(hdr, "Experimental M4-family internal mini-LED and external HDR10 scanout");

static bool apple_color_is_m4_dcp(struct device_node *np)
{
	return of_device_is_compatible(np, "apple,t6041-dcp") ||
	       of_device_is_compatible(np, "apple,t6040-dcp") ||
	       of_device_is_compatible(np, "apple,t8132-dcp");
}

static bool apple_color_is_m4_dcpext(struct device_node *np)
{
	return of_device_is_compatible(np, "apple,t6041-dcpext") ||
	       of_device_is_compatible(np, "apple,t6040-dcpext") ||
	       of_device_is_compatible(np, "apple,t8132-dcpext");
}

bool apple_color_panel_hdr_supported(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	return hdr && dcp_has_panel(dcp) && dcp->panel.has_mini_led &&
	       dcp->fw_compat == DCP_FIRMWARE_V_26_6 &&
	       apple_color_is_m4_dcp(pdev->dev.of_node);
}

bool apple_color_ext_hdr_supported(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	struct device_node *np = pdev->dev.of_node;

	if (!hdr || dcp_has_panel(dcp))
		return false;

	if (dcp->fw_compat == DCP_FIRMWARE_V_26_6)
		return apple_color_is_m4_dcp(np) ||
		       apple_color_is_m4_dcpext(np);

	if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140)
		return of_device_is_compatible(np, "apple,t8140-dcpext");

	return false;
}

bool apple_color_hdr_supported(struct platform_device *pdev)
{
	return apple_color_panel_hdr_supported(pdev) ||
	       apple_color_ext_hdr_supported(pdev);
}

int apple_color_connector_init(struct drm_connector *connector)
{
	int ret;

	if (!apple_color_hdr_supported(to_apple_connector(connector)->dcp))
		return 0;

	if (connector->connector_type == DRM_MODE_CONNECTOR_HDMIA)
		ret = drm_mode_create_hdmi_colorspace_property(connector,
				BIT(DRM_MODE_COLORIMETRY_BT2020_RGB));
	else
		ret = drm_mode_create_dp_colorspace_property(connector,
				BIT(DRM_MODE_COLORIMETRY_BT2020_RGB));
	if (ret)
		return ret;
	ret = drm_connector_attach_colorspace_property(connector);
	if (ret)
		return ret;
	drm_connector_attach_hdr_output_metadata_property(connector);
	return 0;
}

static bool apple_color_state_is_hdr(const struct drm_connector_state *state)
{
	const struct hdr_output_metadata *metadata;

	if (!state || !state->hdr_output_metadata ||
	    state->hdr_output_metadata->length != sizeof(*metadata))
		return false;
	metadata = state->hdr_output_metadata->data;
	return metadata->metadata_type == HDMI_STATIC_METADATA_TYPE1 &&
	       metadata->hdmi_metadata_type1.metadata_type == HDMI_STATIC_METADATA_TYPE1 &&
	       metadata->hdmi_metadata_type1.eotf == HDMI_EOTF_SMPTE_ST2084 &&
	       state->colorspace == DRM_MODE_COLORIMETRY_BT2020_RGB;
}

bool apple_color_crtc_hdr_requested(struct drm_crtc *crtc,
				    struct drm_atomic_commit *commit)
{
	struct drm_connector *connector;
	struct drm_connector_state *conn_state;
	int i;

	for_each_new_connector_in_state(commit, connector, conn_state, i) {
		if (conn_state->crtc != crtc)
			continue;
		if (apple_color_state_is_hdr(conn_state))
			return true;
	}
	return false;
}

static int apple_color_validate(const struct drm_connector_state *state)
{
	const struct hdr_output_metadata *metadata;

	if (!state->hdr_output_metadata)
		return 0;
	if (state->hdr_output_metadata->length != sizeof(*metadata))
		return -EINVAL;
	metadata = state->hdr_output_metadata->data;
	if (metadata->metadata_type != HDMI_STATIC_METADATA_TYPE1 ||
	    metadata->hdmi_metadata_type1.metadata_type != HDMI_STATIC_METADATA_TYPE1)
		return -EINVAL;

	/* A type-1 SDR blob is legal and must restore ordinary SDR scanout. */
	if (metadata->hdmi_metadata_type1.eotf == HDMI_EOTF_TRADITIONAL_GAMMA_SDR)
		return 0;
	if (metadata->hdmi_metadata_type1.eotf != HDMI_EOTF_SMPTE_ST2084 ||
	    state->colorspace != DRM_MODE_COLORIMETRY_BT2020_RGB)
		return -EINVAL;
	return 0;
}

int apple_color_connector_check(struct drm_connector *connector,
				struct drm_atomic_commit *commit)
{
	struct platform_device *pdev = to_apple_connector(connector)->dcp;
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	struct drm_connector_state *old_state, *new_state;
	struct drm_crtc_state *crtc_state;
	bool old_hdr, new_hdr, ext_hdr;
	int ret;

	old_state = drm_atomic_get_old_connector_state(commit, connector);
	new_state = drm_atomic_get_new_connector_state(commit, connector);
	ret = apple_color_validate(new_state);
	if (ret) {
		drm_dbg_atomic(connector->dev,
			       "Reject HDR metadata: colorspace=%u size=%zu\n",
			       new_state->colorspace, new_state->hdr_output_metadata ?
			       new_state->hdr_output_metadata->length : 0);
		return ret;
	}

	if (!new_state->crtc)
		return 0;

	old_hdr = apple_color_state_is_hdr(old_state);
	new_hdr = apple_color_state_is_hdr(new_state);
	ext_hdr = apple_color_ext_hdr_supported(pdev);

	if (ext_hdr && new_hdr) {
		const struct drm_crtc_state *check_crtc;
		struct dcp_display_mode *mode;

		check_crtc = drm_atomic_get_new_crtc_state(commit, new_state->crtc);
		if (!check_crtc)
			check_crtc = new_state->crtc->state;
		if (check_crtc && check_crtc->active &&
		    check_crtc->mode.hdisplay > 0) {
			mode = lookup_mode(dcp, &check_crtc->mode);
			if (!mode || !dcp_mode_hdr_color_mode(mode)) {
				drm_dbg_atomic(connector->dev,
					       "Reject external HDR: no PQ color mode for " DRM_MODE_FMT "\n",
					       DRM_MODE_ARG(&check_crtc->mode));
				return -EINVAL;
			}
		}
	}

	if (old_state->colorspace == new_state->colorspace &&
	    drm_connector_atomic_hdr_metadata_equal(old_state, new_state))
		return 0;

	crtc_state = drm_atomic_get_crtc_state(commit, new_state->crtc);
	if (IS_ERR(crtc_state))
		return PTR_ERR(crtc_state);

	/*
	 * External links switch digital output color mode via iomfb_modeset
	 * when transitioning between SDR and ST.2084 PQ.
	 */
	if (ext_hdr && old_hdr != new_hdr)
		crtc_state->mode_changed = true;

	/*
	 * Metadata-only commits need the same surface rebuild as page flips.
	 * TEST_ONLY must never modify dcp->mode or send firmware messages.
	 */
	crtc_state->color_mgmt_changed = true;
	return drm_atomic_add_affected_planes(commit, new_state->crtc);
}

int apple_color_plane_check(struct drm_plane_state *state,
			    struct drm_atomic_commit *commit)
{
	struct apple_plane_state *apple_state = to_apple_plane_state(state);
	struct drm_connector *connector;
	struct drm_connector_state *conn_state;
	const struct hdr_output_metadata *metadata;
	int i, ret;

	apple_state->hdr = false;
	apple_state->bt2020 = false;
	if (!state->visible || !state->crtc ||
	    !apple_color_hdr_supported(to_apple_crtc(state->crtc)->dcp))
		return 0;

	ret = drm_atomic_add_affected_connectors(commit, state->crtc);
	if (ret)
		return ret;

	for_each_new_connector_in_state(commit, connector, conn_state, i) {
		if (conn_state->crtc != state->crtc)
			continue;
		apple_state->bt2020 = conn_state->colorspace ==
					DRM_MODE_COLORIMETRY_BT2020_RGB;
		if (!conn_state->hdr_output_metadata)
			continue;
		metadata = conn_state->hdr_output_metadata->data;
		apple_state->hdr = metadata->hdmi_metadata_type1.eotf ==
				  HDMI_EOTF_SMPTE_ST2084;
	}

	if (!apple_state->hdr)
		return 0;
	/*
	 * Connector color state describes the compositor's primary image.
	 * Until per-plane color management is available, let userspace
	 * composite overlays rather than misinterpret SDR overlays as PQ.
	 */
	/*
	 * PQ tagging is independent of storage precision. In particular,
	 * compositors test the HDR transition with the currently installed
	 * 8-bit image before allocating their 10-bit/FP16 composition image.
	 */
	if (state->plane->type != DRM_PLANE_TYPE_PRIMARY ||
	    state->fb->format->is_yuv) {
		drm_dbg_atomic(state->plane->dev,
			       "Reject HDR plane %u: type=%u format=%p4cc\n",
			       state->plane->base.id, state->plane->type,
			       &state->fb->format->format);
		return -EINVAL;
	}
	return 0;
}

/* Encode a bounded unsigned fixed-point value without using kernel FP.
 * Our nits / Q32 gains have at most 43 significant bits and are exact in
 * binary64. This helper is also used for fractional EDR gains.
 */
u64 apple_color_fixed_to_binary64(u64 value, unsigned int fraction_bits)
{
	unsigned int exponent;
	u64 significand;

	if (!value)
		return 0;
	exponent = fls64(value) - 1;
	if (WARN_ON_ONCE(exponent > 52 || fraction_bits > 52))
		return 0;
	significand = value << (52 - exponent);
	return ((u64)(exponent + 1023 - fraction_bits) << 52) |
	       (significand & GENMASK_ULL(51, 0));
}

/* The internal DCP link does not expose EDID. Supply a panel description,
 * rather than requiring a compositor-specific HDR override. Timings still
 * come exclusively from firmware; this EDID does not add scanout modes.
 *
 * This is a synthesized standard Display P3/D65 profile, not a factory ICC
 * calibration. Peak/headroom are independently present in the J616c ADT
 * (LmaxProduct / EDRPotentialHeadroom); the 1000-nit full-frame rating is
 * Apple's published 2024 XDR specification (support.apple.com/121554).
 */
const struct drm_edid *apple_color_panel_edid(struct apple_dcp *dcp)
{
	static const u16 chroma[] = {
		6800, 3200, 2650, 6900, 1500, 600, 3127, 3290,
	};
	const struct drm_display_mode *mode = NULL;
	static const u8 cta_data[] = {
		/* Selectable RGB quantization; timings are not CTA TV modes. */
		0xe2, 0x00, 0x4d,
		0xe3, 0x05, 0x80, 0x00, /* BT.2020 RGB */
		0xe6, 0x06, 0x05, 0x01, 160, 138, 0, /* SDR/PQ, type1 */
	};
	u8 edid[256] = { 0 };
	u8 *displayid = edid + 128;
	u8 *params = displayid + 5;
	u8 *timing = displayid + 40;
	u8 *cta = displayid + 60;
	u16 xy[8];
	unsigned int i, block;
	u32 clock;

	for (i = 0; i < dcp->nr_modes; i++) {
		const struct drm_display_mode *candidate = &dcp->modes[i].mode;

		if (candidate->clock > 0 &&
		    (!mode || candidate->clock > mode->clock))
			mode = candidate;
	}
	if (!mode)
		return ERR_PTR(-ENODATA);

	memcpy(edid, "\x00\xff\xff\xff\xff\xff\xff\x00", 8);
	edid[8] = 0x06; edid[9] = 0x10; /* APP */
	/* Product zero identifies this driver-generated description. */
	edid[16] = 0; edid[17] = 2024 - 1990;
	/* The legacy base is only a container. Using revision 1.2 avoids
	 * requiring a lossy preferred DTD: DisplayID carries the real timing.
	 */
	edid[18] = 1; edid[19] = 2;
	edid[20] = 0x80; /* Digital; depth is described by scanout formats. */
	edid[21] = DIV_ROUND_CLOSEST(dcp->panel.width_mm, 10);
	edid[22] = DIV_ROUND_CLOSEST(dcp->panel.height_mm, 10);
	edid[23] = 120; /* SDR gamma 2.2. */
	edid[24] = BIT(3); /* RGB display; preferred timing is in DisplayID. */
	for (i = 0; i < ARRAY_SIZE(chroma); i++)
		xy[i] = DIV_ROUND_CLOSEST(chroma[i] * 1024U, 10000);
	for (i = 0; i < 8; i++) {
		edid[25 + i / 4] |= (xy[i] & 3) << (6 - 2 * (i % 4));
		edid[27 + i] = xy[i] >> 2;
	}
	for (i = 38; i < 54; i += 2) {
		edid[i] = 1;
		edid[i + 1] = 1;
	}

	/* The notch-adjusted vertical sync width and porch exceed a base
	 * EDID DTD's six-bit fields. DisplayID VII preserves every firmware
	 * coordinate as well as the >655.35-MHz 120-Hz pixel clock.
	 */
	displayid[0] = 0x70;
	displayid[1] = 0x20;
	displayid[2] = 72;
	displayid[3] = 2; /* Generic primary use case. */
	params[0] = 0x21; params[2] = 29;
	put_unaligned_le16(dcp->panel.width_mm * 10, params + 3);
	put_unaligned_le16(dcp->panel.height_mm * 10, params + 5);
	put_unaligned_le16(mode->hdisplay, params + 7);
	put_unaligned_le16(mode->vdisplay, params + 9);
	params[11] = 0x88; /* Luminance guidance; no panel audio. */
	for (i = 0; i < 4; i++) {
		u16 x = DIV_ROUND_CLOSEST(chroma[2 * i] * 4096U, 10000);
		u16 y = DIV_ROUND_CLOSEST(chroma[2 * i + 1] * 4096U, 10000);

		params[12 + 3 * i] = x;
		params[13 + 3 * i] = (x >> 8) | ((y & 0xf) << 4);
		params[14 + 3 * i] = y >> 4;
	}
	put_unaligned_le16(0x63d0, params + 24); /* binary16: 1000 nits */
	put_unaligned_le16(0x6640, params + 26); /* binary16: 1600 nits */
	put_unaligned_le16(0x8000, params + 28); /* Unknown minimum (-0). */
	params[30] = 0x10; /* Active-matrix LCD, no link-depth claim. */
	params[31] = 0xff; /* No factory power-law gamma claim. */
	displayid[37] = 0x22; /* Type VII detailed timing. */
	displayid[39] = 20;
	clock = mode->clock - 1;
	timing[0] = clock; timing[1] = clock >> 8; timing[2] = clock >> 16;
	timing[3] = BIT(7) | /* Preferred; 16:10 viewport or undefined aspect. */
		(mode->hdisplay * 10 == mode->vdisplay * 16 ? 5 : 8);
	put_unaligned_le16(mode->hdisplay - 1, timing + 4);
	put_unaligned_le16(mode->htotal - mode->hdisplay - 1, timing + 6);
	put_unaligned_le16((mode->hsync_start - mode->hdisplay - 1) |
		((mode->flags & DRM_MODE_FLAG_PHSYNC) ? BIT(15) : 0), timing + 8);
	put_unaligned_le16(mode->hsync_end - mode->hsync_start - 1, timing + 10);
	put_unaligned_le16(mode->vdisplay - 1, timing + 12);
	put_unaligned_le16(mode->vtotal - mode->vdisplay - 1, timing + 14);
	put_unaligned_le16((mode->vsync_start - mode->vdisplay - 1) |
		((mode->flags & DRM_MODE_FLAG_PVSYNC) ? BIT(15) : 0), timing + 16);
	put_unaligned_le16(mode->vsync_end - mode->vsync_start - 1, timing + 18);
	/* Embed CTA data in DisplayID; a standalone TV CTA extension would
	 * require advertising VGA timings this fixed panel does not expose.
	 */
	cta[0] = 0x81; cta[2] = sizeof(cta_data);
	memcpy(cta + 3, cta_data, sizeof(cta_data));
	for (i = 1; i < 77; i++)
		displayid[77] -= displayid[i];
	edid[57] = 0x10; /* Unused descriptor. */

	edid[75] = 0xfc; /* Display name descriptor. */
	memcpy(edid + 77, "Apple XDR\n   ", 13);
	edid[93] = 0x10; /* Unused descriptor. */
	edid[111] = 0x10;
	edid[126] = 1;
	for (block = 0; block < 2; block++) {
		u8 sum = 0;

		for (i = 0; i < 127; i++)
			sum += edid[block * 128 + i];
		edid[block * 128 + 127] = -sum;
	}
	return drm_edid_alloc(edid, sizeof(edid));
}
