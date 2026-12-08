// SPDX-License-Identifier: GPL-2.0-only OR MIT
/*
 * Copyright 2021 Alyssa Rosenzweig
 * Copyright The Asahi Linux Contributors
 */

#include <linux/align.h>
#include <linux/bitmap.h>
#include <linux/clk.h>
#include <linux/completion.h>
#include <linux/delay.h>
#include <linux/dma-mapping.h>
#include <linux/iommu.h>
#include <linux/kref.h>
#include <linux/module.h>
#include <linux/log2.h>
#include <linux/of_device.h>
#include <linux/of.h>
#include <linux/pm_runtime.h>
#include <linux/slab.h>
#include <linux/unaligned.h>

#include <drm/drm_fb_dma_helper.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_modes.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_vblank.h>

#include "dcp.h"
#include "retirement.h"
#include "dcp-internal.h"
#include "afk.h"
#include "iomfb.h"
#include "iomfb_internal.h"
#include "color.h"
#include "parser.h"
#include "trace.h"
#include "version_utils.h"

#ifdef DCP_FW_T8142
typedef struct dcp_allocate_buffer_resp_v27_2 dcp_allocate_buffer_resp_t;
#else
typedef struct dcp_allocate_buffer_resp dcp_allocate_buffer_resp_t;
#endif

enum dcp_power_transition {
	DCP_POWER_TRANSITION_NONE,
	DCP_POWER_TRANSITION_DISPLAY_OFF,
	DCP_POWER_TRANSITION_RESTARTABLE_SLEEP,
	DCP_POWER_TRANSITION_SHUTDOWN,
};

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
typedef struct dcp_set_power_state_req_v26_6 dcp_power_state_req_t;
typedef struct iomfb_abort_swaps_dcp_req_v26_6 dcp_abort_swaps_req_t;
typedef struct iomfb_abort_swaps_dcp_resp_v26_6 dcp_abort_swaps_resp_t;
typedef struct dcp_read_edt_data_resp_v26_6 dcp_read_edt_data_resp_t;
typedef struct dcp_swap_complete_intent_gated_v26_6 dcp_swap_intent_t;
typedef struct dcp_bool_arg dcp_bool_arg_t;

static dcp_power_state_req_t dcp_power_state_req(u64 state,
						 enum dcp_power_transition transition)
{
	dcp_power_state_req_t req = {
		.state = state,
#if DCP_FW_VER >= DCP_FW_VERSION(27, 2, 0)
		.padding = { },
#else
		.padding = { 0xaa, 0xaa, 0xaa },
#endif
	};

	switch (transition) {
	case DCP_POWER_TRANSITION_RESTARTABLE_SLEEP:
		req.flags[0] = 1;
		req.flags[3] = 1;
		req.result_is_null = 1;
		break;
	case DCP_POWER_TRANSITION_SHUTDOWN:
		req.flags[1] = 1;
		req.result_is_null = 1;
		break;
	case DCP_POWER_TRANSITION_NONE:
	case DCP_POWER_TRANSITION_DISPLAY_OFF:
		break;
	}

	return req;
}

static dcp_bool_arg_t dcp_bool_arg(bool value)
{
	return (dcp_bool_arg_t){
		.value = value,
#if DCP_FW_VER >= DCP_FW_VERSION(27, 2, 0)
		.padding = { },
#else
		.padding = { 0xaa, 0xaa, 0xaa },
#endif
	};
}

/* Native 26.6 brightness and display-off swaps use binary64 nits, not iDAC. */
static u64 dcp_nits_binary64(u32 nits)
{
	u64 bits = 0;

	if (nits) {
		unsigned int exponent = fls(nits) - 1;

		/* All u32 integers are exactly representable; no kernel FP use. */
		bits = (u64)(exponent + 1023) << 52;
		bits |= ((u64)nits << (52 - exponent)) & GENMASK_ULL(51, 0);
	}

	return bits;
}

static void dcp_swap_set_brightness(struct DCP_FW_NAME(dcp_swap) *swap, u32 nits,
				    u32 maximum)
{
	swap->bl_update = 1;
	swap->bl_flags[1] = 1;
#if defined(DCP_FW_T8140) || defined(DCP_FW_T8142)
	/* Supply the complete linear-nits configuration. A zero gain or limit
	 * can turn a valid requested level into zero physical backlight output. */
	if (maximum) {
		swap->bl_flags[2] = 1;
		swap->bl_flags[4] = 1;
		put_unaligned_le64(dcp_nits_binary64(maximum), &swap->bl_limit_nits);
		put_unaligned_le64(0x3ff0000000000000ULL, &swap->bl_scale);
		put_unaligned_le64(0x3ff0000000000000ULL, &swap->bl_scale_inverse);
	}
#endif
	put_unaligned_le64(dcp_nits_binary64(nits), &swap->bl_nits);
}

static void dcp_swap_set_hdr_brightness(struct DCP_FW_NAME(dcp_swap) *swap,
				      u32 nits, u32 maximum, bool hdr)
{
	/* T6041/J616c reference: /backlight LmaxProduct=1600*65536,
	 * EDRPotentialHeadroom=16*65536. The GUI reference ramps physical
	 * nits together with reciprocal pixel gain at 0x37e and headroom at
	 * 0x3e6. Always reset both gains on the return to SDR.
	 */
	u32 physical = hdr ? min_t(u64, (u64)nits * 16, 1600) : nits;
	u64 scale = 1ULL << 32, headroom = 1ULL << 32;

	if (nits && physical) {
		scale = div_u64((u64)nits << 32, physical);
		headroom = div_u64((u64)physical << 32, nits);
	}
	swap->bl_update = 1;
	swap->bl_flags[1] = 1;
	swap->bl_flags[2] = 1;
	swap->bl_flags[4] = 1;
	put_unaligned_le64(dcp_nits_binary64(physical), &swap->bl_nits);
	put_unaligned_le64(dcp_nits_binary64(hdr ? 1600 : maximum),
			   &swap->bl_limit_nits);
	put_unaligned_le64(apple_color_fixed_to_binary64(scale, 32),
			   &swap->bl_scale);
	put_unaligned_le64(apple_color_fixed_to_binary64(headroom, 32),
			   &swap->bl_scale_inverse);
}

#else
typedef struct dcp_set_power_state_req dcp_power_state_req_t;
typedef struct iomfb_abort_swaps_dcp_req dcp_abort_swaps_req_t;
typedef struct iomfb_abort_swaps_dcp_resp dcp_abort_swaps_resp_t;
typedef struct dcp_read_edt_data_resp dcp_read_edt_data_resp_t;
typedef struct dcp_swap_complete_intent_gated dcp_swap_intent_t;
typedef u32 dcp_bool_arg_t;

static dcp_power_state_req_t dcp_power_state_req(u64 state,
						 enum dcp_power_transition transition)
{
	return (dcp_power_state_req_t){
		.unklong = state,
		.unkbool = transition != DCP_POWER_TRANSITION_NONE,
		.unkint_null = transition != DCP_POWER_TRANSITION_NONE,
	};
}

static dcp_bool_arg_t dcp_bool_arg(bool value)
{
	return value;
}
#endif

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
static u64 dcp_iomfb_client(struct apple_dcp *dcp)
{
	/* Native passes its IOUserClient pointer as an opaque client identity. */
	return (u64)(unsigned long)dcp;
}
#endif

static struct DCP_FW_NAME(dcp_swap_start_req)
dcp_swap_start_request(struct apple_dcp *dcp)
{
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	return (struct DCP_FW_NAME(dcp_swap_start_req)){
		.client = dcp_iomfb_client(dcp),
#if DCP_FW_VER >= DCP_FW_VERSION(27, 2, 0)
		.padding = { },
#else
		.padding = { 0xaa, 0xaa, 0xaa },
#endif
	};
#else
	return (struct DCP_FW_NAME(dcp_swap_start_req)){ 0 };
#endif
}

static dcp_abort_swaps_req_t dcp_abort_swaps_request(struct apple_dcp *dcp)
{
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	return (dcp_abort_swaps_req_t){ .client = dcp_iomfb_client(dcp) };
#else
	return (dcp_abort_swaps_req_t){ .client.flag2 = 1 };
#endif
}

/* Register defines used in bandwidth setup structure */
#define REG_DOORBELL_BIT(idx) (2 + (idx))

struct dcp_wait_cookie {
	struct kref refcount;
	struct completion done;
	int error;
	void (*panel_preflight_done)(struct apple_dcp *, void *, void *);
};

static void release_wait_cookie(struct kref *ref)
{
	struct dcp_wait_cookie *cookie;
	cookie = container_of(ref, struct dcp_wait_cookie, refcount);

        kfree(cookie);
}

DCP_THUNK_OUT(iomfb_a131_pmu_service_matched, iomfbep_a131_pmu_service_matched, u32);
DCP_THUNK_OUT(iomfb_a132_backlight_service_matched, iomfbep_a132_backlight_service_matched, u32);
DCP_THUNK_OUT(iomfb_a358_vi_set_temperature_hint, iomfbep_a358_vi_set_temperature_hint, u32);

IOMFB_THUNK_INOUT(set_matrix);
IOMFB_THUNK_INOUT(get_color_remap_mode);
IOMFB_THUNK_INOUT(last_client_close);
DCP_THUNK_INOUT(iomfb_abort_swaps_dcp, iomfbep_abort_swaps_dcp,
		dcp_abort_swaps_req_t, dcp_abort_swaps_resp_t);

DCP_THUNK_INOUT(dcp_swap_submit, dcpep_swap_submit,
		struct DCP_FW_NAME(dcp_swap_submit_req),
		struct DCP_FW_NAME(dcp_swap_submit_resp));

DCP_THUNK_INOUT(dcp_swap_start, dcpep_swap_start,
		struct DCP_FW_NAME(dcp_swap_start_req),
		struct DCP_FW_NAME(dcp_swap_start_resp));

DCP_THUNK_INOUT(dcp_set_power_state, dcpep_set_power_state,
		dcp_power_state_req_t,
		struct dcp_set_power_state_resp);

DCP_THUNK_INOUT(dcp_set_digital_out_mode, dcpep_set_digital_out_mode,
		struct dcp_set_digital_out_mode_req, u32);

DCP_THUNK_INOUT(dcp_set_display_device, dcpep_set_display_device, u32, u32);

DCP_THUNK_OUT(dcp_set_display_refresh_properties,
	      dcpep_set_display_refresh_properties, u32);

#if DCP_FW_VER >= DCP_FW_VERSION(13, 2, 0)
DCP_THUNK_INOUT(dcp_late_init_signal, dcpep_late_init_signal,
		dcp_bool_arg_t, u32);
#else
DCP_THUNK_OUT(dcp_late_init_signal, dcpep_late_init_signal, u32);
#endif
DCP_THUNK_IN(dcp_flush_supports_power, dcpep_flush_supports_power,
	     dcp_bool_arg_t);
DCP_THUNK_OUT(dcp_create_default_fb, dcpep_create_default_fb, u32);
DCP_THUNK_OUT(dcp_start_signal, dcpep_start_signal, u32);
DCP_THUNK_VOID(dcp_setup_video_limits, dcpep_setup_video_limits);
DCP_THUNK_VOID(dcp_set_create_dfb, dcpep_set_create_dfb);
#if DCP_FW_VER >= DCP_FW_VERSION(27, 2, 0)
DCP_THUNK_OUT(dcp_first_client_open, dcpep_first_client_open, u32);
#else
DCP_THUNK_VOID(dcp_first_client_open, dcpep_first_client_open);
#endif

DCP_THUNK_INOUT(dcp_set_parameter_dcp, dcpep_set_parameter_dcp,
		struct dcp_set_parameter_dcp, u32);

DCP_THUNK_INOUT(dcp_enable_disable_video_power_savings,
		dcpep_enable_disable_video_power_savings, u32, int);

DCP_THUNK_OUT(dcp_is_main_display, dcpep_is_main_display, u32);

#ifdef DCP_FW_T8140
/*
 * Private diagnostic: metadata update uses the existing Asahi Interchange
 * layout calculation. RGB tiles are 16x16 and have eight metadata bytes;
 * metadata dimensions round up to powers of two. No captured dimensions.
 */
#define NEO_DFB_IX_TILE_PIXELS 16U
#define NEO_DFB_IX_METADATA_BYTES 8U
#define NEO_DFB_IX_PIXEL_BYTES 4U
#define NEO_DFB_IX_METADATA_ALIGNMENT 16U
struct neo_dfb_update_req {
	struct DCP_FW_NAME(dcp_surface) surface;
	u8 surface_null;
	u8 padding[3];
} __packed;
struct neo_dfb_create_req {
	u32 width;
	u32 height;
} __packed;
static_assert(sizeof(struct neo_dfb_update_req) == 560);
static_assert(sizeof(struct neo_dfb_create_req) == 8);
DCP_THUNK_INOUT(neo_update_dfb, iomfbep_update_dfb, struct neo_dfb_update_req,
		u32);
static void neo_default_fb_updated(struct apple_dcp *dcp, void *out,
				   void *cookie)
{
	struct dcp_channel *ch = &dcp->ch_cb;
	u32 result = get_unaligned((u32 *)out);
	u8 *success = ch->output[ch->depth - 1];
	*success = result != 0;
	dev_info(dcp->dev, "private DFB metadata update returned %u\n", result);
	dcp_ack(dcp, DCP_CONTEXT_CB);
}
static bool trampoline_create_default_fb(struct apple_dcp *dcp, int tag,
					 void *out, void *in)
{
	const struct neo_dfb_create_req *req = in;
	struct neo_dfb_update_req update = { 0 };
	u64 tiles_x, tiles_y, metadata_x, metadata_y, size;

	trace_iomfb_callback(dcp, tag, "create_default_fb_with_metadata");
	if (!dcp_has_panel(dcp)) {
		*(u8 *)out = true;
		return true;
	}
	if (!req->width || !req->height || req->width > U16_MAX ||
	    req->height > U16_MAX) {
		*(u8 *)out = false;
		return true;
	}
	tiles_x = DIV_ROUND_UP(req->width, NEO_DFB_IX_TILE_PIXELS);
	tiles_y = DIV_ROUND_UP(req->height, NEO_DFB_IX_TILE_PIXELS);
	metadata_x = DIV_ROUND_UP(roundup_pow_of_two(req->width),
				  NEO_DFB_IX_TILE_PIXELS);
	metadata_y = DIV_ROUND_UP(roundup_pow_of_two(req->height),
				  NEO_DFB_IX_TILE_PIXELS);
	size = PAGE_ALIGN(
		tiles_x * tiles_y * NEO_DFB_IX_TILE_PIXELS *
			NEO_DFB_IX_TILE_PIXELS * NEO_DFB_IX_PIXEL_BYTES +
		ALIGN(metadata_x * metadata_y * NEO_DFB_IX_METADATA_BYTES,
		      NEO_DFB_IX_METADATA_ALIGNMENT));
	if (size > U32_MAX) {
		*(u8 *)out = false;
		return true;
	}
	update.surface.base.is_premultiplied = 1;
	update.surface.base.format = DCP_FORMAT_BGRA;
	update.surface.base.pix_size = 1;
	update.surface.base.pel_w = 1;
	update.surface.base.pel_h = 1;
	update.surface.base.buf_size = size;
	update.surface.base.has_comp = 1;
	update.surface.base.has_planes = 1;
	if (!dcp->crtc || !dcp->crtc->base.primary) {
		dev_err(dcp->dev,
			"DFB metadata has no owning DRM primary plane\n");
		*(u8 *)out = false;
		return true;
	}
	update.surface.base.surface_id = dcp->crtc->base.primary->base.id;
	if (!update.surface.base.surface_id) {
		*(u8 *)out = false;
		return true;
	}
	dev_info(
		dcp->dev,
		"private DFB %ux%u allocation=%#llx surface=%u metadata only\n",
		req->width, req->height, size, update.surface.base.surface_id);
	neo_update_dfb(dcp, false, &update, neo_default_fb_updated, NULL);
	return false;
}
#endif

#ifdef DCP_FW_T8140
static const struct dcp_method_entry neo_boot_capability = {
	.name = "native_early_boot_capability",
	.tag = { 'A', '0', '3', '3' },
};
static void neo_boot_capability_done(struct apple_dcp *dcp, void *out,
				     void *cookie)
{
	struct dcp_channel *ch = &dcp->ch_cb;
	u8 *success = ch->output[ch->depth - 1];

	dev_info(dcp->dev,
		 "early A033 capability reply=%*phN cmd_depth=%u cb_depth=%u\n",
		 4, out, dcp->ch_cmd.depth, dcp->ch_cb.depth);
	*success = true;
	dcp_ack(dcp, DCP_CONTEXT_CB);
}
static bool trampoline_native_boot_capability(struct apple_dcp *dcp, int tag,
					      void *out, void *in)
{
	trace_iomfb_callback(dcp, tag, "native_boot_capability_query");
	dcp_push(dcp, false, &neo_boot_capability, 0, 4, NULL,
		 neo_boot_capability_done, NULL);
	return false;
}
#endif

/* DCP callback handlers */
static void dcpep_cb_nop(struct apple_dcp *dcp)
{
	/* No operation */
}

static u8 dcpep_cb_true(struct apple_dcp *dcp)
{
	return true;
}

static u8 dcpep_cb_false(struct apple_dcp *dcp)
{
	return false;
}

static u32 dcpep_cb_zero(struct apple_dcp *dcp)
{
	return 0;
}

static void dcpep_cb_swap_complete(struct apple_dcp *dcp,
				   struct DCP_FW_NAME(dc_swap_complete_resp) *resp)
{
	ktime_t now = ktime_get();
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	u64 counter = dcp_read_firmware_time();
	u64 presented = get_unaligned_le64(&resp->timestamps[2]);

	/* Notifications make these fields valid. Reject absent, stale or
	 * future clocks before using them to phase subsequent submissions.
	 */
	if (presented && presented <= counter && counter - presented < 24000000 &&
	    presented >= READ_ONCE(dcp->last_fw_present_ticks))
		WRITE_ONCE(dcp->last_fw_present_ticks, presented);
#endif
	trace_iomfb_swap_complete(dcp, resp->swap_id);
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	trace_iomfb_swap_timing(dcp, resp->swap_id, resp->opaque[0],
		get_unaligned_le64(resp->opaque + 0x1a), counter,
		get_unaligned_le64(&resp->timestamps[0]),
		get_unaligned_le64(&resp->timestamps[1]),
		get_unaligned_le64(&resp->timestamps[2]),
		get_unaligned_le64(&resp->timestamps[3]),
		get_unaligned_le64(&resp->timestamps[4]));
#endif
	dcp->last_swap_id = resp->swap_id;
#ifdef DCP_FW_T8140
	if (smp_load_acquire(&dcp->modeset_blank_valid) &&
	    resp->swap_id == READ_ONCE(dcp->modeset_blank_id)) {
		WRITE_ONCE(dcp->modeset_blank_valid, false);
		/* An internal black frame is not the client's page flip. */
		return;
	}
#endif

	dcp_drm_crtc_page_flip(dcp, now);
	if (dcp->crc_enabled) {
		u32 crc32 = 0;
		drm_crtc_add_crc_entry(&dcp->crtc->base, true, resp->swap_id, &crc32);
	}
}

/* special */
static void complete_vi_set_temperature_hint(struct apple_dcp *dcp, void *out, void *cookie)
{
	// ack D100 cb_match_pmu_service
	dcp_ack(dcp, DCP_CONTEXT_CB);
}

static bool iomfbep_cb_match_pmu_service(struct apple_dcp *dcp, int tag, void *out, void *in)
{
	trace_iomfb_callback(dcp, tag, __func__);
	iomfb_a358_vi_set_temperature_hint(dcp, false,
					   complete_vi_set_temperature_hint,
					   NULL);

	// return false for deferred ACK
	return false;
}

static void complete_pmu_service_matched(struct apple_dcp *dcp, void *out, void *cookie)
{
	struct dcp_channel *ch = &dcp->ch_cb;
	u8 *succ = ch->output[ch->depth - 1];

	*succ = true;

	// ack D206 cb_match_pmu_service_2
	dcp_ack(dcp, DCP_CONTEXT_CB);
}

static bool iomfbep_cb_match_pmu_service_2(struct apple_dcp *dcp, int tag, void *out, void *in)
{
	trace_iomfb_callback(dcp, tag, __func__);

	iomfb_a131_pmu_service_matched(dcp, false, complete_pmu_service_matched,
				       out);

	// return false for deferred ACK
	return false;
}

static void complete_backlight_service_matched(struct apple_dcp *dcp, void *out, void *cookie)
{
	struct dcp_channel *ch = &dcp->ch_cb;
	u8 *succ = ch->output[ch->depth - 1];

	*succ = true;

	// ack D206 cb_match_backlight_service
	dcp_ack(dcp, DCP_CONTEXT_CB);
}

static bool iomfbep_cb_match_backlight_service(struct apple_dcp *dcp, int tag, void *out, void *in)
{
	trace_iomfb_callback(dcp, tag, __func__);

	if (!dcp_has_panel(dcp)) {
		u8 *succ = out;
		*succ = true;
		return true;
	}

	iomfb_a132_backlight_service_matched(dcp, false, complete_backlight_service_matched, out);

	// return false for deferred ACK
	return false;
}

static void iomfb_cb_pr_publish(struct apple_dcp *dcp, struct iomfb_property *prop)
{
	switch (prop->id) {
#ifdef DCP_FW_T8140
	case 19: /* 26.6 brightnessLevel, in 16.16 nits */
		if (dcp_has_panel(dcp) && !dcp->brightness.initialized)
			dcp->brightness.nits = min_t(u32,
				prop->value / dcp->brightness.scale,
				dcp->brightness.maximum);
		break;
#endif
#if DCP_FW_VER < DCP_FW_VERSION(26, 6, 0)
#if DCP_FW_VER < DCP_FW_VERSION(14, 7, 0)
	case IOMFB_PROPERTY_NITS_V13_3:
#else
	case IOMFB_PROPERTY_NITS_V14_7:
#endif
	{
		if (dcp_has_panel(dcp)) {
			dcp->brightness.nits = prop->value / dcp->brightness.scale;
			/* notify backlight device of the initial brightness */
			if (!dcp->brightness.bl_dev && dcp->brightness.maximum > 0)
				schedule_work(&dcp->bl_register_wq);
			trace_iomfb_brightness(dcp, prop->value);
		}
		break;
	}
#endif
	default:
		dev_dbg(dcp->dev, "pr_publish: id: %d = %u\n", prop->id, prop->value);
	}
}

static struct dcp_get_uint_prop_resp
dcpep_cb_get_uint_prop(struct apple_dcp *dcp, struct dcp_get_uint_prop_req *req)
{
	struct dcp_get_uint_prop_resp resp = (struct dcp_get_uint_prop_resp){
	    .value = 0
	};

	if (dcp->panel.has_mini_led &&
	    memcmp(req->obj, "SUMP", sizeof(req->obj)) == 0) { /* "PMUS */
	    if (strncmp(req->key, "Temperature", sizeof(req->key)) == 0) {
		/*
		 * TODO: value from j314c, find out if it is temperature in
		 *       centigrade C and which temperature sensor reports it
		 */
		resp.value = 3029;
		resp.ret = true;
	    }
	}

	return resp;
}

static u8 iomfbep_cb_sr_set_property_int(struct apple_dcp *dcp,
					 struct iomfb_sr_set_property_int_req *req)
{
	if (memcmp(req->obj, "FMOI", sizeof(req->obj)) == 0) { /* "IOMF */
		if (strncmp(req->key, "Brightness_Scale", sizeof(req->key)) == 0) {
			if (!req->value_null)
				dcp->brightness.scale = req->value;
		}
	}

	return 1;
}

static void iomfbep_cb_set_fx_prop(struct apple_dcp *dcp, struct iomfb_set_fx_prop_req *req)
{
    // TODO: trace this, see if there properties which needs to used later
}

/*
 * Callback to map a buffer allocated with allocate_buf for PIODMA usage.
 * PIODMA is separate from the main DCP and uses own IOVA space on a dedicated
 * stream of the display DART, rather than the expected DCP DART.
 */
static struct DCP_FW_NAME(dcp_map_buf_resp)
dcpep_cb_map_piodma(struct apple_dcp *dcp, struct dcp_map_buf_req *req)
{
	struct dcp_mem_descriptor *memdesc;
	struct sg_table *map;
	ssize_t ret;

	if (req->buffer >= ARRAY_SIZE(dcp->memdesc))
		goto reject;

	memdesc = &dcp->memdesc[req->buffer];
	map = &memdesc->map;

	if (!map->sgl)
		goto reject;

	/* use the piodma iommu domain to map against the right IOMMU */
	ret = iommu_map_sgtable(dcp->iommu_dom, memdesc->dva, map,
				IOMMU_READ | IOMMU_WRITE);

	/* HACK: expect size to be 16K aligned since the iommu API only maps
	 *       full pages
	 */
	if (ret < 0 || ret != ALIGN(memdesc->size, SZ_16K)) {
		dev_err(dcp->dev, "iommu_map_sgtable() returned %zd instead of expected buffer size of %zu\n", ret, memdesc->size);
		goto reject;
	}

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	return (struct DCP_FW_NAME(dcp_map_buf_resp)){
		.buffer = req->buffer,
		.dva = memdesc->dva,
	};
#else
	return (struct DCP_FW_NAME(dcp_map_buf_resp)){ .dva = memdesc->dva };
#endif

reject:
	dev_err(dcp->dev, "denying map of invalid buffer %llx for piodma\n",
		req->buffer);
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	return (struct DCP_FW_NAME(dcp_map_buf_resp)){
		.buffer = req->buffer,
		.ret = EINVAL,
	};
#else
	return (struct DCP_FW_NAME(dcp_map_buf_resp)){ .ret = EINVAL };
#endif
}

static void dcpep_cb_unmap_piodma(struct apple_dcp *dcp,
				  struct dcp_unmap_buf_resp *resp)
{
	struct dcp_mem_descriptor *memdesc;

	if (resp->buffer >= ARRAY_SIZE(dcp->memdesc)) {
		dev_warn(dcp->dev, "unmap request for out of range buffer %llu\n",
			 resp->buffer);
		return;
	}

	memdesc = &dcp->memdesc[resp->buffer];

	if (!memdesc->buf) {
		dev_warn(dcp->dev,
			 "unmap for non-mapped buffer %llu iova:0x%08llx\n",
			 resp->buffer, resp->dva);
		return;
	}

	if (memdesc->dva != resp->dva) {
		dev_warn(dcp->dev, "unmap buffer %llu address mismatch "
			 "memdesc.dva:%llx dva:%llx\n", resp->buffer,
			 memdesc->dva, resp->dva);
		return;
	}

	/* use the piodma iommu domain to unmap from the right IOMMU */
	/* HACK: expect size to be 16K aligned since the iommu API only maps
	 *       full pages
	 */
	iommu_unmap(dcp->iommu_dom, memdesc->dva, ALIGN(memdesc->size, SZ_16K));
}

/*
 * Allocate an IOVA contiguous buffer mapped to the DCP. The buffer need not be
 * physically contiguous, however we should save the sgtable in case the
 * buffer needs to be later mapped for PIODMA.
 */
static dcp_allocate_buffer_resp_t
dcpep_cb_allocate_buffer(struct apple_dcp *dcp,
			 struct dcp_allocate_buffer_req *req)
{
	dcp_allocate_buffer_resp_t resp = { 0 };
	struct dcp_mem_descriptor *memdesc;
	size_t size;
	u32 id;

	resp.dva_size = ALIGN(req->size, 4096);
	resp.mem_desc_id =
		find_first_zero_bit(dcp->memdesc_map, DCP_MAX_MAPPINGS);

	if (resp.mem_desc_id >= DCP_MAX_MAPPINGS) {
		dev_warn(dcp->dev, "DCP overflowed mapping table, ignoring\n");
		resp.dva_size = 0;
		resp.mem_desc_id = 0;
		return resp;
	}
	id = resp.mem_desc_id;
	set_bit(id, dcp->memdesc_map);

	memdesc = &dcp->memdesc[id];

	memdesc->size = resp.dva_size;
	/* HACK: align size to 16K since the iommu API only maps full pages */
	size = ALIGN(resp.dva_size, SZ_16K);
	memdesc->buf = dma_alloc_coherent(dcp->dev, size,
					  &memdesc->dva, GFP_KERNEL);

	dma_get_sgtable(dcp->dev, &memdesc->map, memdesc->buf, memdesc->dva,
			size);
	resp.dva = memdesc->dva;

	return resp;
}

static u8 dcpep_cb_release_mem_desc(struct apple_dcp *dcp, u32 *mem_desc_id)
{
	struct dcp_mem_descriptor *memdesc;
	size_t size;
	u32 id = *mem_desc_id;

	if (id >= DCP_MAX_MAPPINGS) {
		dev_warn(dcp->dev,
			 "unmap request for out of range mem_desc_id %u", id);
		return 0;
	}

	if (!test_and_clear_bit(id, dcp->memdesc_map)) {
		dev_warn(dcp->dev, "unmap request for unused mem_desc_id %u\n",
			 id);
		return 0;
	}

	memdesc = &dcp->memdesc[id];
	size = ALIGN(memdesc->size, SZ_16K);
	if (memdesc->buf) {
		sg_free_table(&memdesc->map);
		dma_free_coherent(dcp->dev, size, memdesc->buf, memdesc->dva);
		memdesc->buf = NULL;
		memset(&memdesc->map, 0, sizeof(memdesc->map));
	} else {
		memdesc->reg = 0;
	}

	memdesc->size = 0;

	return 1;
}

/* Validate that the specified region is a display register */
static bool is_disp_register(struct apple_dcp *dcp, u64 start, u64 end)
{
	int i;

	for (i = 0; i < dcp->nr_disp_registers; ++i) {
		struct resource *r = dcp->disp_registers[i];

		if ((start >= r->start) && (end <= r->end))
			return true;
	}

	return false;
}

/*
 * Map contiguous physical memory into the DCP's address space. The firmware
 * uses this to map the display registers we advertise in
 * sr_map_device_memory_with_index, so we bounds check against that to guard
 * safe against malicious coprocessors.
 */
static struct dcp_map_physical_resp
dcpep_cb_map_physical(struct apple_dcp *dcp, struct dcp_map_physical_req *req)
{
	int size = ALIGN(req->size, 4096);
	dma_addr_t dva;
	u32 id;

	if (!is_disp_register(dcp, req->paddr, req->paddr + size - 1)) {
		dev_err(dcp->dev, "refusing to map phys address %llx size %llx\n",
			req->paddr, req->size);
		return (struct dcp_map_physical_resp){};
	}

	id = find_first_zero_bit(dcp->memdesc_map, DCP_MAX_MAPPINGS);
	set_bit(id, dcp->memdesc_map);
	dcp->memdesc[id].size = size;
	dcp->memdesc[id].reg = req->paddr;

	dva = dma_map_resource(dcp->dev, req->paddr, size, DMA_BIDIRECTIONAL, 0);
	WARN_ON(dva == DMA_MAPPING_ERROR);

	return (struct dcp_map_physical_resp){
		.dva_size = size,
		.mem_desc_id = id,
		.dva = dva,
	};
}

static u64 dcpep_cb_get_frequency(struct apple_dcp *dcp)
{
	return clk_get_rate(dcp->clk);
}

static struct DCP_FW_NAME(dcp_map_reg_resp) dcpep_cb_map_reg(struct apple_dcp *dcp,
						struct DCP_FW_NAME(dcp_map_reg_req) *req)
{
	if (req->index >= dcp->nr_disp_registers) {
		dev_warn(dcp->dev, "attempted to read invalid reg index %u\n",
			 req->index);

		return (struct DCP_FW_NAME(dcp_map_reg_resp)){ .ret = 1 };
	} else {
		struct resource *rsrc = dcp->disp_registers[req->index];
#if DCP_FW_VER >= DCP_FW_VERSION(13, 2, 0)
		dma_addr_t dva;
		size_t size = resource_size(rsrc);

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
		/*
		 * 26.6 returns register-window physical addresses directly. DCP
		 * issues these firmware-owned MMIO transactions on its dedicated
		 * DART-bypass stream; installing a mapping in the normal DMA stream
		 * does not affect them.
		 */
		dva = rsrc->start;
		dev_dbg(dcp->dev,
			 "D411: physical reg[%u] DVA/PA %#llx size %#zx\n",
			 req->index, (unsigned long long)dva, size);
#else
		dva = dma_map_resource(dcp->dev, rsrc->start, size,
				       DMA_BIDIRECTIONAL, 0);
		WARN_ON(dva == DMA_MAPPING_ERROR);
#endif
#endif

		return (struct DCP_FW_NAME(dcp_map_reg_resp)){
			.addr = rsrc->start,
			.length = resource_size(rsrc),
#if DCP_FW_VER >= DCP_FW_VERSION(13, 2, 0)
			.dva = dva,
#endif
		};
	}
}

static dcp_read_edt_data_resp_t
dcpep_cb_read_edt_data(struct apple_dcp *dcp, struct dcp_read_edt_data_req *req)
{
	return (dcp_read_edt_data_resp_t){
		.value[0] = req->value[0],
		.ret = 0,
	};
}

static void iomfbep_cb_enable_backlight_message_ap_gated(struct apple_dcp *dcp,
							 u8 *enabled)
{
	/*
	 * update backlight brightness on next swap, on non mini-LED displays
	 * DCP seems to set an invalid iDAC value after coming out of DPMS.
	 * syslog: "[BrightnessLCD.cpp:743][AFK]nitsToDBV: iDAC out of range"
	 */
	dcp->brightness.update = true;
	schedule_work(&dcp->bl_update_wq);
}

/* Chunked data transfer for property dictionaries */
static u8 dcpep_cb_prop_start(struct apple_dcp *dcp, u32 *length)
{
	if (dcp->chunks.data != NULL) {
		dev_warn(dcp->dev, "ignoring spurious transfer start\n");
		return false;
	}

	dcp->chunks.length = *length;
	dcp->chunks.data = devm_kzalloc(dcp->dev, *length, GFP_KERNEL);

	if (!dcp->chunks.data) {
		dev_warn(dcp->dev, "failed to allocate chunks\n");
		return false;
	}

	return true;
}

static u8 dcpep_cb_prop_chunk(struct apple_dcp *dcp,
			      struct dcp_set_dcpav_prop_chunk_req *req)
{
	if (!dcp->chunks.data) {
		dev_warn(dcp->dev, "ignoring spurious chunk\n");
		return false;
	}

	if (req->offset + req->length > dcp->chunks.length) {
		dev_warn(dcp->dev, "ignoring overflowing chunk\n");
		return false;
	}

	memcpy(dcp->chunks.data + req->offset, req->data, req->length);
	return true;
}

static bool dcpep_process_chunks(struct apple_dcp *dcp,
				 struct dcp_set_dcpav_prop_end_req *req)
{
	struct dcp_parse_ctx ctx;
	int ret;

	if (!dcp->chunks.data) {
		dev_warn(dcp->dev, "ignoring spurious end\n");
		return false;
	}

	ret = parse(dcp, dcp->chunks.data, dcp->chunks.length, &ctx);

	if (ret) {
		dev_warn(dcp->dev, "bad header on dcpav props\n");
		return false;
	}

	if (!strcmp(req->key, "TimingElements")) {
		dcp->modes = enumerate_modes(&ctx, &dcp->nr_modes,
					     dcp->width_mm, dcp->height_mm,
					     dcp->notch_height);

		if (IS_ERR(dcp->modes)) {
			dev_warn(dcp->dev, "failed to parse modes\n");
			dcp->modes = NULL;
			dcp->nr_modes = 0;
			return false;
		}
		if (dcp->nr_modes == 0)
			dev_warn(dcp->dev, "TimingElements without valid modes!\n");
	} else if (!strcmp(req->key, "DisplayAttributes")) {
		ret = parse_display_attributes(&ctx, &dcp->width_mm,
					&dcp->height_mm);

		if (ret) {
			dev_warn(dcp->dev, "failed to parse display attribs\n");
			return false;
		}

		dcp_set_dimensions(dcp);
	}

	return true;
}

static u8 dcpep_cb_prop_end(struct apple_dcp *dcp,
			    struct dcp_set_dcpav_prop_end_req *req)
{
	u8 resp = dcpep_process_chunks(dcp, req);

	/* move chunked data to connector to provide it via debugfs */
	dcp_connector_update_dict(dcp->connector, req->key, &dcp->chunks);
	dcp->chunks.data = NULL;
	dcp->chunks.length = 0;

	return resp;
}

/* Boot sequence */
static void boot_done(struct apple_dcp *dcp, void *out, void *cookie)
{
	struct dcp_channel *ch = &dcp->ch_cb;
	u8 *succ = ch->output[ch->depth - 1];
	dev_dbg(dcp->dev, "boot done\n");

	*succ = true;
	dcp_ack(dcp, DCP_CONTEXT_CB);
}

static void boot_5(struct apple_dcp *dcp, void *out, void *cookie)
{
	dcp_set_display_refresh_properties(dcp, false, boot_done, NULL);
}

static void boot_4(struct apple_dcp *dcp, void *out, void *cookie)
{
#if DCP_FW_VER >= DCP_FW_VERSION(13, 2, 0)
#ifdef DCP_FW_T8140
	/* Runtime macOS 26.6 cold startup passes false on the Neo. */
	dcp_bool_arg_t late_init = dcp_bool_arg(false);
#else
	dcp_bool_arg_t late_init = dcp_bool_arg(true);
#endif
	dcp_late_init_signal(dcp, false, &late_init, boot_5, NULL);
#else
	dcp_late_init_signal(dcp, false, boot_5, NULL);
#endif
}

static void boot_3(struct apple_dcp *dcp, void *out, void *cookie)
{
	dcp_bool_arg_t v_true = dcp_bool_arg(true);

	dcp_flush_supports_power(dcp, false, &v_true, boot_4, NULL);
}

#ifdef DCP_FW_T8140
/*
 * Public IOMFB get_display_size/set_config_frame_size/program_config_frame_size.
 * Derive dimensions from this firmware, before the FIRST setup_video_limits.
 */
static const struct dcp_method_entry panel_frame_query = {
	.name = "get_display_size",
	.tag = { 'A', '4', '4', '5' },
};
static const struct dcp_method_entry panel_frame_set = {
	.name = "set_config_frame_size",
	.tag = { 'A', '1', '0', '4' },
};
static const struct dcp_method_entry panel_frame_program = {
	.name = "program_config_frame_size",
	.tag = { 'A', '1', '0', '5' },
};
static void panel_frame_programmed(struct apple_dcp *dcp, void *out,
				   void *cookie)
{
	dev_info(dcp->dev, "cold panel frame programming acknowledged\n");
	dcp_setup_video_limits(dcp, false, boot_3, NULL);
}
static void panel_frame_written(struct apple_dcp *dcp, void *out, void *cookie)
{
	dcp_push(dcp, false, &panel_frame_program, 0, 0, NULL,
		 panel_frame_programmed, NULL);
}
static void panel_frame_queried(struct apple_dcp *dcp, void *out, void *cookie)
{
	struct {
		__le32 width;
		__le32 height;
	} req = {
		cpu_to_le32(get_unaligned_le32(out)),
		cpu_to_le32(get_unaligned_le32(out + 4)),
	};
	if ((!le32_to_cpu(req.width) || !le32_to_cpu(req.height)) &&
	    dcp->modes && dcp->nr_modes == 1) {
		req.width = cpu_to_le32(dcp->modes[0].mode.hdisplay);
		req.height = cpu_to_le32(dcp->modes[0].mode.vdisplay);
		dev_info(dcp->dev,
			 "using the sole firmware-advertised panel timing\n");
	}
	if (!le32_to_cpu(req.width) || !le32_to_cpu(req.height)) {
		struct device_node *fb = of_find_compatible_node(
			NULL, NULL, "simple-framebuffer");
		u32 width = 0, height = 0;

		if (fb) {
			of_property_read_u32(fb, "width", &width);
			of_property_read_u32(fb, "height", &height);
			of_node_put(fb);
		}
		if (width && height && width <= U16_MAX && height <= U16_MAX) {
			req.width = cpu_to_le32(width);
			req.height = cpu_to_le32(height);
			dev_info(
				dcp->dev,
				"cold panel dimensions from the boot framebuffer\n");
		}
	}
	if (!le32_to_cpu(req.width) || !le32_to_cpu(req.height)) {
		dev_warn(
			dcp->dev,
			"no valid firmware or handoff frame dimensions; preserving old boot path\n");
		dcp_setup_video_limits(dcp, false, boot_3, NULL);
		return;
	}
	dev_info(dcp->dev, "cold panel frame %ux%u BEFORE first video limits\n",
		 le32_to_cpu(req.width), le32_to_cpu(req.height));
	dcp_push(dcp, false, &panel_frame_set, sizeof(req), 0, &req,
		 panel_frame_written, NULL);
}
static const struct dcp_method_entry panel_dfb_compression = {
	.name = "get_dfb_compression_info",
	.tag = { 'A', '0', '3', '5' },
};
static const struct dcp_method_entry panel_dfb_info = {
	.name = "get_dfb_info",
	.tag = { 'A', '0', '3', '4' },
};
static const struct dcp_method_entry panel_config_query = {
	.name = "get_config_frame_size",
	.tag = { 'A', '1', '0', '3' },
};
static void panel_config_queried(struct apple_dcp *dcp, void *out, void *cookie)
{
	const u8 outputs[4] = { 0, 0, 0xaa, 0xaa };

	dev_info(dcp->dev, "cold config query returned %*phN\n", 8, out);
	dcp_push(dcp, false, &panel_frame_query, 4, 8, (void *)outputs,
		 panel_frame_queried, NULL);
}
static void panel_dfb_queried(struct apple_dcp *dcp, void *out, void *cookie)
{
	const u8 request[12] = { [10] = 0xaa, [11] = 0xaa };

	dev_info(dcp->dev, "cold DFB metadata returned %*phN\n", 44, out);
	dcp_push(dcp, false, &panel_config_query, sizeof(request), 8,
		 (void *)request, panel_config_queried, NULL);
}
static void panel_compression_queried(struct apple_dcp *dcp, void *out,
				      void *cookie)
{
	const u8 request[44] = { [41 ... 43] = 0xaa };

	dev_info(dcp->dev, "cold DFB compression returned %*phN\n", 8, out);
	dcp_push(dcp, false, &panel_dfb_info, sizeof(request), 44,
		 (void *)request, panel_dfb_queried, NULL);
}
#endif

static void boot_2(struct apple_dcp *dcp, void *out, void *cookie)
{
#ifdef DCP_FW_T8140
	if (dcp_has_panel(dcp)) {
		dev_info(
			dcp->dev,
			"cold create_default_fb reply=%*phN cmd_depth=%u cb_depth=%u\n",
			4, out, dcp->ch_cmd.depth, dcp->ch_cb.depth);
		const u8 request[8] = { [5 ... 7] = 0xaa };

		dcp_push(dcp, false, &panel_dfb_compression, sizeof(request), 8,
			 (void *)request, panel_compression_queried, NULL);
		return;
	}
#endif
	dcp_setup_video_limits(dcp, false, boot_3, NULL);
}

static void boot_1_5(struct apple_dcp *dcp, void *out, void *cookie)
{
	dcp_create_default_fb(dcp, false, boot_2, NULL);
}

/* Use special function signature to defer the ACK */
static bool dcpep_cb_boot_1(struct apple_dcp *dcp, int tag, void *out, void *in)
{
	trace_iomfb_callback(dcp, tag, __func__);
	dcp_set_create_dfb(dcp, false, boot_1_5, NULL);
	return false;
}

static struct dcp_allocate_bandwidth_resp dcpep_cb_allocate_bandwidth(struct apple_dcp *dcp,
						struct dcp_allocate_bandwidth_req *req)
{
	return (struct dcp_allocate_bandwidth_resp){
		.unk1 = req->unk1,
		.unk2 = req->unk2,
		.ret = 1,
	};
}

static struct dcp_rt_bandwidth dcpep_cb_rt_bandwidth(struct apple_dcp *dcp)
{
	struct dcp_rt_bandwidth rt_bw = (struct dcp_rt_bandwidth){
			.reg_scratch = 0,
			.reg_doorbell = 0,
			.doorbell_bit = 0,
	};

	if (!dcp_disable_rt_bandwidth && dcp->disp_bw_scratch_index) {
		u32 offset = dcp->disp_bw_scratch_offset;
		u32 index = dcp->disp_bw_scratch_index;
		rt_bw.reg_scratch = dcp->disp_registers[index]->start + offset;
	}

	if (!dcp_disable_rt_bandwidth && dcp->disp_bw_doorbell_index) {
		u32 index = dcp->disp_bw_doorbell_index;
		rt_bw.reg_doorbell = dcp->disp_registers[index]->start;
		rt_bw.doorbell_bit = REG_DOORBELL_BIT(dcp->index);
		/*
		 * This is most certainly not padding. t8103-dcp crashes without
		 * setting this immediately during modeset on 12.3 and 13.5
		 * firmware.
		 */
		rt_bw.padding[3] = 0x4;
	}

	return rt_bw;
}

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
static struct dcp_set_frame_sync_props_resp_v26_6_0
dcpep_cb_set_frame_sync_props(
	struct apple_dcp *dcp,
	struct dcp_set_frame_sync_props_req_v26_6_0 *req)
{
	struct dcp_set_frame_sync_props_resp_v26_6_0 resp;

	memcpy(resp.props, req->props, sizeof(resp.props));
#ifdef DCP_FW_T8140
	/*
	 * Bounded native D006 request/ACK comparisons preserve every other
	 * in/out byte. These seven byte positions are always cleared.
	 */
	static const u8 native_cleared_bytes[] = { 65, 66, 68, 73, 74, 75, 76 };

	for (unsigned int i = 0; i < ARRAY_SIZE(native_cleared_bytes); i++)
		resp.props[native_cleared_bytes[i]] = 0;
#else
	memset(&resp.props[73], 0, 3);
#endif
	return resp;
}
#else
static struct dcp_set_frame_sync_props_resp
dcpep_cb_set_frame_sync_props(struct apple_dcp *dcp,
			      struct dcp_set_frame_sync_props_req *req)
{
	return (struct dcp_set_frame_sync_props_resp){};
}
#endif

/* Callback to get the current time as milliseconds since the UNIX epoch */
static u64 dcpep_cb_get_time(struct apple_dcp *dcp)
{
	return ktime_to_ms(ktime_get_real());
}

struct dcp_swap_cookie {
	struct kref refcount;
	struct completion done;
	u32 swap_id;
};

static void release_swap_cookie(struct kref *ref)
{
	struct dcp_swap_cookie *cookie;
	cookie = container_of(ref, struct dcp_swap_cookie, refcount);

        kfree(cookie);
}

static void dcp_swap_cleared(struct apple_dcp *dcp, void *data, void *cookie)
{
	struct DCP_FW_NAME(dcp_swap_submit_resp) *resp = data;

	if (cookie) {
		struct dcp_swap_cookie *info = cookie;
		complete(&info->done);
		kref_put(&info->refcount, release_swap_cookie);
	}

	if (resp->ret) {
		dev_err(dcp->dev, "swap_clear failed! status %u\n", resp->ret);
		dcp_drm_crtc_vblank(dcp->crtc);
		return;
	}

	while (!list_empty(&dcp->swapped_out_fbs)) {
		struct dcp_fb_reference *entry;
		entry = list_first_entry(&dcp->swapped_out_fbs,
					 struct dcp_fb_reference, head);
		if (entry->swap_id == dcp->last_swap_id)
			break;
		if (entry->fb)
			drm_framebuffer_put(entry->fb);
		list_del(&entry->head);
		kfree(entry);
	}
}

static void dcp_swap_clear_started(struct apple_dcp *dcp, void *data,
				   void *cookie)
{
	struct DCP_FW_NAME(dcp_swap_start_resp) *resp = data;
	DCP_FW_UNION(dcp->swap).swap.swap_id = resp->swap_id;

	if (cookie) {
		struct dcp_swap_cookie *info = cookie;
		info->swap_id = resp->swap_id;
	}

	dcp_swap_submit(dcp, false, &DCP_FW_UNION(dcp->swap), dcp_swap_cleared, cookie);
}

static void dcp_on_final(struct apple_dcp *dcp, void *out, void *cookie)
{
	struct dcp_wait_cookie *wait = cookie;

	if (wait) {
		complete(&wait->done);
		kref_put(&wait->refcount, release_wait_cookie);
	}
}

static void dcp_on_set_parameter(struct apple_dcp *dcp, void *out,
				 void *cookie);

#ifdef DCP_FW_T8140
/*
 * Native internal-panel transitions use this preflight in both directions.
 * The individual policy bits are not decoded: A476 takes a u32 value of one,
 * and the following A478 ACK consistently contains a zero u32 before
 * A412/A473 are issued. This is the reply, not the caller's output buffer.
 */
static const struct dcp_method_entry dcp_panel_a476 = {
	.name = "dcpep_panel_a476",
	.tag = { 'A', '4', '7', '6' },
};

static const struct dcp_method_entry dcp_panel_a478 = {
	.name = "dcpep_panel_a478",
	.tag = { 'A', '4', '7', '8' },
};

static void dcp_panel_preflight_checked(struct apple_dcp *dcp, void *out,
					void *cookie)
{
	struct dcp_wait_cookie *wait = cookie;
	u32 response = *(u32 *)out;

	if (response != 0) {
		dev_err(dcp->dev, "panel power preflight returned %u\n",
			response);
		wait->error = -EPROTO;
		dcp_on_final(dcp, out, cookie);
		return;
	}
	wait->panel_preflight_done(dcp, out, cookie);
}

static void dcp_panel_preflight_written(struct apple_dcp *dcp, void *out,
					void *cookie)
{
	dcp_push(dcp, false, &dcp_panel_a478, 0, sizeof(u32), NULL,
		 dcp_panel_preflight_checked, cookie);
}

static void dcp_panel_preflight(struct apple_dcp *dcp,
				void (*next)(struct apple_dcp *, void *,
					     void *),
				void *cookie)
{
	struct dcp_wait_cookie *wait = cookie;
	u32 policy = 1;

	wait->panel_preflight_done = next;
	dcp_push(dcp, false, &dcp_panel_a476, sizeof(policy), 0, &policy,
		 dcp_panel_preflight_written, cookie);
}
#endif

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
static const struct dcp_method_entry dcp_prepare_wake_method = {
	.name = "dcpep_prepare_wake",
#ifdef DCP_FW_T8142
	.tag = { 'A', '4', '6', '4' },
#else
	.tag = { 'A', '4', '1', '4' },
#endif
};

static const struct dcp_method_entry dcp_finish_wake_method = {
	.name = "dcpep_finish_wake",
#ifdef DCP_FW_T8142
	.tag = { 'A', '5', '3', '5' },
#else
	.tag = { 'A', '4', '7', '4' },
#endif
};

static const struct dcp_method_entry dcp_get_mode_info_method = {
	.name = "dcpep_get_mode_info",
	.tag = { 'A', '3', '6', '4' },
};
#endif

static void dcp_on_set_power_state(struct apple_dcp *dcp, void *out, void *cookie)
{
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	u32 handle = dcp->main_display ? 0 : 2;

#ifdef DCP_FW_T8140
	/*
	 * The fixed internal panel retains its display selection across DPMS.
	 * Native panel wake completes A473 without selecting it again (A411).
	 */
	if (dcp_has_panel(dcp)) {
		dcp_on_final(dcp, out, cookie);
		return;
	}
#endif
	dcp_set_display_device(dcp, false, &handle,
			       dcp->main_display ? dcp_on_final : dcp_on_set_parameter,
			       cookie);
#else
	dcp_power_state_req_t req =
		dcp_power_state_req(1, DCP_POWER_TRANSITION_NONE);

	dcp_set_power_state(dcp, false, &req, dcp_on_final, cookie);
#endif
}

static void dcp_on_set_parameter(struct apple_dcp *dcp, void *out, void *cookie)
{
	struct dcp_set_parameter_dcp param;
	u32 count =
#if DCP_FW_VER >= DCP_FW_VERSION(13, 2, 0)
		3;
#else
		1;
#endif

	memset(&param, 0xaa, sizeof(param));
	param.param = IOMFBPARAM_ADAPTIVE_SYNC;
	memset(param.value, 0, count * sizeof(param.value[0]));
	param.count = count;

	dcp_set_parameter_dcp(dcp, false, &param,
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
			      dcp_on_final,
#else
			      dcp_on_set_power_state,
#endif
			      cookie);
}

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
static void dcp_poweron_after_main_display(struct apple_dcp *dcp, void *out,
					   void *cookie)
{
	dcp_power_state_req_t power_req =
		dcp_power_state_req(1, DCP_POWER_TRANSITION_NONE);

	/* Native Neo uses OOBCMD for power-on and CMD for power-off. */
	dcp_set_power_state(dcp,
#ifdef DCP_FW_T8140
			    dcp_has_panel(dcp),
#else
			    false,
#endif
			    &power_req, dcp_on_set_power_state, cookie);
}

static void dcp_poweron_after_finish_wake(struct apple_dcp *dcp, void *out,
					  void *cookie)
{
	dcp_is_main_display(dcp, false, dcp_poweron_after_main_display, cookie);
}

static void dcp_poweron_after_first_client(struct apple_dcp *dcp, void *out,
					   void *cookie)
{
	dcp_push(dcp, false, &dcp_finish_wake_method, 0, sizeof(u32), NULL,
		 dcp_poweron_after_finish_wake, cookie);
}

#ifdef DCP_FW_T8140
static void panel_poweron_status2(struct apple_dcp *dcp, void *out,
				  void *cookie)
{
	dcp_panel_preflight(dcp, dcp_poweron_after_finish_wake, cookie);
}
static void panel_poweron_finished(struct apple_dcp *dcp, void *out,
				   void *cookie)
{
	dcp_push(dcp, false, &dcp_panel_a478, 0, 4, NULL, panel_poweron_status2,
		 cookie);
}
static void panel_first_client_opened(struct apple_dcp *dcp, void *out,
				      void *cookie)
{
	dcp->panel_client_opened = true;
	dev_info(dcp->dev, "initial panel client opened once\n");
	dcp_push(dcp, false, &dcp_finish_wake_method, 0, 4, NULL,
		 panel_poweron_finished, cookie);
}
static void panel_poweron_status1(struct apple_dcp *dcp, void *out,
				  void *cookie)
{
	if (!dcp->panel_client_opened)
		dcp_first_client_open(dcp, false, panel_first_client_opened,
				      cookie);
	else
		panel_poweron_finished(dcp, out, cookie);
}
#endif

static void dcp_poweron_after_prepare_wake(struct apple_dcp *dcp, void *out,
					   void *cookie)
{
#ifdef DCP_FW_T8140
	if (dcp_has_panel(dcp)) {
		dcp_push(dcp, false, &dcp_panel_a478, 0, 4, NULL,
			 panel_poweron_status1, cookie);
		return;
	}
#endif

#ifdef DCP_FW_T8142
	dcp_poweron_after_first_client(dcp, out, cookie);
#else
	/* Ordinary panel blanking retains the client opened during startup.
	 * The J616c 26.6.2 display-sleep/wake capture goes from A414 directly
	 * to the display query and A473(1), without A457/A474. Reopening the
	 * client here is reserved for the external pipeline's full wake path.
	 */
	if (dcp_has_panel(dcp) || dcp_retirement_retained_display(dcp)) {
		dcp_is_main_display(dcp, false, dcp_poweron_after_main_display,
				    cookie);
		return;
	}

	dcp_first_client_open(dcp, false, dcp_poweron_after_first_client,
			      cookie);
#endif
}
#endif

#ifdef DCP_FW_T8140
/*
 * Runtime property 112 is named NormalModeActive by D104. Native A352
 * requests 0/1 immediately cause the logged APT auto/normal transitions.
 * Set the normal-mode policy once before the initial internal-panel poweron.
 */
#define NEO_PROPERTY_NORMAL_MODE_ACTIVE 112U
struct neo_mode_property_request {
	__le32 property;
	__le32 value;
} __packed;
static const struct dcp_method_entry neo_apply_property = {
	.name = "neo_apply_normal_mode_property",
	.tag = { 'A', '3', '5', '2' },
};
static void panel_initial_normal_mode_applied(struct apple_dcp *dcp, void *out,
					      void *cookie)
{
	const u8 prepare[8] = { 0, 0, 0, 0, 0, 0xaa, 0xaa, 0xaa };
	u32 reply = get_unaligned_le32(out);
	/*
	 * Native A352(112,0) and A352(112,1) both acknowledge with zero.
	 * Do not interpret the historical bool declaration as success=true.
	 */
	dev_info(dcp->dev, "private Neo NormalModeActive policy reply=%u\n",
		 reply);
	if (reply != 0) {
		((struct dcp_wait_cookie *)cookie)->error = -EPROTO;
		dcp_on_final(dcp, out, cookie);
		return;
	}
	dcp_push(dcp, false, &dcp_prepare_wake_method, 8, 8, (void *)prepare,
		 dcp_poweron_after_prepare_wake, cookie);
}
static void panel_initial_selection_done(struct apple_dcp *dcp, void *out,
					 void *cookie)
{
	const struct neo_mode_property_request request = {
		.property = cpu_to_le32(NEO_PROPERTY_NORMAL_MODE_ACTIVE),
		.value = cpu_to_le32(1),
	};
	static_assert(sizeof(request) == 8);
	dcp_push(dcp, false, &neo_apply_property, sizeof(request), 4,
		 (void *)&request, panel_initial_normal_mode_applied, cookie);
}
#endif

void DCP_FW_NAME(iomfb_poweron)(struct apple_dcp *dcp)
{
	struct dcp_wait_cookie *cookie;
	int ret;
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	const u8 prepare_wake[8] = { 0, 0, 0, 0, 0, 0xaa, 0xaa, 0xaa };
#else
	u32 handle;
#endif
	dev_info(dcp->dev, "dcp_poweron() starting\n");

	cookie = kzalloc(sizeof(*cookie), GFP_KERNEL);
	if (!cookie)
		return;

	init_completion(&cookie->done);
	kref_init(&cookie->refcount);
	/* increase refcount to ensure the receiver has a reference */
	kref_get(&cookie->refcount);

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	/* This is the wake ordering observed on 26.6 after A500 put the
	 * external-display pipeline to sleep.  Omitting A414/A474, or selecting
	 * the display before A473, leaves fControllerPowerState at zero and DCP
	 * silently swallows every scanout swap. */
#ifdef DCP_FW_T8140
	if (dcp_has_panel(dcp) && !dcp->panel_client_opened) {
		u32 handle = dcp->main_display ? 0 : 2;

		dcp_set_display_device(dcp, false, &handle,
				       panel_initial_selection_done, cookie);
	} else
#endif
		dcp_push(dcp, false, &dcp_prepare_wake_method,
			 sizeof(prepare_wake), sizeof(u64),
			 (void *)prepare_wake, dcp_poweron_after_prepare_wake,
			 cookie);
#else
	if (dcp->main_display) {
		handle = 0;
		dcp_set_display_device(dcp, false, &handle, dcp_on_set_power_state,
				       cookie);
	} else {
		handle = 2;
		dcp_set_display_device(dcp, false, &handle,
				       dcp_on_set_parameter, cookie);
	}
#endif
	ret = wait_for_completion_timeout(&cookie->done, msecs_to_jiffies(10000));

	if (ret == 0) {
		dev_warn(dcp->dev, "wait for power timed out, connector will be broken\n");
	} else if (ret > 0) {
		int msecs = jiffies_to_msecs(ret);
		if (msecs > 6000)
			dev_info(dcp->dev, "dcp_set_power_state_req returned, %d ms remaining\n", msecs);
		else
			dev_warn(dcp->dev, "dcp_set_power_state_req returned, %d ms remaining\n", msecs);
	} else {
		drm_connector_set_link_status_property(&dcp->connector->base,
						       DRM_MODE_LINK_STATUS_BAD);
		dev_warn(dcp->dev, "wait for completion error: %d\n", ret);
	}

	ret = cookie->error;
	kref_put(&cookie->refcount, release_wait_cookie);
	if (ret) {
		drm_connector_set_link_status_property(
			&dcp->connector->base, DRM_MODE_LINK_STATUS_BAD);
		return;
	}

	/* Force a brightness update after poweron, to restore the brightness */
	dcp->brightness.update = true;
}

static void complete_set_powerstate(struct apple_dcp *dcp, void *out,
				    void *cookie)
{
	struct dcp_wait_cookie *wait = cookie;

	if (wait) {
		complete(&wait->done);
		kref_put(&wait->refcount, release_wait_cookie);
	}
}

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
static void dcp_poweroff_after_main_display(struct apple_dcp *dcp, void *out,
					     void *cookie)
{
	dcp_power_state_req_t power_req =
		dcp_power_state_req(0, DCP_POWER_TRANSITION_DISPLAY_OFF);

	dcp_set_power_state(dcp, false, &power_req, complete_set_powerstate,
			    cookie);
}

#ifdef DCP_FW_T8140
static void dcp_poweroff_after_panel_preflight(struct apple_dcp *dcp, void *out,
					       void *cookie)
{
	dcp_is_main_display(dcp, false, dcp_poweroff_after_main_display,
			    cookie);
}
#endif

#ifdef DCP_FW_T8140
static void panel_poweroff_status2(struct apple_dcp *dcp, void *out,
				   void *cookie)
{
	dcp_panel_preflight(dcp, dcp_poweroff_after_panel_preflight, cookie);
}
static void panel_poweroff_status1(struct apple_dcp *dcp, void *out,
				   void *cookie)
{
	dcp_push(dcp, false, &dcp_panel_a478, 0, 4, NULL,
		 panel_poweroff_status2, cookie);
}
#endif

static void dcp_poweroff_after_prepare_state(struct apple_dcp *dcp, void *out,
					      void *cookie)
{
#ifdef DCP_FW_T8140
	if (dcp_has_panel(dcp)) {
		dcp_push(dcp, false, &dcp_panel_a478, 0, 4, NULL,
			 panel_poweroff_status1, cookie);
		return;
	}
#endif
	dcp_is_main_display(dcp, false, dcp_poweroff_after_main_display, cookie);
}
#endif

#if DCP_FW_VER < DCP_FW_VERSION(26, 6, 0)
static void last_client_closed_poff(struct apple_dcp *dcp, void *out,
				    void *cookie)
{
	dcp_power_state_req_t power_req =
		dcp_power_state_req(0, DCP_POWER_TRANSITION_DISPLAY_OFF);
	dcp_set_power_state(dcp, false, &power_req, complete_set_powerstate,
			    cookie);
}

static void aborted_swaps_dcp_poff(struct apple_dcp *dcp, void *out, void *cookie)
{
	struct iomfb_last_client_close_req last_client_req = {};

#if DCP_FW_VER >= DCP_FW_VERSION(14, 7, 0)
	/* iomfb_last_client_close times out on 14.7. T8132 26.6 firmware
	 * still completes it. */
	if (!dcp_is_t8132(dcp)) {
		last_client_closed_poff(dcp, NULL, cookie);
		return;
	}
#endif
	iomfb_last_client_close(dcp, false, &last_client_req,
				last_client_closed_poff, cookie);
}
#endif

static int dcp_poweroff_sequence(struct apple_dcp *dcp)
{
	int ret, swap_id;
#ifdef DCP_FW_T8140
	/* Observe the completed swap epoch before submitting the clear frame. */
	u32 clear_ack_sequence = smp_load_acquire(&dcp->swap_ack_sequence);
#endif
#if DCP_FW_VER < DCP_FW_VERSION(26, 6, 0)
	dcp_abort_swaps_req_t abort_req = dcp_abort_swaps_request(dcp);
#endif
	struct dcp_swap_cookie *cookie;
	struct dcp_wait_cookie *poff_cookie;
	struct DCP_FW_NAME(dcp_swap_start_req) swap_req =
		dcp_swap_start_request(dcp);
	struct DCP_FW_NAME(dcp_swap_submit_req) *swap = &DCP_FW_UNION(dcp->swap);

	cookie = kzalloc(sizeof(*cookie), GFP_KERNEL);
	if (!cookie)
		return -ENOMEM;
	init_completion(&cookie->done);
	kref_init(&cookie->refcount);
	/* increase refcount to ensure the receiver has a reference */
	kref_get(&cookie->refcount);

	// clear surfaces
	memset(swap, 0, sizeof(*swap));

	swap->swap.swap_enabled =
		swap->swap.swap_completed = IOMFB_SET_BACKGROUND | 0x7;
	swap->swap.bg_color = 0xFF000000;

	/*
	 * Turn off the backlight. This matters because the DCP's idea of
	 * backlight brightness gets desynced after a power change, and it
	 * needs to be told it's going to turn off so it will consider the
	 * subsequent update on poweron an actual change and restore the
	 * brightness.
	 */
	if (dcp_has_panel(dcp)) {
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
		dcp_swap_set_brightness(&swap->swap, 0, 0);
#else
#if DCP_FW_VER < DCP_FW_VERSION(14, 7, 0)
		swap->swap.bl_unk = 1;
#else
		swap->swap.bl_update = 1;
#endif
		swap->swap.bl_value = 0;
		swap->swap.bl_power = 0;
#endif
	}

	/* Null all surfaces */
	for (int l = 0; l < SWAP_SURFACES; l++)
		swap->surf_null[l] = true;
#if DCP_FW_VER >= DCP_FW_VERSION(13, 2, 0)
#ifndef DCP_FW_T8140
	for (int l = 0; l < ARRAY_SIZE(swap->surf2_null); l++)
		swap->surf2_null[l] = true;
#endif
	swap->unkU32Ptr_null = true;
	swap->unkU32out_null = true;
#endif

	dcp_swap_start(dcp, false, &swap_req, dcp_swap_clear_started, cookie);

	ret = wait_for_completion_timeout(&cookie->done, msecs_to_jiffies(50));
	swap_id = cookie->swap_id;
	kref_put(&cookie->refcount, release_swap_cookie);
	if (ret <= 0) {
		dcp->crashed = true;
		return -ETIMEDOUT;
	}

	dev_dbg(dcp->dev, "%s: clear swap submitted: %u\n", __func__, swap_id);

#ifdef DCP_FW_T8140
	if (dcp_has_panel(dcp)) {
		/*
		 * An A408 acknowledgment accepts the clear frame; D590 retires it.
		 * Native panel poweroff waits until that D590 has itself been ACKed
		 * before A414/A473. Use the existing acknowledged-swap condition.
		 */
		/* Acquire the swap ID published before the completed ACK epoch. */
		ret = wait_event_timeout(
			dcp->swap_ack_wait,
			smp_load_acquire(&dcp->swap_ack_sequence) !=
					clear_ack_sequence &&
				READ_ONCE(dcp->swap_acked_id) == swap_id,
			msecs_to_jiffies(1000));
		if (!ret) {
			dev_err(dcp->dev,
				"private sleep clear completion timed out: swap=%u\n",
				swap_id);
			dcp->crashed = true;
			return -ETIMEDOUT;
		}
		dev_info(dcp->dev,
			 "private sleep clear completed and ACKed: swap=%u\n",
			 swap_id);
	}
#endif

	poff_cookie = kzalloc(sizeof(*poff_cookie), GFP_KERNEL);
	if (!poff_cookie)
		return -ENOMEM;
	init_completion(&poff_cookie->done);
	kref_init(&poff_cookie->refcount);
	/* increase refcount to ensure the receiver has a reference */
	kref_get(&poff_cookie->refcount);

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	/* Native 26.6 ordinary hot-unplug goes directly from its clear
	 * transaction through A414/A412/A473.  A469 abort-swaps and A458
	 * last-client-close only appear in full shutdown/sleep traces, and may
	 * tear down state which the link power-off callbacks still require. */
	{
		const u8 prepare_state[8] = {
			0, 0, 0, 0, 0, 0xaa, 0xaa, 0xaa,
		};

		dcp_push(dcp, false, &dcp_prepare_wake_method,
			 sizeof(prepare_state), sizeof(u64), (void *)prepare_state,
			 dcp_poweroff_after_prepare_state, poff_cookie);
	}
#else
	iomfb_abort_swaps_dcp(dcp, false, &abort_req,
				aborted_swaps_dcp_poff, poff_cookie);
#endif
	ret = wait_for_completion_timeout(&poff_cookie->done,
					  msecs_to_jiffies(1000));

	if (ret == 0)
		dev_warn(dcp->dev, "setPowerState(0) timeout %u ms\n", 1000);
	else if (ret > 0)
		dev_dbg(dcp->dev,
			"setPowerState(0) finished with %d ms to spare",
			jiffies_to_msecs(ret));

	kref_put(&poff_cookie->refcount, release_wait_cookie);

	dev_info(dcp->dev, "dcp_poweroff() done\n");
	return ret > 0 ? 0 : ret ? ret : -ETIMEDOUT;
}

void DCP_FW_NAME(iomfb_poweroff)(struct apple_dcp *dcp)
{
	dcp_poweroff_sequence(dcp);
}

static void last_client_closed_sleep(struct apple_dcp *dcp, void *out, void *cookie)
{
	dcp_power_state_req_t power_req =
		dcp_power_state_req(0, DCP_POWER_TRANSITION_RESTARTABLE_SLEEP);
	dcp_set_power_state(dcp, false, &power_req, complete_set_powerstate, cookie);
}

static void aborted_swaps_dcp_sleep(struct apple_dcp *dcp, void *out, void *cookie)
{
	struct iomfb_last_client_close_req req = { 0 };
	iomfb_last_client_close(dcp, false, &req, last_client_closed_sleep, cookie);
}

void DCP_FW_NAME(iomfb_sleep)(struct apple_dcp *dcp)
{
	int ret;
	dcp_abort_swaps_req_t req = dcp_abort_swaps_request(dcp);

	struct dcp_wait_cookie *cookie;

	cookie = kzalloc(sizeof(*cookie), GFP_KERNEL);
	if (!cookie)
		return;
	init_completion(&cookie->done);
	kref_init(&cookie->refcount);
	/* increase refcount to ensure the receiver has a reference */
	kref_get(&cookie->refcount);

	iomfb_abort_swaps_dcp(dcp, false, &req, aborted_swaps_dcp_sleep,
				cookie);
	ret = wait_for_completion_timeout(&cookie->done,
					  msecs_to_jiffies(1000));

	if (ret == 0)
		dev_warn(dcp->dev, "setDCPPower(0) timeout %u ms\n", 1000);

	kref_put(&cookie->refcount, release_wait_cookie);
	dev_info(dcp->dev, "dcp_sleep() done\n");
}

static void dcpep_cb_hotplug_state(struct apple_dcp *dcp, u64 connected)
{
	struct apple_connector *connector = dcp->connector;

	/* DCP issues hotplug_gated callbacks after SetPowerState() calls on
	 * devices with display (macbooks, imacs). This must not result in
	 * connector state changes on DRM side. Some applications won't enable
	 * a CRTC with a connector in disconnected state. Weston after DPMS off
	 * is one example. dcp_is_main_display() returns true on devices with
	 * integrated display. Ignore the hotplug_gated() callbacks there.
	 */
	if (dcp->main_display || dcp_retirement_logically_off(dcp))
		return;

	if (dcp->during_modeset) {
		dev_info(dcp->dev,
			 "cb_hotplug() ignored during modeset connected:%llu\n",
			 connected);
		return;
	}

	dev_info(dcp->dev, "cb_hotplug() connected:%llu, valid_mode:%d\n",
		 connected, dcp->valid_mode);

	/* Hotplug invalidates mode. DRM doesn't always handle this. */
	if (!connected) {
		dcp->valid_mode = false;
		/* after unplug swap will not complete until the next
		 * set_digital_out_mode */
		schedule_work(&dcp->vblank_wq);
	}

	if (connector && connector->connected != !!connected) {
		connector->connected = !!connected;
		dcp->valid_mode = false;
		schedule_work(&connector->hotplug_wq);
	}
}

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
static struct dcp_hotplug_resp_v26_6
dcpep_cb_hotplug(struct apple_dcp *dcp, struct dcp_hotplug_req_v26_6 *req)
{
	struct dcp_hotplug_resp_v26_6 resp = { 0 };

	dcpep_cb_hotplug_state(dcp, req->connected);

	/* Every captured 26.6 connected response has an unaligned 0xffffffff
	 * field at offsets 71..74.  Byte 75 is padding and varies in native
	 * traces, so leave it initialized to zero.  The disconnected response
	 * contains additional state that is not decoded yet. */
	if (req->connected)
		memset(&resp.opaque[0x47], 0xff, sizeof(u32));

	return resp;
}
#else
static void dcpep_cb_hotplug(struct apple_dcp *dcp, u64 *connected)
{
	dcpep_cb_hotplug_state(dcp, *connected);
}
#endif

static void
dcpep_cb_swap_complete_intent_gated(struct apple_dcp *dcp,
				    dcp_swap_intent_t *info)
{
	trace_iomfb_swap_complete_intent_gated(dcp, info->swap_id,
		info->width, info->height);
}

static void
dcpep_cb_abort_swap_ap_gated(struct apple_dcp *dcp, u32 *swap_id)
{
	trace_iomfb_abort_swap_ap_gated(dcp, *swap_id);
}

static struct dcpep_get_tiling_state_resp
dcpep_cb_get_tiling_state(struct apple_dcp *dcp,
			  struct dcpep_get_tiling_state_req *req)
{
	return (struct dcpep_get_tiling_state_resp){
		.value = 0,
		.ret = 1,
	};
}

static u8 dcpep_cb_create_backlight_service(struct apple_dcp *dcp)
{
	return dcp_has_panel(dcp);
}

TRAMPOLINE_VOID(trampoline_nop, dcpep_cb_nop);
TRAMPOLINE_OUT(trampoline_true, dcpep_cb_true, u8);
TRAMPOLINE_OUT(trampoline_false, dcpep_cb_false, u8);
TRAMPOLINE_OUT(trampoline_zero, dcpep_cb_zero, u32);
TRAMPOLINE_IN(trampoline_swap_complete, dcpep_cb_swap_complete,
	      struct DCP_FW_NAME(dc_swap_complete_resp));
TRAMPOLINE_INOUT(trampoline_get_uint_prop, dcpep_cb_get_uint_prop,
		 struct dcp_get_uint_prop_req, struct dcp_get_uint_prop_resp);
TRAMPOLINE_IN(trampoline_set_fx_prop, iomfbep_cb_set_fx_prop,
	      struct iomfb_set_fx_prop_req)
TRAMPOLINE_INOUT(trampoline_map_piodma, dcpep_cb_map_piodma,
		 struct dcp_map_buf_req,
		 struct DCP_FW_NAME(dcp_map_buf_resp));
TRAMPOLINE_IN(trampoline_unmap_piodma, dcpep_cb_unmap_piodma,
	      struct dcp_unmap_buf_resp);
TRAMPOLINE_INOUT(trampoline_sr_set_property_int, iomfbep_cb_sr_set_property_int,
		 struct iomfb_sr_set_property_int_req, u8);
TRAMPOLINE_INOUT(trampoline_allocate_buffer, dcpep_cb_allocate_buffer,
		 struct dcp_allocate_buffer_req,
		 dcp_allocate_buffer_resp_t);
TRAMPOLINE_INOUT(trampoline_map_physical, dcpep_cb_map_physical,
		 struct dcp_map_physical_req, struct dcp_map_physical_resp);
TRAMPOLINE_INOUT(trampoline_release_mem_desc, dcpep_cb_release_mem_desc, u32,
		 u8);
TRAMPOLINE_INOUT(trampoline_map_reg, dcpep_cb_map_reg,
		 struct DCP_FW_NAME(dcp_map_reg_req),
		 struct DCP_FW_NAME(dcp_map_reg_resp));
TRAMPOLINE_INOUT(trampoline_read_edt_data, dcpep_cb_read_edt_data,
		 struct dcp_read_edt_data_req, dcp_read_edt_data_resp_t);
TRAMPOLINE_INOUT(trampoline_prop_start, dcpep_cb_prop_start, u32, u8);
TRAMPOLINE_INOUT(trampoline_prop_chunk, dcpep_cb_prop_chunk,
		 struct dcp_set_dcpav_prop_chunk_req, u8);
TRAMPOLINE_INOUT(trampoline_prop_end, dcpep_cb_prop_end,
		 struct dcp_set_dcpav_prop_end_req, u8);
TRAMPOLINE_INOUT(trampoline_allocate_bandwidth, dcpep_cb_allocate_bandwidth,
	       struct dcp_allocate_bandwidth_req, struct dcp_allocate_bandwidth_resp);
TRAMPOLINE_OUT(trampoline_rt_bandwidth, dcpep_cb_rt_bandwidth,
	       struct dcp_rt_bandwidth);
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
TRAMPOLINE_INOUT(trampoline_set_frame_sync_props,
		 dcpep_cb_set_frame_sync_props,
		 struct dcp_set_frame_sync_props_req_v26_6_0,
		 struct dcp_set_frame_sync_props_resp_v26_6_0);
#else
TRAMPOLINE_INOUT(trampoline_set_frame_sync_props, dcpep_cb_set_frame_sync_props,
		 struct dcp_set_frame_sync_props_req,
		 struct dcp_set_frame_sync_props_resp);
#endif
TRAMPOLINE_OUT(trampoline_get_frequency, dcpep_cb_get_frequency, u64);
TRAMPOLINE_OUT(trampoline_get_time, dcpep_cb_get_time, u64);
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
TRAMPOLINE_INOUT(trampoline_hotplug, dcpep_cb_hotplug,
		 struct dcp_hotplug_req_v26_6,
		 struct dcp_hotplug_resp_v26_6);
#else
TRAMPOLINE_IN(trampoline_hotplug, dcpep_cb_hotplug, u64);
#endif
TRAMPOLINE_IN(trampoline_swap_complete_intent_gated,
	      dcpep_cb_swap_complete_intent_gated,
	      dcp_swap_intent_t);
TRAMPOLINE_IN(trampoline_abort_swap_ap_gated, dcpep_cb_abort_swap_ap_gated, u32);
TRAMPOLINE_IN(trampoline_enable_backlight_message_ap_gated,
	      iomfbep_cb_enable_backlight_message_ap_gated, u8);
TRAMPOLINE_IN(trampoline_pr_publish, iomfb_cb_pr_publish,
	      struct iomfb_property);
TRAMPOLINE_INOUT(trampoline_get_tiling_state, dcpep_cb_get_tiling_state,
		 struct dcpep_get_tiling_state_req, struct dcpep_get_tiling_state_resp);
TRAMPOLINE_OUT(trampoline_create_backlight_service, dcpep_cb_create_backlight_service, u8);

/*
 * Callback for swap requests. If a swap failed, we'll never get a swap
 * complete event so we need to fake a vblank event early to avoid a hang.
 */

static void dcp_swapped(struct apple_dcp *dcp, void *data, void *cookie)
{
	struct DCP_FW_NAME(dcp_swap_submit_resp) *resp = data;

	if (resp->ret) {
		dev_err(dcp->dev, "swap failed! status %u\n", resp->ret);
		dcp_drm_crtc_vblank(dcp->crtc);
		return;
	}
	dcp->swap_start = ktime_get();

	while (!list_empty(&dcp->swapped_out_fbs)) {
		struct dcp_fb_reference *entry;
		entry = list_first_entry(&dcp->swapped_out_fbs,
					 struct dcp_fb_reference, head);
		if (entry->swap_id == dcp->last_swap_id)
			break;
		if (entry->fb)
			drm_framebuffer_put(entry->fb);
		list_del(&entry->head);
		kfree(entry);
	}
}

static void dcp_swap_started(struct apple_dcp *dcp, void *data, void *cookie)
{
	struct DCP_FW_NAME(dcp_swap_start_resp) *resp = data;

	DCP_FW_UNION(dcp->swap).swap.swap_id = resp->swap_id;

	trace_iomfb_swap_submit(dcp, resp->swap_id);
	dcp_swap_submit(dcp, false, &DCP_FW_UNION(dcp->swap), dcp_swapped, NULL);
}

/* Helpers to modeset and swap, used to flush */
static void do_swap(struct apple_dcp *dcp, void *data, void *cookie)
{
	struct DCP_FW_NAME(dcp_swap_start_req) start_req =
		dcp_swap_start_request(dcp);

	if (dcp->connector && dcp->connector->connected)
		dcp_swap_start(dcp, false, &start_req, dcp_swap_started, NULL);
	else
		dcp_drm_crtc_vblank(dcp->crtc);
}

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
struct dcp_modeset_cookie {
	/* Must be first: release_wait_cookie() frees this allocation. */
	struct dcp_wait_cookie wait;
	struct dcp_set_digital_out_mode_req actual;
	struct dcp_set_digital_out_mode_req bootstrap;
	u32 result;
	u32 adaptive_sync_rate;
	bool set_adaptive_sync;
};
#endif

static void complete_set_digital_out_mode(struct apple_dcp *dcp, void *data,
					  void *cookie)
{
	struct dcp_wait_cookie *wait = cookie;

	if (wait) {
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
		((struct dcp_modeset_cookie *)cookie)->result =
			get_unaligned_le32(data);
#endif
		complete(&wait->done);
		kref_put(&wait->refcount, release_wait_cookie);
	}
}

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)

static void dcp_get_mode_info(struct apple_dcp *dcp,
			      const struct dcp_set_digital_out_mode_req *mode,
			      dcp_callback_t cb, void *cookie)
{
	struct dcp_get_mode_info_req_v26_6 req;

	/* Native 26.6 requests on J616c clear the entire input record, including
	 * the opaque word at 0x68. T8132 requests keep the 0xaa fill outside the
	 * mode record. A364 fills the mode record before A413 consumes the
	 * selected timing/color pair.
	 */
	if (dcp_is_t8132(dcp)) {
		memset(&req, 0xaa, sizeof(req));
		memset(req.mode, 0, sizeof(req.mode));
	} else {
		memset(&req, 0, sizeof(req));
	}
	req.mode_null = 0;
	req.timing_mode_id = mode->timing_mode_id;
	req.color_mode_id = mode->color_mode_id;
	req.result_null = 0;
	memset(req.padding1, 0, sizeof(req.padding1));

	dcp_push(dcp, false, &dcp_get_mode_info_method, sizeof(req),
		 sizeof(struct dcp_get_mode_info_resp_v26_6), &req, cb, cookie);
}

/* Neo selects the pipe, resets adaptive sync, and completes a black swap
 * before A413. The M4 A364 prequery is absent from the native sequence. */
static void dcp_modeset_neo_selected(struct apple_dcp *dcp, void *data, void *cookie)
{
#ifndef DCP_FW_T8140
	struct dcp_modeset_cookie *modeset = cookie;
#endif

	if (get_unaligned_le32(data)) {
		complete_set_digital_out_mode(dcp, data, cookie);
		return;
	}
#ifdef DCP_FW_T8140
	/* Native A411 -> adaptive-sync state -> blank -> A413 sequence. */
	{
		struct dcp_set_parameter_dcp param = { };

		param.param = IOMFBPARAM_ADAPTIVE_SYNC;
		param.count = 3;
		dcp_set_parameter_dcp(dcp, false, &param,
				      complete_set_digital_out_mode, cookie);
	}
#else
	dcp_set_digital_out_mode(dcp, false, &modeset->actual,
				 complete_set_digital_out_mode, cookie);
#endif
}

/* Asahi's adaptive-sync parameter is a 16.16 minimum refresh rate.
 * Configure the capable mode once; KMS VRR hints subsequently select the
 * per-submission presentation policy without reconfiguring the link.
 */
static void dcp_modeset_after_adaptive_sync(struct apple_dcp *dcp, void *data,
					  void *cookie)
{
	struct dcp_modeset_cookie *modeset = cookie;
	u32 status = get_unaligned_le32(data);

	dev_info(dcp->dev, "adaptive sync min_rate=0x%x status=0x%x\n",
		 modeset->adaptive_sync_rate, status);
	if (status) {
		complete_set_digital_out_mode(dcp, data, cookie);
		return;
	}
	dcp_set_digital_out_mode(dcp, false, &modeset->actual,
				 complete_set_digital_out_mode, cookie);
}

static void dcp_modeset_after_actual_info(struct apple_dcp *dcp, void *data,
					   void *cookie)
{
	struct dcp_modeset_cookie *modeset = cookie;
	struct dcp_set_parameter_dcp parameter = {
		.param = IOMFBPARAM_ADAPTIVE_SYNC,
		.value = { modeset->adaptive_sync_rate, 0, 0, 0 },
		.count = 3,
	};

	if (modeset->set_adaptive_sync)
		dcp_set_parameter_dcp(dcp, false, &parameter,
				      dcp_modeset_after_adaptive_sync, cookie);
	else
		dcp_set_digital_out_mode(dcp, false, &modeset->actual,
					 complete_set_digital_out_mode, cookie);
}

static void dcp_modeset_after_bootstrap(struct apple_dcp *dcp, void *data,
					 void *cookie)
{
	struct dcp_modeset_cookie *modeset = cookie;

	if (get_unaligned_le32(data)) {
		complete_set_digital_out_mode(dcp, data, cookie);
		return;
	}

	dcp_get_mode_info(dcp, &modeset->actual,
			  dcp_modeset_after_actual_info, cookie);
}

static void dcp_modeset_after_bootstrap_info(struct apple_dcp *dcp, void *data,
					      void *cookie)
{
	struct dcp_modeset_cookie *modeset = cookie;

	dcp_set_digital_out_mode(dcp, false, &modeset->bootstrap,
				 dcp_modeset_after_bootstrap, cookie);
}
#endif


#ifdef DCP_FW_T8140
struct dcp_modeset_blank_cookie {
	struct kref refcount;
	struct completion submitted;
	struct DCP_FW_NAME(dcp_swap_submit_req) request;
	u32 swap_id;
	u32 result;
};

static void release_modeset_blank(struct kref *ref)
{
	kfree(container_of(ref, struct dcp_modeset_blank_cookie, refcount));
}

static void complete_modeset_blank(struct apple_dcp *dcp, void *data,
				   void *opaque)
{
	struct dcp_modeset_blank_cookie *cookie = opaque;
	struct DCP_FW_NAME(dcp_swap_submit_resp) *response = data;

	cookie->result = response->ret;
	complete(&cookie->submitted);
	kref_put(&cookie->refcount, release_modeset_blank);
}

static void start_modeset_blank(struct apple_dcp *dcp, void *data, void *opaque)
{
	struct dcp_modeset_blank_cookie *cookie = opaque;
	struct DCP_FW_NAME(dcp_swap_start_resp) *response = data;

	if (response->ret) {
		cookie->result = response->ret;
		complete(&cookie->submitted);
		kref_put(&cookie->refcount, release_modeset_blank);
		return;
	}
	cookie->swap_id = response->swap_id;
	cookie->request.swap.swap_id = response->swap_id;
	WRITE_ONCE(dcp->modeset_blank_id, response->swap_id);
	smp_store_release(&dcp->modeset_blank_valid, true);
	dcp_swap_submit(dcp, false, &cookie->request,
			complete_modeset_blank, cookie);
}

static int dcp_modeset_neo_blank(struct apple_dcp *dcp)
{
	struct dcp_modeset_blank_cookie *cookie;
	struct DCP_FW_NAME(dcp_swap_start_req) start = dcp_swap_start_request(dcp);
	u64 sequence = smp_load_acquire(&dcp->swap_ack_sequence);
	u32 swap_id, result;
	unsigned long remaining;
	int ret;

	cookie = kzalloc(sizeof(*cookie), GFP_KERNEL);
	if (!cookie)
		return -ENOMEM;
	init_completion(&cookie->submitted);
	kref_init(&cookie->refcount);
	kref_get(&cookie->refcount); /* callback ownership, including late ACKs */
	cookie->request.swap.swap_enabled = IOMFB_SET_BACKGROUND | 0x7;
	cookie->request.swap.swap_completed = IOMFB_SET_BACKGROUND | 0x7;
	cookie->request.swap.bg_color = 0xff000000;
	for (int i = 0; i < SWAP_SURFACES; i++)
		cookie->request.surf_null[i] = true;
	cookie->request.unkU32Ptr_null = true;
	cookie->request.unkU32out_null = true;

	dcp_swap_start(dcp, false, &start, start_modeset_blank, cookie);
	remaining = wait_for_completion_timeout(&cookie->submitted,
						msecs_to_jiffies(1000));
	if (!remaining) {
		kref_put(&cookie->refcount, release_modeset_blank);
		dev_err(dcp->dev, "mode blank submit timed out\n");
		return -ETIMEDOUT;
	}
	result = cookie->result;
	swap_id = cookie->swap_id;
	kref_put(&cookie->refcount, release_modeset_blank);
	if (result) {
		dev_err(dcp->dev, "mode blank submit failed: status=%u\n", result);
		return -EIO;
	}
	/* A408 ACK only accepts the swap. Wait for its actual D590 callback
	 * and the ACK of that callback before submitting a new digital mode. */
	ret = wait_event_timeout(dcp->swap_ack_wait,
		smp_load_acquire(&dcp->swap_ack_sequence) != sequence &&
		READ_ONCE(dcp->swap_acked_id) == swap_id,
		msecs_to_jiffies(1000));
	if (!ret) {
		dev_err(dcp->dev, "mode blank completion timed out: swap=%u\n", swap_id);
		return -ETIMEDOUT;
	}
	dev_info(dcp->dev, "mode blank completed and ACKed: swap=%u\n", swap_id);
	return 0;
}
#endif

int DCP_FW_NAME(iomfb_modeset)(struct apple_dcp *dcp,
			       struct drm_crtc_state *crtc_state,
			       bool hdr)
{
	struct dcp_display_mode *mode;
	struct dcp_wait_cookie *cookie;
	const struct dcp_color_mode *cmode = NULL;
	u32 color_mode_id;
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	struct dcp_modeset_cookie *modeset_cookie;
#endif
	int ret;

	mode = lookup_mode(dcp, &crtc_state->mode);
	if (!mode) {
		dev_err(dcp->dev, "no match for " DRM_MODE_FMT "\n",
			DRM_MODE_ARG(&crtc_state->mode));
		return -EIO;
	}

	color_mode_id = mode->color_mode_id;
	if (!dcp_has_panel(dcp) && hdr) {
		const struct dcp_color_mode *hdr_cmode =
			dcp_mode_hdr_color_mode(mode);

		if (hdr_cmode) {
			color_mode_id = hdr_cmode->id;
			cmode = hdr_cmode;
		}
	}

	dev_info(dcp->dev,
		 "select_mode(color:%d timing:%d hdr:%u) " DRM_MODE_FMT "\n",
		 color_mode_id, mode->timing_mode_id, hdr,
		 DRM_MODE_ARG(&crtc_state->mode));
	if (!cmode) {
		if (color_mode_id == mode->sdr_rgb.id)
			cmode = &mode->sdr_rgb;
		else if (color_mode_id == mode->sdr_444.id)
			cmode = &mode->sdr_444;
		else if (color_mode_id == mode->sdr.id)
			cmode = &mode->sdr;
		else if (color_mode_id == mode->best.id)
			cmode = &mode->best;
	}
	if (cmode)
		dev_info(dcp->dev,
			"select_mode() color mode depth:%hhu format:%u "
			"colorimetry:%u eotf:%u range:%u vrr:%u\n", cmode->depth,
			cmode->format, cmode->colorimetry, cmode->eotf,
			cmode->range, mode->vrr);

	dcp->mode = (struct dcp_set_digital_out_mode_req){
		.color_mode_id = color_mode_id,
		.timing_mode_id = mode->timing_mode_id
	};
	if (!dcp_has_panel(dcp))
		dcp->hdr_active = hdr && cmode && cmode->eotf == DCP_EOTF_ST_2084;

	/* Keep track of suspected vrr modes */
	dcp->use_timestamps = mode->vrr;

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	/*
	 * Native fixed-panel mode changes use A407 source/destination geometry,
	 * not the external digital-output A364/A413 sequence. Accept only the
	 * single firmware-advertised non-VRR timing, already matched above.
	 */
	if (dcp_has_panel(dcp) && dcp->main_display &&
	    dcp->nr_modes == 1 && !mode->vrr) {
		dcp->valid_mode = true;
		return 0;
	}

#ifdef DCP_FW_T8142
	/* Only the advertised fixed internal timing is qualified. In particular,
	 * A464 is a wake contract, not the old digital-output mode method. */
	return -EOPNOTSUPP;
#endif

	modeset_cookie = kzalloc(sizeof(*modeset_cookie), GFP_KERNEL);
	if (!modeset_cookie)
		return -ENOMEM;
	cookie = &modeset_cookie->wait;
	modeset_cookie->actual = dcp->mode;
	/* Use the range published by this firmware, not an EDID or ADT guess.
	 * T8132 panels keep their qualified fixed-rate mode sequence. */
	if (!dcp_is_t8132(dcp) && dcp_has_panel(dcp) && dcp->main_display &&
	    dcp->refresh_intervals.minimum &&
	    dcp->refresh_intervals.maximum > dcp->refresh_intervals.minimum) {
		modeset_cookie->set_adaptive_sync = true;
		if (mode->vrr)
			modeset_cookie->adaptive_sync_rate =
				DIV_ROUND_CLOSEST_ULL(24000000ULL << 16,
						      dcp->refresh_intervals.maximum);
	}

#else
	cookie = kzalloc(sizeof(*cookie), GFP_KERNEL);
#endif
	if (!cookie) {
		return -ENOMEM;
	}

	init_completion(&cookie->done);
	kref_init(&cookie->refcount);
	/* increase refcount to ensure the receiver has a reference */
	kref_get(&cookie->refcount);

	dcp->during_modeset = true;

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	if (dcp->fw_compat == DCP_FIRMWARE_V_26_6_T8140) {
		u32 handle = dcp->main_display ? 0 : 2;

		dcp_set_display_device(dcp, false, &handle,
				       dcp_modeset_neo_selected, cookie);
#ifdef DCP_FW_T8140
		ret = wait_for_completion_timeout(&cookie->done, msecs_to_jiffies(1000));
		if (!ret || modeset_cookie->result) {
			dev_err(dcp->dev, "mode pipe preparation failed: status=%u\n",
				modeset_cookie->result);
			ret = ret ? -EIO : -ETIMEDOUT;
			goto neo_prepare_failed;
		}
		/* Before the first timing, firmware swallows swaps and emits no
		 * D590. Quiesce only an acknowledged, already active mode. */
		if (dcp->valid_mode) {
			ret = dcp_modeset_neo_blank(dcp);
			if (ret)
				goto neo_prepare_failed;
		}
		reinit_completion(&cookie->done);
		kref_get(&cookie->refcount);
		dcp_set_digital_out_mode(dcp, false, &modeset_cookie->actual,
					 complete_set_digital_out_mode, cookie);
#endif
	} else if (!dcp->valid_mode && mode->bootstrap.score >= 0) {
		modeset_cookie->bootstrap =
			(struct dcp_set_digital_out_mode_req) {
				.color_mode_id = mode->bootstrap.id,
				.timing_mode_id = mode->timing_mode_id,
			};
		dev_info(dcp->dev,
			 "bootstrapping generic pipe (color:%u timing:%u)\n",
			 modeset_cookie->bootstrap.color_mode_id,
			 modeset_cookie->bootstrap.timing_mode_id);
		dcp_get_mode_info(dcp, &modeset_cookie->bootstrap,
				  dcp_modeset_after_bootstrap_info,
				  modeset_cookie);
	} else {
		dcp_get_mode_info(dcp, &modeset_cookie->actual,
				  dcp_modeset_after_actual_info,
				  modeset_cookie);
	}
#else
	dcp_set_digital_out_mode(dcp, false, &dcp->mode,
				 complete_set_digital_out_mode, cookie);
#endif

	/*
	 * The DCP firmware has an internal timeout of ~8 seconds for
	 * modesets. Add an extra 500ms to safe side that the modeset
	 * call has returned.
	 */
	ret = wait_for_completion_timeout(&cookie->done,
					  msecs_to_jiffies(8500));
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	if (ret > 0 && modeset_cookie->result) {
		dev_err(dcp->dev, "set_digital_out_mode returned 0x%08x\n",
			modeset_cookie->result);
		ret = -EIO;
	}
	if (ret <= 0) {
		dcp->valid_mode = false;
		dcp->vrr_active = false;
	} else {
		dcp->vrr_active = modeset_cookie->set_adaptive_sync &&
				  modeset_cookie->adaptive_sync_rate;
	}
#endif

	kref_put(&cookie->refcount, release_wait_cookie);
	dcp->during_modeset = false;
	dev_info(dcp->dev, "set_digital_out_mode finished:%d\n", ret);

	if (ret == 0) {
		dev_info(dcp->dev, "set_digital_out_mode timed out\n");
		return -EIO;
	} else if (ret < 0) {
		dev_info(dcp->dev,
			 "set_digital_out_mode failed:%d\n", ret);
		return -EIO;

	} else if (ret > 0) {
		dev_dbg(dcp->dev,
			"set_digital_out_mode finished with %d to spare\n",
			jiffies_to_msecs(ret));
	}
	dcp->valid_mode = true;
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	WRITE_ONCE(dcp->last_fw_present_ticks, 0);
	/* Firmware timing reconfiguration can reset its backlight state. */
	if (dcp_has_panel(dcp))
		dcp->brightness.update = true;
#endif

	return 0;
#ifdef DCP_FW_T8140
neo_prepare_failed:
	dcp->during_modeset = false;
	dcp->valid_mode = false;
	kref_put(&cookie->refcount, release_wait_cookie);
	return ret;
#endif
}

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
static u64 dcp_fixed_presentation_deadline(struct apple_dcp *dcp, u64 ready)
{
	u64 last = READ_ONCE(dcp->last_fw_present_ticks);
	u64 period = dcp->refresh_intervals.minimum;
	u64 lead = dcp->refresh_intervals.step;
	u64 count;

	/* Establish a fresh phase on the first frame or after an idle gap.
	 * DCP may have changed its internal repetition cadence while idle.
	 */
	if (!last || !period || last > ready ||
	    ready - last > dcp->refresh_intervals.maximum)
		return ready;

	count = max_t(u64, 1, DIV_ROUND_UP_ULL(ready + lead - last, period));
	/* Leave 1/1000 of a frame before the boundary to tolerate rounding
	 * between the firmware's scheduling clock and its nominal interval.
	 */
	return last + count * period - max_t(u64, 1, period / 1000);
}
#endif

void DCP_FW_NAME(iomfb_flush)(struct apple_dcp *dcp, struct drm_crtc *crtc, struct drm_atomic_commit *commit)
{
	struct drm_plane *plane;
	struct drm_plane_state *new_state, *old_state;
	struct drm_crtc_state *crtc_state;
	struct DCP_FW_NAME(dcp_swap_submit_req) *req = &DCP_FW_UNION(dcp->swap);
	int plane_idx, l;
	int has_surface = 0;
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	bool hdr = dcp->hdr_active;
#endif

	crtc_state = drm_atomic_get_new_crtc_state(commit, crtc);
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	new_state = drm_atomic_get_new_plane_state(commit, crtc->primary);
	if (new_state)
		hdr = crtc_state->active && new_state->visible &&
		      to_apple_plane_state(new_state)->hdr;
	if (dcp_has_panel(dcp) && hdr != dcp->hdr_active)
		dcp->brightness.update = true;
#endif

	/* Reset all surfaces to defaults */
	memset(req, 0, sizeof(*req));
	for (l = 0; l < SWAP_SURFACES; l++)
		req->surf_null[l] = true;
#if DCP_FW_VER >= DCP_FW_VERSION(13, 2, 0)
#ifndef DCP_FW_T8140
	for (l = 0; l < ARRAY_SIZE(req->surf2_null); l++)
		req->surf2_null[l] = true;
#endif
	req->unkU32Ptr_null = true;
	req->unkU32out_null = true;
#endif
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	req->swap.presents_surface = 1;
	req->swap.has_completion = 1;
#endif

	/*
	 * Clear all surfaces on startup. The boot framebuffer in surface 0
	 * sticks around.
	 */
	if (!dcp->surfaces_cleared) {
		req->swap.swap_enabled = IOMFB_SET_BACKGROUND | 0x7;
		req->swap.bg_color = 0xFF000000;
		dcp->surfaces_cleared = true;
	}

	for_each_oldnew_plane_in_state(commit, plane, old_state, new_state, plane_idx) {
		struct apple_plane_state *apple_state = to_apple_plane_state(new_state);
		struct apple_plane *apl_plane = to_apple_plane(plane);

		/* skip planes not for this crtc */
		if (old_state->crtc != crtc && new_state->crtc != crtc)
			continue;

		l = apl_plane->iomfb_surf;
		req->swap.swap_enabled |= BIT(l);

		if (old_state->fb && new_state->fb != old_state->fb) {
			/*
			 * Race condition between a framebuffer unbind getting
			 * swapped out and GEM unreferencing a framebuffer. If
			 * we lose the race, the display gets IOVA faults and
			 * the DCP crashes. We need to extend the lifetime of
			 * the drm_framebuffer (and hence the GEM object) until
			 * after we get a swap complete for the swap unbinding
			 * it.
			 */
			struct dcp_fb_reference *entry =
				kzalloc(sizeof(*entry), GFP_KERNEL);
			if (entry) {
				entry->fb = old_state->fb;
				entry->swap_id = dcp->last_swap_id;
				list_add_tail(&entry->head,
					      &dcp->swapped_out_fbs);
			}
			drm_framebuffer_get(old_state->fb);
		}

		if (!new_state->fb || !new_state->visible)
			continue;

		req->surf_null[l] = false;
		has_surface = 1;
		req->swap.src_rect[l] = apple_state->src_rect;
		req->swap.dst_rect[l] = apple_state->dst_rect;

		if (apl_plane->modern)
			req->swap.surf_ids[apl_plane->iomfb_surf] = plane->base.id;

		if (dcp->notch_height > 0)
			req->swap.dst_rect[l].y += dcp->notch_height;

		req->surf_iova[l] = apple_state->iova;
		req->surf[l].base = apple_state->surf;

		if (dcp->connector_type == DRM_MODE_CONNECTOR_eDP &&
		    req->surf[l].base.colorspace == DCP_COLORSPACE_BG_SRGB)
			req->surf[l].base.colorspace = DCP_COLORSPACE_NATIVE;
	}

	if (!has_surface && !crtc_state->color_mgmt_changed) {
		if (crtc_state->enable && crtc_state->active &&
		    !crtc_state->planes_changed) {
			schedule_work(&dcp->vblank_wq);
			return;
		}

		/* Set black background */
		req->swap.swap_enabled |= IOMFB_SET_BACKGROUND;
		req->swap.bg_color = 0xFF000000;
		req->clear = 1;
	}

	if (has_surface && dcp->use_timestamps) {
		/*
		 * Fake timstamps to get 120hz refresh rate. It looks
		 * like the actual value does not matter, as long  as it is non zero.
		 */
		req->swap.ts1 = 120;
		req->swap.ts2 = 120;
		req->swap.ts3 = 120;
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
		if (dcp->vrr_active) {
			u64 ready = dcp_read_firmware_time();

			/* Native timestamp IDs 1,2,5,7 occupy offsets 0,8,0x20,0x30.
			 * The frame is ready now; firmware enforces the panel interval.
			 */
			req->swap.flags1 = BIT_ULL(26);
			req->swap.flags2 = BIT_ULL(2);
			req->swap.ts1 = dcp_vrr_requested(dcp, crtc_state) ? ready :
				dcp_fixed_presentation_deadline(dcp, ready);
			req->swap.ts2 = ready;
			req->swap.ts64_unk = ready;
			req->swap.ts3 = ready;
		}
#endif
	}

	/* These fields should be set together */
	req->swap.swap_completed = req->swap.swap_enabled;

	/* update brightness if changed */
	if (dcp_has_panel(dcp) && dcp->brightness.update) {
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
		/* Restore the requested level, not transient firmware telemetry.
		 * T8132 keeps sending its tracked level. */
		int brightness = dcp->brightness.bl_dev && !dcp_is_t8132(dcp) ?
			backlight_get_brightness(dcp->brightness.bl_dev) :
			dcp->brightness.nits;

		if (apple_color_panel_hdr_supported(to_platform_device(dcp->dev)))
			dcp_swap_set_hdr_brightness(&req->swap, brightness,
						    dcp->brightness.maximum, hdr);
		else
			dcp_swap_set_brightness(&req->swap, brightness,
						dcp->brightness.maximum);
		dcp->hdr_active = hdr;
		dcp->brightness.initialized = true;
#else
#if DCP_FW_VER >= DCP_FW_VERSION(14, 7, 0)
		req->swap.bl_update = 1;
#else
		req->swap.bl_unk = 1;
#endif
		req->swap.bl_value = dcp->brightness.dac;
		req->swap.bl_power = 0x40;
#endif
		dcp->brightness.update = false;
	}

	if (crtc_state->color_mgmt_changed) {
		struct iomfb_set_matrix_req mat = {
			.location = 9,
		};

		if (crtc_state->ctm) {
			struct drm_color_ctm *ctm = (struct drm_color_ctm *)crtc_state->ctm->data;
			memcpy(mat.matrix, ctm->matrix, sizeof(mat.matrix));
		} else {
			mat.matrix[0] = mat.matrix[4] = mat.matrix[8] = 1LLU << 32;
		}

		iomfb_set_matrix(dcp, false, &mat, do_swap, NULL);
	} else
		do_swap(dcp, NULL, NULL);
}

static void res_is_main_display(struct apple_dcp *dcp, void *out, void *cookie)
{
	struct apple_connector *connector;
	int result = *(int *)out;
	dev_info(dcp->dev, "DCP is_main_display: %d\n", result);

	dcp->main_display = result != 0;
#ifdef DCP_FW_T8142
	/* Preserve the boot level within the DT cap. Subsequent powerlog
	 * feedback reports actual output without overwriting user requests. */
	if (!dcp->brightness.initialized && dcp->brightness.actual_nits >= 0)
		dcp->brightness.nits = min_t(u32, dcp->brightness.actual_nits,
					    dcp->brightness.maximum);
#endif

	connector = dcp->connector;
	if (connector) {
		connector->connected = dcp->nr_modes > 0;
		schedule_work(&connector->hotplug_wq);
	}

	dcp->active = true;
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	/* 26.6 no longer publishes the legacy initial-nits property (D300/15).
	 * Start with the requested value zero; userspace sets its desired nits.
	 */
	if (dcp_has_panel(dcp) && dcp->brightness.maximum > 0)
		schedule_work(&dcp->bl_register_wq);
#endif
	complete(&dcp->start_done);
}

static void init_3(struct apple_dcp *dcp, void *out, void *cookie)
{
	dcp_is_main_display(dcp, false, res_is_main_display, NULL);
}

#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0) && !defined(DCP_FW_T8142)
static void init_notifications_done(struct apple_dcp *dcp, void *out, void *cookie)
{
#ifdef DCP_FW_T8140
	/*
	 * Native Neo opens the first panel client in the initial A414/A478
	 * power-on sequence. Do not open an extra client during registration.
	 */
	if (dcp_has_panel(dcp)) {
		init_3(dcp, out, cookie);
		return;
	}
#endif
	dcp_first_client_open(dcp, false, init_3, NULL);
}
#endif

static void init_2(struct apple_dcp *dcp, void *out, void *cookie)
{
#ifdef DCP_FW_T8142
	/* This version has already opened its client before the boot sequence. */
	init_3(dcp, out, cookie);
#else
#if DCP_FW_VER >= DCP_FW_VERSION(26, 6, 0)
	static const struct dcp_method_entry call = {
		.name = "dcpep_update_notify_clients",
#ifdef DCP_FW_T8140
		.tag = { 'A', '0', '3', '1' },
#else
		.tag = { 'A', '0', '3', '5' },
#endif
	};
	/* Native 26.6 registration, including presentation timing reports. */
	static const u32 notifications[27] = {
		[6] = 1, [7] = 1, [8] = 1, [10] = 1, [11] = 1,
		[12] = 1, [25] = 1, [26] = 1,
	};

	static_assert(sizeof(notifications) == 108);
	if (dcp_has_panel(dcp) &&
#ifdef DCP_FW_T8140
	    true /* Native Neo registers notifications for its fixed panel. */
#else
	    !dcp_is_t8132(dcp) && dcp->refresh_intervals.minimum &&
	    dcp->refresh_intervals.maximum > dcp->refresh_intervals.minimum
#endif
	) {
#ifdef DCP_FW_T8140
		dev_info(
			dcp->dev,
			"private Neo A031 display notifications registration\n");
#endif
		dcp_push(dcp, false, &call, sizeof(notifications), 0,
			 (void *)notifications, init_notifications_done, NULL);
		return;
	}
#endif
	dcp_first_client_open(dcp, false, init_3, NULL);
#endif
}

static void init_1(struct apple_dcp *dcp, void *out, void *cookie)
{
	u32 val = 0;
	dcp_enable_disable_video_power_savings(dcp, false, &val, init_2, NULL);
}

static void dcp_started(struct apple_dcp *dcp, void *data, void *cookie)
{
	struct iomfb_get_color_remap_mode_req color_remap =
		(struct iomfb_get_color_remap_mode_req){
			.mode = 6,
		};

	dev_info(dcp->dev, "DCP booted\n");

	iomfb_get_color_remap_mode(dcp, false, &color_remap, init_1, cookie);
}

void DCP_FW_NAME(iomfb_shutdown)(struct apple_dcp *dcp)
{
	dcp_power_state_req_t req =
		dcp_power_state_req(0, DCP_POWER_TRANSITION_SHUTDOWN);

	dcp_set_power_state(dcp, false, &req, NULL, NULL);
}
