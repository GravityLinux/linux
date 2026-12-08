/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Copyright (c) The Gravity Linux Contributors */

#ifndef __APPLE_DCP_RS_FFI_H__
#define __APPLE_DCP_RS_FFI_H__

#include <linux/types.h>

enum dcp_rs_chip_profile {
	DCP_RS_CHIP_UNKNOWN = 0,
	DCP_RS_CHIP_M1_V12_3 = 1,
	DCP_RS_CHIP_M1_V13_5 = 2,
	DCP_RS_CHIP_M1_V14_7 = 3,
	DCP_RS_CHIP_M4 = 4,
	DCP_RS_CHIP_M4_MAX = 5,
	DCP_RS_CHIP_A18_PRO = 6,
	DCP_RS_CHIP_M5 = 7,
};

enum dcp_rs_backlight_model {
	DCP_RS_BL_LEGACY_DAC = 0,
	DCP_RS_BL_BINARY64_NITS = 1,
	DCP_RS_BL_LINEAR_NITS_WITH_PLANES = 2,
};

enum dcp_rs_audio_link_model {
	DCP_RS_AUDIO_STATELESS = 0,
	DCP_RS_AUDIO_RETAINED_PRE_DMA = 1,
};

struct dcp_rs_validated_pkt {
	s32 cb_tag;
	u32 in_offset;
	u32 in_len;
	u32 out_offset;
	u32 out_len;
	u16 next_region_offset;
};

struct dcp_rs_phys_range {
	u64 start;
	u64 end;
};

struct dcp_rs_audio_cmds {
	u32 open;
	u32 close;
	u32 prepare;
	u32 unprepare;
	u32 start_link;
	u32 stop_link;
	u32 get_elements;
	u32 get_product_attrs;
};

/* Layout-identical to `crate::iomfb_host::HostState`. */
struct dcp_rs_host_state {
	u32 index;
	u32 connector_type;
	u32 notch_height;
	u32 nr_modes;
	s32 brightness_nits;
	s32 brightness_actual_nits;
	u32 brightness_dac;
	u32 brightness_max;
	s32 brightness_scale;
	s32 brightness_requested_bl_dev;
	u64 refresh_min;
	u64 refresh_max;
	u64 refresh_step;
	u64 last_fw_present_ticks;
	bool has_panel;
	bool has_mini_led;
	bool is_t8132;
	bool main_display;
	bool valid_mode;
	bool vrr_active;
	bool during_modeset;
	bool use_timestamps;
	bool brightness_update;
	bool brightness_initialized;
	bool brightness_has_bl_dev;
	bool retirement_retained_display;
	bool retirement_logically_off;
	bool crc_enabled;
	bool disable_rt_bandwidth;
	bool connector_connected;
};

/* Layout-identical to `crate::iomfb_host::HostBwInfo`. */
struct dcp_rs_host_bw_info {
	bool disabled;
	bool has_scratch;
	bool has_doorbell;
	u64 scratch_addr;
	u64 doorbell_addr;
	u32 doorbell_bit;
};

/* Layout-identical to `crate::iomfb_host::FlushPlaneSnap`. */
struct dcp_rs_flush_plane_snap {
	bool present;
	bool visible;
	bool modern;
	u8 surf_idx;
	u32 plane_id;
	u32 src_x;
	u32 src_y;
	u32 src_w;
	u32 src_h;
	u32 dst_x;
	u32 dst_y;
	u32 dst_w;
	u32 dst_h;
	u64 iova;
	u8 raw_surface[509];
};

/* Layout-identical to `crate::iomfb_host::FlushSnapshot`. */
struct dcp_rs_flush_snapshot {
	struct dcp_rs_flush_plane_snap planes[4];
	bool color_mgmt_changed;
	bool has_ctm;
	u64 ctm_matrix[9];
	bool crtc_enable;
	bool crtc_active;
	bool planes_changed;
	bool vrr_requested;
};

/* Layout-identical to `crate::iomfb_host::ModesetSnap`. */
struct dcp_rs_modeset_snap {
	u32 color_mode_id;
	u32 timing_mode_id;
	u32 bootstrap_color_mode_id;
	bool has_bootstrap;
	bool mode_vrr;
};

struct afk_fragment_state;

/* Rust core policy, validator, and transport entry points */
bool dcp_rs_is_soc_compat(const char *compat);
u32 dcp_rs_select_chip(const char *compat, const char *fw_ver,
		       const char *fw_compat);
u32 dcp_rs_backlight_model(u32 chip);
u32 dcp_rs_backlight_calc_dac(int nits);
u64 dcp_rs_nits_to_binary64(u32 nits);
u32 dcp_rs_audio_link_model(u32 chip);
bool dcp_rs_audio_cmds(u32 chip, struct dcp_rs_audio_cmds *out);
bool dcp_rs_supports_l10r(u32 chip);
bool dcp_rs_is_v26_6_plus(u32 chip);
u64 dcp_rs_client_token(u32 instance_index);
bool dcp_rs_iomfb_preserves_out(u32 chip, u16 tag);
bool dcp_rs_iomfb_ack_uses_saved_output(u32 chip);
int dcp_rs_iomfb_validate_rx(const void *shmem, u32 ctx_raw, u16 offset,
			     u32 length, struct dcp_rs_validated_pkt *out);
bool dcp_rs_parse_refresh_intervals(const u8 *data, size_t len, u64 *min_out,
				    u64 *max_out, u64 *step_out);
u64 dcp_rs_fixed_presentation_deadline(u64 minimum, u64 maximum, u64 step,
				       u64 last_ts, u64 ready);
int dcp_rs_validate_phys_range(const struct dcp_rs_phys_range *regs,
			       size_t nr_regs, u64 paddr, u64 raw_size,
			       u64 *aligned_out);
int dcp_rs_handle_set_frame_sync_v26(const void *in_buf, size_t in_len,
				     void *out_buf, size_t out_len);
int dcp_rs_handle_passthrough_dict_v26(const void *in_buf, size_t in_len,
				       void *out_buf, size_t out_len);
bool dcp_rs_validate_neo_provider_prop(const void *in_buf, size_t in_len,
				       u32 *cap_out);
int dcp_rs_neo_scanout_clock(u8 enable);
int dcp_rs_parse_neo_drive(u32 idx, const void *data, size_t data_len,
			   u32 *lanes_out, u32 *entries_out);
int dcp_rs_afk_validate_ring(size_t total_buf_size, size_t base,
			     size_t region_size, u32 hdr_bufsz,
			     size_t *block_size_out);
int dcp_rs_afk_fragment_accept(struct afk_fragment_state *state, u16 intf_id,
			       u8 seq, u32 total, u32 size);
int dcp_rs_second_host_encode_queue(bool is_rx, u64 dva, u64 vm_base,
				    u64 *word_out);
u16 dcp_rs_dptx_release_group(u32 chip);

/* Rust IOMFB engine entry points */
void *dcp_rs_iomfb_create(void *host, u32 chip_raw, void *shmem);
void dcp_rs_iomfb_destroy(void *ptr);
void dcp_rs_iomfb_recv_msg(void *ptr, u64 msg);
int dcp_rs_iomfb_poweron(void *ptr);
int dcp_rs_iomfb_poweroff(void *ptr);
void dcp_rs_iomfb_sleep(void *ptr);
int dcp_rs_iomfb_modeset(void *ptr, const struct dcp_rs_modeset_snap *snap);
void dcp_rs_iomfb_flush(void *ptr, const struct dcp_rs_flush_snapshot *snap);
int dcp_rs_iomfb_retained_display_off(void *ptr, bool prepare_display,
				      u32 settle_ms);
int dcp_rs_iomfb_panel_prepare_idle(void *ptr);
void dcp_rs_iomfb_shutdown(void *ptr);
bool dcp_rs_iomfb_is_idle(void *ptr);
bool dcp_rs_iomfb_cmd_busy(void *ptr);

/* C host-ops implemented by `iomfb.c` and invoked by Rust `iomfb_engine` */
void dcp_host_send_rtkit(void *dcp, u64 message);
void dcp_host_dma_rmb(void);
void dcp_host_dma_wmb(void);
void dcp_host_get_state(void *dcp, struct dcp_rs_host_state *out);
void dcp_host_get_bw_info(void *dcp, struct dcp_rs_host_bw_info *out);
u64 dcp_host_get_clk_rate(void *dcp);
u64 dcp_host_get_time_ms(void);
u64 dcp_host_read_fw_time(void);
void dcp_host_msleep(u32 ms);
void *dcp_host_wait_new(void);
void dcp_host_wait_get(void *cookie);
void dcp_host_wait_put(void *cookie);
void dcp_host_wait_complete(void *cookie, int err, u32 val);
int dcp_host_wait_timeout(void *cookie, u32 timeout_ms, u32 *val_out);
u64 dcp_host_swap_ack_seq(void *dcp);
void dcp_host_swap_ack_publish(void *dcp, u32 swap_id);
bool dcp_host_swap_ack_wait(void *dcp, u64 prev_seq, u32 swap_id, u32 timeout_ms);
void dcp_host_alloc_buffer(void *dcp, u64 size, u64 *dva_out, u64 *dva_size_out,
			   u32 *id_out);
u8 dcp_host_release_mem_desc(void *dcp, u32 id);
u32 dcp_host_map_piodma(void *dcp, u64 buf_id, u64 *dva_out);
void dcp_host_unmap_piodma(void *dcp, u64 buf_id, u64 dva);
void dcp_host_map_physical(void *dcp, u64 paddr, u64 size, u64 *dva_out,
			   u64 *dva_size_out, u32 *id_out);
u32 dcp_host_map_reg(void *dcp, u32 index, bool direct_pa, bool need_dva,
		     u64 *dva_out, u64 *addr_out, u64 *len_out);
u32 dcp_host_read_provider_prop(void *dcp, const char *key, u8 *out_buf, u32 cap);
u8 dcp_host_prop_start(void *dcp, u32 len);
u8 dcp_host_prop_chunk(void *dcp, const u8 *data, u32 offset, u32 len);
u8 dcp_host_prop_end(void *dcp, const char *key);
bool dcp_host_get_panel_dims(void *dcp, u32 *w_out, u32 *h_out);
u32 dcp_host_primary_plane_id(void *dcp);
void dcp_host_set_refresh_intervals(void *dcp, u64 min_iv, u64 max_iv, u64 step);
void dcp_host_set_brightness_scale(void *dcp, s32 scale);
void dcp_host_publish_nits(void *dcp, u32 raw_prop, bool schedule_register,
			   bool cap_max);
void dcp_host_mark_brightness_update(void *dcp, bool schedule_wq);
void dcp_host_clear_brightness_update(void *dcp, bool mark_initialized);
void dcp_host_on_started(void *dcp, bool main_display, bool init_m5_brightness,
			 bool schedule_bl_v26);
void dcp_host_on_hotplug(void *dcp, u64 connected);
void dcp_host_on_swap_complete(void *dcp, u32 swap_id, bool is_v26_6,
			       u8 opaque0, u64 opaque_ts, const u64 *timestamps,
			       bool check_neo_blank);
void dcp_host_on_swap_submitted(void *dcp, u32 ret_status, bool is_clear);
void dcp_host_schedule_vblank(void *dcp);
void dcp_host_crtc_vblank(void *dcp);
void dcp_host_set_crashed(void *dcp);
void dcp_host_set_mode_flags(void *dcp, s32 during_modeset, s32 valid_mode,
			     s32 vrr_active, bool clear_present_ticks,
			     s32 use_timestamps);
void dcp_host_set_modeset_blank(void *dcp, u32 swap_id, bool valid);
void dcp_host_trace_push(void *dcp, const char *tag, const char *name, u32 ctx,
			 u16 offset, u8 depth);
void dcp_host_trace_cb(void *dcp, int tag, const char *name);
void dcp_host_trace_swap_submit(void *dcp, u32 swap_id);
void dcp_host_trace_swap_intent(void *dcp, u32 swap_id, u32 w, u32 h);
void dcp_host_trace_abort_swap(void *dcp, u32 swap_id);
void dcp_host_log_rpc_err(void *dcp, u32 kind, u32 ctx, s32 tag, u32 a, u32 b);

#endif /* __APPLE_DCP_RS_FFI_H__ */
