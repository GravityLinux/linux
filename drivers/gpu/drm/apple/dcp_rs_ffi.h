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

struct afk_fragment_state;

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

#endif /* __APPLE_DCP_RS_FFI_H__ */
