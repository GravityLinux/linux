// SPDX-License-Identifier: GPL-2.0-only OR MIT
/*
 * Copyright 2021 Alyssa Rosenzweig
 * Copyright The Asahi Linux Contributors
 * Copyright (c) The Gravity Linux Contributors
 *
 * Thin C host-operations shim and DRM/KMS bridge for the Rust IOMFB engine.
 * All per-chip protocol framing, RPC dispatch tables, swap encoding, and
 * power/modeset state machines live in `iomfb_engine.rs` and `iomfb_tables.rs`.
 */

#include <linux/align.h>
#include <linux/backlight.h>
#include <linux/bitfield.h>
#include <linux/bitmap.h>
#include <linux/clk.h>
#include <linux/completion.h>
#include <linux/delay.h>
#include <linux/dma-mapping.h>
#include <linux/iommu.h>
#include <linux/kref.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/slab.h>
#include <linux/soc/apple/rtkit.h>
#include <linux/unaligned.h>

#include <drm/drm_atomic.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_drv.h>
#include <drm/drm_modeset_lock.h>
#include <drm/drm_edid.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_modes.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_vblank.h>

#include "dcp.h"
#include "dcp-internal.h"
#include "dcp_rs_ffi.h"
#include "iomfb.h"
#include "parser.h"
#include "plane.h"
#include "retirement.h"
#include "trace.h"


static_assert(sizeof(struct dcp_rs_host_state) == 88);
static_assert(sizeof(struct dcp_rs_host_bw_info) == 32);
static_assert(sizeof(struct dcp_rs_flush_plane_snap) == 560);
static_assert(sizeof(struct dcp_rs_flush_snapshot) == 2328);
static_assert(sizeof(struct dcp_rs_modeset_snap) == 16);

#define REG_DOORBELL_BIT(idx) (2 + (idx))

/* Wait for retained display-off settle before A500 on 26.6+ retirement. */
static unsigned int retire_display_off_settle_ms = 500;
module_param(retire_display_off_settle_ms, uint, 0644);
MODULE_PARM_DESC(retire_display_off_settle_ms,
		 "Delay (ms) between display-off and A500 during retirement");

static inline u64 dcpep_set_shmem(u64 dart_va)
{
	return FIELD_PREP(IOMFB_MESSAGE_TYPE, IOMFB_MESSAGE_TYPE_SET_SHMEM) |
		FIELD_PREP(IOMFB_SHMEM_FLAG, IOMFB_SHMEM_FLAG_VALUE) |
		FIELD_PREP(IOMFB_SHMEM_DVA, dart_va);
}

/* ---- Refcounted completion cookies for async Rust continuations ---- */

struct dcp_rs_wait {
	struct kref refcount;
	struct completion done;
	int err;
	u32 val;
};

static void dcp_rs_wait_release(struct kref *ref)
{
	kfree(container_of(ref, struct dcp_rs_wait, refcount));
}

void *dcp_host_wait_new(void)
{
	struct dcp_rs_wait *w = kzalloc(sizeof(*w), GFP_KERNEL);

	if (!w)
		return NULL;
	kref_init(&w->refcount);
	init_completion(&w->done);
	return w;
}

void dcp_host_wait_get(void *cookie)
{
	struct dcp_rs_wait *w = cookie;

	if (w)
		kref_get(&w->refcount);
}

void dcp_host_wait_put(void *cookie)
{
	struct dcp_rs_wait *w = cookie;

	if (w)
		kref_put(&w->refcount, dcp_rs_wait_release);
}

void dcp_host_wait_complete(void *cookie, int err, u32 val)
{
	struct dcp_rs_wait *w = cookie;

	if (!w)
		return;
	w->err = err;
	w->val = val;
	complete(&w->done);
}

int dcp_host_wait_timeout(void *cookie, u32 timeout_ms, u32 *val_out)
{
	struct dcp_rs_wait *w = cookie;
	unsigned long rem;

	if (!w)
		return -EINVAL;
	rem = wait_for_completion_timeout(&w->done, msecs_to_jiffies(timeout_ms));
	if (rem == 0)
		return -ETIMEDOUT;
	if (val_out)
		*val_out = w->val;
	if (w->err)
		return w->err;
	return 0;
}

/* ---- Transport & ordering hooks ---- */

void dcp_host_send_rtkit(void *dcp_ptr, u64 message)
{
	struct apple_dcp *dcp = dcp_ptr;

	dcp_send_message(dcp, IOMFB_ENDPOINT, message);
}

void dcp_host_dma_rmb(void)
{
	dma_rmb();
}

void dcp_host_dma_wmb(void)
{
	dma_wmb();
}

/* ---- Host state / clock / timer queries ---- */

void dcp_host_get_state(void *dcp_ptr, struct dcp_rs_host_state *out)
{
	struct apple_dcp *dcp = dcp_ptr;

	memset(out, 0, sizeof(*out));
	out->index = dcp->index;
	out->connector_type = dcp->connector_type;
	out->notch_height = dcp->notch_height;
	out->nr_modes = dcp->nr_modes;
	out->brightness_nits = dcp->brightness.nits;
	out->brightness_actual_nits = dcp->brightness.actual_nits;
	out->brightness_dac = dcp->brightness.dac;
	out->brightness_max = dcp->brightness.maximum;
	out->brightness_scale = dcp->brightness.scale ? dcp->brightness.scale : 1;
	out->brightness_has_bl_dev = dcp->brightness.bl_dev != NULL;
	if (dcp->brightness.bl_dev)
		out->brightness_requested_bl_dev =
			backlight_get_brightness(dcp->brightness.bl_dev);
	out->refresh_min = dcp->refresh_intervals.minimum;
	out->refresh_max = dcp->refresh_intervals.maximum;
	out->refresh_step = dcp->refresh_intervals.step;
	out->last_fw_present_ticks = READ_ONCE(dcp->last_fw_present_ticks);
	out->has_panel = dcp_has_panel(dcp);
	out->has_mini_led = dcp->panel.has_mini_led;
	out->is_t8132 = dcp_is_t8132(dcp);
	out->main_display = dcp->main_display;
	out->valid_mode = dcp->valid_mode;
	out->vrr_active = dcp->vrr_active;
	out->during_modeset = dcp->during_modeset;
	out->use_timestamps = dcp->use_timestamps;
	out->brightness_update = dcp->brightness.update;
	out->brightness_initialized = dcp->brightness.initialized;
	out->retirement_retained_display = dcp_retirement_retained_display(dcp);
	out->retirement_logically_off = dcp_retirement_logically_off(dcp);
	out->crc_enabled = dcp->crc_enabled;
	out->disable_rt_bandwidth = dcp_disable_rt_bandwidth;
	out->connector_connected = dcp->connector && dcp->connector->connected;
}

void dcp_host_get_bw_info(void *dcp_ptr, struct dcp_rs_host_bw_info *out)
{
	struct apple_dcp *dcp = dcp_ptr;

	memset(out, 0, sizeof(*out));
	out->disabled = dcp_disable_rt_bandwidth;
	if (!dcp_disable_rt_bandwidth && dcp->disp_bw_scratch_index) {
		u32 index = dcp->disp_bw_scratch_index;

		out->has_scratch = true;
		out->scratch_addr = dcp->disp_registers[index]->start +
				    dcp->disp_bw_scratch_offset;
	}
	if (!dcp_disable_rt_bandwidth && dcp->disp_bw_doorbell_index) {
		u32 index = dcp->disp_bw_doorbell_index;

		out->has_doorbell = true;
		out->doorbell_addr = dcp->disp_registers[index]->start;
		out->doorbell_bit = REG_DOORBELL_BIT(dcp->index);
	}
}

u64 dcp_host_get_clk_rate(void *dcp_ptr)
{
	struct apple_dcp *dcp = dcp_ptr;

	return clk_get_rate(dcp->clk);
}

u64 dcp_host_get_time_ms(void)
{
	return ktime_to_ms(ktime_get_real());
}

u64 dcp_host_read_fw_time(void)
{
	return dcp_read_firmware_time();
}

void dcp_host_msleep(u32 ms)
{
	if (ms)
		msleep(ms);
}

/* ---- A18 Pro swap-ack synchronization ---- */

u64 dcp_host_swap_ack_seq(void *dcp_ptr)
{
	struct apple_dcp *dcp = dcp_ptr;

	return smp_load_acquire(&dcp->swap_ack_sequence);
}

void dcp_host_swap_ack_publish(void *dcp_ptr, u32 swap_id)
{
	struct apple_dcp *dcp = dcp_ptr;

	WRITE_ONCE(dcp->swap_acked_id, swap_id);
	smp_store_release(&dcp->swap_ack_sequence, dcp->swap_ack_sequence + 1);
	wake_up_all(&dcp->swap_ack_wait);
}

bool dcp_host_swap_ack_wait(void *dcp_ptr, u64 prev_seq, u32 swap_id,
			    u32 timeout_ms)
{
	struct apple_dcp *dcp = dcp_ptr;
	long ret;

	ret = wait_event_timeout(
		dcp->swap_ack_wait,
		smp_load_acquire(&dcp->swap_ack_sequence) != prev_seq &&
			READ_ONCE(dcp->swap_acked_id) == swap_id,
		msecs_to_jiffies(timeout_ms));
	return ret > 0;
}

/* ---- DMA / IOMMU / PIODMA / register mapping host ops ---- */

void dcp_host_alloc_buffer(void *dcp_ptr, u64 size, u64 *dva_out,
			   u64 *dva_size_out, u32 *id_out)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct dcp_mem_descriptor *memdesc;
	size_t aligned_4k, aligned_16k;
	u32 id;

	*dva_out = 0;
	*dva_size_out = 0;
	*id_out = 0;

	aligned_4k = ALIGN(size, 4096);
	id = find_first_zero_bit(dcp->memdesc_map, DCP_MAX_MAPPINGS);
	if (id >= DCP_MAX_MAPPINGS) {
		dev_warn(dcp->dev, "DCP overflowed mapping table, ignoring\n");
		return;
	}
	set_bit(id, dcp->memdesc_map);
	memdesc = &dcp->memdesc[id];
	memdesc->size = aligned_4k;

	aligned_16k = ALIGN(aligned_4k, SZ_16K);
	memdesc->buf = dma_alloc_coherent(dcp->dev, aligned_16k, &memdesc->dva,
					  GFP_KERNEL);
	if (!memdesc->buf) {
		clear_bit(id, dcp->memdesc_map);
		memdesc->size = 0;
		return;
	}
	dma_get_sgtable(dcp->dev, &memdesc->map, memdesc->buf, memdesc->dva,
			aligned_16k);

	*dva_out = memdesc->dva;
	*dva_size_out = aligned_4k;
	*id_out = id;
}

u8 dcp_host_release_mem_desc(void *dcp_ptr, u32 id)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct dcp_mem_descriptor *memdesc;
	size_t size;

	if (id >= DCP_MAX_MAPPINGS) {
		dev_warn(dcp->dev,
			 "unmap request for out of range mem_desc_id %u\n", id);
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

u32 dcp_host_map_piodma(void *dcp_ptr, u64 buf_id, u64 *dva_out)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct dcp_mem_descriptor *memdesc;
	ssize_t ret;

	*dva_out = 0;
	if (buf_id >= ARRAY_SIZE(dcp->memdesc))
		goto reject;

	memdesc = &dcp->memdesc[buf_id];
	if (!memdesc->map.sgl)
		goto reject;

	ret = iommu_map_sgtable(dcp->iommu_dom, memdesc->dva, &memdesc->map,
				IOMMU_READ | IOMMU_WRITE);
	if (ret < 0 || ret != ALIGN(memdesc->size, SZ_16K)) {
		dev_err(dcp->dev,
			"iommu_map_sgtable() returned %zd instead of %zu\n",
			ret, memdesc->size);
		goto reject;
	}
	*dva_out = memdesc->dva;
	return 0;

reject:
	dev_err(dcp->dev, "denying map of invalid buffer %llx for piodma\n",
		buf_id);
	return EINVAL;
}

void dcp_host_unmap_piodma(void *dcp_ptr, u64 buf_id, u64 dva)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct dcp_mem_descriptor *memdesc;

	if (buf_id >= ARRAY_SIZE(dcp->memdesc)) {
		dev_warn(dcp->dev, "unmap request for out of range buffer %llu\n",
			 buf_id);
		return;
	}
	memdesc = &dcp->memdesc[buf_id];
	if (!memdesc->buf) {
		dev_warn(dcp->dev,
			 "unmap for non-mapped buffer %llu iova:0x%08llx\n",
			 buf_id, dva);
		return;
	}
	if (memdesc->dva != dva) {
		dev_warn(dcp->dev,
			 "unmap buffer %llu address mismatch memdesc.dva:%llx dva:%llx\n",
			 buf_id, memdesc->dva, dva);
		return;
	}
	iommu_unmap(dcp->iommu_dom, memdesc->dva, ALIGN(memdesc->size, SZ_16K));
}

void dcp_host_map_physical(void *dcp_ptr, u64 paddr, u64 size, u64 *dva_out,
			   u64 *dva_size_out, u32 *id_out)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct dcp_rs_phys_range regs[MAX_DISP_REGISTERS];
	u64 aligned = 0;
	unsigned int i;
	dma_addr_t dva;
	u32 id;

	*dva_out = 0;
	*dva_size_out = 0;
	*id_out = 0;

	for (i = 0; i < dcp->nr_disp_registers && i < MAX_DISP_REGISTERS; ++i) {
		regs[i].start = dcp->disp_registers[i]->start;
		regs[i].end = dcp->disp_registers[i]->end;
	}
	if (dcp_rs_validate_phys_range(regs, i, paddr, size, &aligned)) {
		dev_err(dcp->dev, "refusing to map phys address %llx size %llx\n",
			paddr, size);
		return;
	}

	id = find_first_zero_bit(dcp->memdesc_map, DCP_MAX_MAPPINGS);
	if (id >= DCP_MAX_MAPPINGS) {
		dev_warn(dcp->dev, "DCP overflowed mapping table, ignoring\n");
		return;
	}
	set_bit(id, dcp->memdesc_map);
	dcp->memdesc[id].size = aligned;
	dcp->memdesc[id].reg = paddr;

	dva = dma_map_resource(dcp->dev, paddr, aligned, DMA_BIDIRECTIONAL, 0);
	WARN_ON(dva == DMA_MAPPING_ERROR);

	*dva_out = dva;
	*dva_size_out = aligned;
	*id_out = id;
}

u32 dcp_host_map_reg(void *dcp_ptr, u32 index, bool direct_pa, bool need_dva,
		     u64 *dva_out, u64 *addr_out, u64 *len_out)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct resource *rsrc;
	size_t size;

	*dva_out = 0;
	*addr_out = 0;
	*len_out = 0;

	if (index >= dcp->nr_disp_registers) {
		dev_warn(dcp->dev, "attempted to read invalid reg index %u\n",
			 index);
		return 1;
	}
	rsrc = dcp->disp_registers[index];
	size = resource_size(rsrc);
	*addr_out = rsrc->start;
	*len_out = size;

	if (need_dva) {
		if (direct_pa) {
			*dva_out = rsrc->start;
		} else {
			dma_addr_t dva = dma_map_resource(dcp->dev, rsrc->start,
							  size,
							  DMA_BIDIRECTIONAL, 0);
			WARN_ON(dva == DMA_MAPPING_ERROR);
			*dva_out = dva;
		}
	}
	return 0;
}

/* ---- DT / provider property / chunked OSSerialize dictionary helpers ---- */

u32 dcp_host_read_provider_prop(void *dcp_ptr, const char *key, u8 *out_buf,
				u32 cap)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct device_node *provider;
	const void *value;
	int size = 0;
	u32 copied = 0;

	provider = of_get_child_by_name(dcp->dev->of_node,
					"apple,provider-properties");
	if (!provider)
		return 0;

	value = of_get_property(provider, key, &size);
	if (value && size > 0 && (u32)size <= cap) {
		memcpy(out_buf, value, size);
		copied = size;
	}
	dev_info(dcp->dev,
		 "private provider property %s capacity=%u returned=%u\n",
		 key, cap, copied);
	of_node_put(provider);
	return copied;
}

u8 dcp_host_prop_start(void *dcp_ptr, u32 len)
{
	struct apple_dcp *dcp = dcp_ptr;

	if (dcp->chunks.data != NULL) {
		dev_warn(dcp->dev, "ignoring spurious transfer start\n");
		return 0;
	}
	dcp->chunks.length = len;
	dcp->chunks.data = devm_kzalloc(dcp->dev, len, GFP_KERNEL);
	if (!dcp->chunks.data) {
		dev_warn(dcp->dev, "failed to allocate chunks\n");
		return 0;
	}
	return 1;
}

u8 dcp_host_prop_chunk(void *dcp_ptr, const u8 *data, u32 offset, u32 len)
{
	struct apple_dcp *dcp = dcp_ptr;

	if (!dcp->chunks.data) {
		dev_warn(dcp->dev, "ignoring spurious chunk\n");
		return 0;
	}
	if ((u64)offset + (u64)len > dcp->chunks.length) {
		dev_warn(dcp->dev, "ignoring overflowing chunk\n");
		return 0;
	}
	memcpy(dcp->chunks.data + offset, data, len);
	return 1;
}

u8 dcp_host_prop_end(void *dcp_ptr, const char *key)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct dcp_parse_ctx ctx;
	u8 ok = 1;
	int ret;

	if (!dcp->chunks.data) {
		dev_warn(dcp->dev, "ignoring spurious end\n");
		return 0;
	}

	ret = parse(dcp, dcp->chunks.data, dcp->chunks.length, &ctx);
	if (ret) {
		dev_warn(dcp->dev, "bad header on dcpav props\n");
		ok = 0;
	} else if (!strcmp(key, "TimingElements")) {
		dcp->modes = enumerate_modes(&ctx, &dcp->nr_modes,
					     dcp->width_mm, dcp->height_mm,
					     dcp->notch_height);
		if (IS_ERR(dcp->modes)) {
			dev_warn(dcp->dev, "failed to parse modes\n");
			dcp->modes = NULL;
			dcp->nr_modes = 0;
			ok = 0;
		} else if (dcp->nr_modes == 0) {
			dev_warn(dcp->dev, "TimingElements without valid modes!\n");
		}
	} else if (!strcmp(key, "DisplayAttributes")) {
		ret = parse_display_attributes(&ctx, &dcp->width_mm,
					       &dcp->height_mm);
		if (ret) {
			dev_warn(dcp->dev, "failed to parse display attribs\n");
			ok = 0;
		} else {
			dcp_set_dimensions(dcp);
		}
	}

	/* move chunked data to connector to provide it via debugfs */
	dcp_connector_update_dict(dcp->connector, key, &dcp->chunks);
	dcp->chunks.data = NULL;
	dcp->chunks.length = 0;
	return ok;
}

bool dcp_host_get_panel_dims(void *dcp_ptr, u32 *w_out, u32 *h_out)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct device_node *fb;
	u32 width = 0, height = 0;

	if (dcp->modes && dcp->nr_modes == 1) {
		*w_out = dcp->modes[0].mode.hdisplay;
		*h_out = dcp->modes[0].mode.vdisplay;
		dev_info(dcp->dev,
			 "using the sole firmware-advertised panel timing\n");
		return true;
	}
	fb = of_find_compatible_node(NULL, NULL, "simple-framebuffer");
	if (fb) {
		of_property_read_u32(fb, "width", &width);
		of_property_read_u32(fb, "height", &height);
		of_node_put(fb);
	}
	if (width && height && width <= U16_MAX && height <= U16_MAX) {
		*w_out = width;
		*h_out = height;
		dev_info(dcp->dev,
			 "cold panel dimensions from the boot framebuffer\n");
		return true;
	}
	return false;
}

u32 dcp_host_primary_plane_id(void *dcp_ptr)
{
	struct apple_dcp *dcp = dcp_ptr;

	if (!dcp->crtc || !dcp->crtc->base.primary)
		return 0;
	return dcp->crtc->base.primary->base.id;
}

/* ---- Refresh intervals & backlight state updates ---- */

void dcp_host_set_refresh_intervals(void *dcp_ptr, u64 min_iv, u64 max_iv,
				    u64 step)
{
	struct apple_dcp *dcp = dcp_ptr;

	dcp->refresh_intervals.minimum = min_iv;
	dcp->refresh_intervals.maximum = max_iv;
	dcp->refresh_intervals.step = step;
}

void dcp_host_set_brightness_scale(void *dcp_ptr, s32 scale)
{
	struct apple_dcp *dcp = dcp_ptr;

	dcp->brightness.scale = scale;
}

void dcp_host_publish_nits(void *dcp_ptr, u32 raw_prop, bool schedule_register,
			   bool cap_max)
{
	struct apple_dcp *dcp = dcp_ptr;
	int scale = dcp->brightness.scale ? dcp->brightness.scale : 1;

	if (!dcp_has_panel(dcp))
		return;
	if (cap_max) {
		if (!dcp->brightness.initialized)
			dcp->brightness.nits = min_t(u32, raw_prop / scale,
						     dcp->brightness.maximum);
	} else {
		dcp->brightness.nits = raw_prop / scale;
		if (schedule_register && !dcp->brightness.bl_dev &&
		    dcp->brightness.maximum > 0)
			schedule_work(&dcp->bl_register_wq);
		trace_iomfb_brightness(dcp, raw_prop);
	}
}

void dcp_host_mark_brightness_update(void *dcp_ptr, bool schedule_wq)
{
	struct apple_dcp *dcp = dcp_ptr;

	dcp->brightness.update = true;
	if (schedule_wq)
		schedule_work(&dcp->bl_update_wq);
}

void dcp_host_clear_brightness_update(void *dcp_ptr, bool mark_initialized)
{
	struct apple_dcp *dcp = dcp_ptr;

	if (mark_initialized)
		dcp->brightness.initialized = true;
	dcp->brightness.update = false;
}

/* ---- Boot / hotplug / swap completion / mode-flag callbacks ---- */

void dcp_host_on_started(void *dcp_ptr, bool main_display,
			 bool init_m5_brightness, bool schedule_bl_v26)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct apple_connector *connector;

	dev_info(dcp->dev, "DCP is_main_display: %d\n", main_display ? 1 : 0);
	dcp->main_display = main_display;

	if (init_m5_brightness && !dcp->brightness.initialized &&
	    dcp->brightness.actual_nits >= 0)
		dcp->brightness.nits = min_t(u32, dcp->brightness.actual_nits,
					     dcp->brightness.maximum);

	connector = dcp->connector;
	if (connector) {
		connector->connected = dcp->nr_modes > 0;
		schedule_work(&connector->hotplug_wq);
	}

	dcp->active = true;
	if (schedule_bl_v26 && dcp_has_panel(dcp) && dcp->brightness.maximum > 0)
		schedule_work(&dcp->bl_register_wq);

	complete(&dcp->start_done);
}

void dcp_host_on_hotplug(void *dcp_ptr, u64 connected)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct apple_connector *connector = dcp->connector;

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

	if (!connected) {
		dcp->valid_mode = false;
		schedule_work(&dcp->vblank_wq);
	}

	if (connector && connector->connected != !!connected) {
		connector->connected = !!connected;
		dcp->valid_mode = false;
		schedule_work(&connector->hotplug_wq);
	}
}

void dcp_host_on_swap_complete(void *dcp_ptr, u32 swap_id, bool is_v26_6,
			       u8 opaque0, u64 opaque_ts, const u64 *timestamps,
			       bool check_neo_blank)
{
	struct apple_dcp *dcp = dcp_ptr;
	ktime_t now = ktime_get();

	if (is_v26_6 && timestamps) {
		u64 counter = dcp_read_firmware_time();
		u64 presented = timestamps[2];

		if (presented && presented <= counter &&
		    counter - presented < 24000000 &&
		    presented >= READ_ONCE(dcp->last_fw_present_ticks))
			WRITE_ONCE(dcp->last_fw_present_ticks, presented);

		trace_iomfb_swap_complete(dcp, swap_id);
		trace_iomfb_swap_timing(dcp, swap_id, opaque0, opaque_ts,
					counter, timestamps[0], timestamps[1],
					timestamps[2], timestamps[3],
					timestamps[4]);
	} else {
		trace_iomfb_swap_complete(dcp, swap_id);
	}

	dcp->last_swap_id = swap_id;

	if (check_neo_blank && smp_load_acquire(&dcp->modeset_blank_valid) &&
	    swap_id == READ_ONCE(dcp->modeset_blank_id)) {
		WRITE_ONCE(dcp->modeset_blank_valid, false);
		return;
	}

	dcp_drm_crtc_page_flip(dcp, now);
	if (dcp->crc_enabled) {
		u32 crc32 = 0;

		drm_crtc_add_crc_entry(&dcp->crtc->base, true, swap_id, &crc32);
	}
}

void dcp_host_on_swap_submitted(void *dcp_ptr, u32 ret_status, bool is_clear)
{
	struct apple_dcp *dcp = dcp_ptr;

	if (ret_status) {
		dev_err(dcp->dev, "%s failed! status %u\n",
			is_clear ? "swap_clear" : "swap", ret_status);
		dcp_drm_crtc_vblank(dcp->crtc);
		return;
	}
	if (!is_clear)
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

void dcp_host_schedule_vblank(void *dcp_ptr)
{
	struct apple_dcp *dcp = dcp_ptr;

	schedule_work(&dcp->vblank_wq);
}

void dcp_host_crtc_vblank(void *dcp_ptr)
{
	struct apple_dcp *dcp = dcp_ptr;

	dcp_drm_crtc_vblank(dcp->crtc);
}

void dcp_host_set_crashed(void *dcp_ptr)
{
	struct apple_dcp *dcp = dcp_ptr;

	dcp->crashed = true;
}

void dcp_host_set_mode_flags(void *dcp_ptr, s32 during_modeset, s32 valid_mode,
			     s32 vrr_active, bool clear_present_ticks,
			     s32 use_timestamps)
{
	struct apple_dcp *dcp = dcp_ptr;

	if (during_modeset >= 0)
		dcp->during_modeset = !!during_modeset;
	if (valid_mode >= 0)
		dcp->valid_mode = !!valid_mode;
	if (vrr_active >= 0)
		dcp->vrr_active = !!vrr_active;
	if (clear_present_ticks)
		WRITE_ONCE(dcp->last_fw_present_ticks, 0);
	if (use_timestamps >= 0)
		dcp->use_timestamps = !!use_timestamps;
}

void dcp_host_set_modeset_blank(void *dcp_ptr, u32 swap_id, bool valid)
{
	struct apple_dcp *dcp = dcp_ptr;

	WRITE_ONCE(dcp->modeset_blank_id, swap_id);
	smp_store_release(&dcp->modeset_blank_valid, valid);
}

/* ---- ftrace bridges ---- */

void dcp_host_trace_push(void *dcp_ptr, const char *tag, const char *name,
			 u32 ctx, u16 offset, u8 depth)
{
	struct apple_dcp *dcp = dcp_ptr;
	struct dcp_method_entry m = { .name = name };

	memcpy(m.tag, tag, 4);
	trace_iomfb_push(dcp, &m, ctx, offset, depth);
}

void dcp_host_trace_cb(void *dcp_ptr, int tag, const char *name)
{
	struct apple_dcp *dcp = dcp_ptr;

	trace_iomfb_callback(dcp, tag, name);
}

void dcp_host_trace_swap_submit(void *dcp_ptr, u32 swap_id)
{
	struct apple_dcp *dcp = dcp_ptr;

	trace_iomfb_swap_submit(dcp, swap_id);
}

void dcp_host_trace_swap_intent(void *dcp_ptr, u32 swap_id, u32 w, u32 h)
{
	struct apple_dcp *dcp = dcp_ptr;

	trace_iomfb_swap_complete_intent_gated(dcp, swap_id, w, h);
}

void dcp_host_trace_abort_swap(void *dcp_ptr, u32 swap_id)
{
	struct apple_dcp *dcp = dcp_ptr;

	trace_iomfb_abort_swap_ap_gated(dcp, swap_id);
}

void dcp_host_log_rpc_err(void *dcp_ptr, u32 kind, u32 ctx, s32 tag, u32 a, u32 b)
{
	struct apple_dcp *dcp = dcp_ptr;

	switch (kind) {
	case 1:
		dev_warn_ratelimited(dcp->dev, "IOMFB RX validate failed ctx=%u off=%u len=%u\n",
				     ctx, a, b);
		break;
	case 2:
		dev_warn(dcp->dev, "IOMFB unknown callback D%03d ctx=%u in=%u out=%u\n",
			 tag, ctx, a, b);
		break;
	case 3:
		dev_warn(dcp->dev, "IOMFB callback D%03d failed ctx=%u in=%u out=%u\n",
			 tag, ctx, a, b);
		break;
	case 4:
		dev_warn_ratelimited(dcp->dev, "IOMFB ACK validate failed ctx=%u off=%u len=%u\n",
				     ctx, a, b);
		break;
	case 5:
		dev_warn_ratelimited(dcp->dev, "IOMFB bad wire tag 0x%08x ctx=%u in=%u out=%u\n",
				     (u32)tag, ctx, a, b);
		break;
	default:
		dev_warn_ratelimited(dcp->dev, "IOMFB RPC err kind=%u ctx=%u tag=%d a=%u b=%u\n",
				     kind, ctx, tag, a, b);
		break;
	}
}

/* ---- DRM hotplug, mode enumeration, and CRTC entry points ---- */

/*
 * A short HPD drop (monitor switched off and on, input switch, ...) makes
 * the firmware power the display pipe down, but userspace may only ever
 * see the connector as connected with the same mode, so it keeps flipping
 * and never asks for a modeset. The swaps are then swallowed and the
 * screen stays black ("flip_done timed out"). Re-run the modeset on the
 * active CRTC ourselves once the display is back.
 */
static void dcp_hotplug_restore(struct apple_dcp *dcp)
{
	struct drm_modeset_acquire_ctx ctx;
	struct drm_crtc *crtc;
	int ret;

	if (!dcp->crtc)
		return;

	crtc = &dcp->crtc->base;
	DRM_MODESET_LOCK_ALL_BEGIN(crtc->dev, ctx, 0, ret);
	if (crtc->state && crtc->state->active && !dcp->valid_mode &&
	    dcp->connector->connected) {
		dev_info(dcp->dev, "restoring mode after display reconnect\n");
		ret = drm_atomic_helper_reset_crtc(crtc, &ctx);
	}
	DRM_MODESET_LOCK_ALL_END(crtc->dev, ctx, ret);

	if (ret)
		dev_warn(dcp->dev, "mode restore after reconnect failed: %d\n",
			 ret);
}

void dcp_hotplug(struct work_struct *work)
{
	struct apple_connector *connector;
	struct apple_dcp *dcp;

	connector = container_of(work, struct apple_connector, hotplug_wq);

	dcp = platform_get_drvdata(connector->dcp);
	dev_info(dcp->dev, "%s() connected:%d valid_mode:%d nr_modes:%u\n",
		 __func__, connector->connected, dcp->valid_mode, dcp->nr_modes);

	if (!connector->connected) {
		drm_edid_free(connector->drm_edid);
		connector->drm_edid = NULL;
	}

	if (connector->base.state && !dcp->valid_mode && connector->connected)
		drm_connector_set_link_status_property(&connector->base,
						       DRM_MODE_LINK_STATUS_BAD);

	drm_kms_helper_connector_hotplug_event(&connector->base);

	if (connector->connected && !dcp->valid_mode)
		dcp_hotplug_restore(dcp);
}

static bool dcp_vrr_capable(struct apple_dcp *dcp)
{
	unsigned int i;

	if (dcp->fw_compat != DCP_FIRMWARE_V_26_6 || !dcp_has_panel(dcp) ||
	    !dcp->main_display || !dcp->refresh_intervals.minimum ||
	    dcp->refresh_intervals.maximum <= dcp->refresh_intervals.minimum)
		return false;

	for (i = 0; i < dcp->nr_modes; i++)
		if (dcp->modes[i].vrr)
			return true;

	return false;
}

static bool dcp_mode_clock_matches(int clock, int cea_clock)
{
	int fractional = DIV_ROUND_CLOSEST_ULL((u64)cea_clock * 1000, 1001);
	int integer = DIV_ROUND_CLOSEST_ULL((u64)cea_clock * 1001, 1000);

	return abs(clock - cea_clock) <= 1 ||
		abs(clock - fractional) <= 1 || abs(clock - integer) <= 1;
}

static bool dcp_mode_requires_420(struct drm_connector *connector,
				  const struct drm_display_mode *mode)
{
	const struct drm_display_info *info = &connector->display_info;
	unsigned long vic;

	if (connector->ycbcr_420_allowed)
		return false;

	for_each_set_bit(vic, info->hdmi.y420_vdb_modes,
			 sizeof(info->hdmi.y420_vdb_modes) * 8) {
		struct drm_display_mode *cea;
		struct drm_display_mode candidate = *mode;
		u32 sync_flags = DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NHSYNC |
				 DRM_MODE_FLAG_PVSYNC | DRM_MODE_FLAG_NVSYNC;
		bool match;

		cea = drm_display_mode_from_cea_vic(connector->dev, vic);
		if (!cea)
			continue;

		candidate.flags &= ~sync_flags;
		candidate.flags |= cea->flags & sync_flags;
		match = drm_mode_match(&candidate, cea,
				       DRM_MODE_MATCH_TIMINGS | DRM_MODE_MATCH_FLAGS) &&
			dcp_mode_clock_matches(mode->clock, cea->clock) &&
			drm_mode_is_420_only(info, cea);
		drm_mode_destroy(connector->dev, cea);
		if (match)
			return true;
	}

	return false;
}

int dcp_get_modes(struct drm_connector *connector)
{
	struct apple_connector *apple_connector = to_apple_connector(connector);
	struct platform_device *pdev = apple_connector->dcp;
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	struct drm_device *dev = connector->dev;
	struct drm_display_mode *mode;
	int i, count = 0;

	drm_connector_set_vrr_capable_property(connector, dcp_vrr_capable(dcp));

	if (dcp->nr_modes && dcp->dcpavserv.enabled &&
	    !apple_connector->drm_edid) {
		const struct drm_edid *edid;

		edid = dcpavserv_copy_edid(dcp->dcpavserv.service);
		if (IS_ERR_OR_NULL(edid)) {
			dev_info(dcp->dev, "copy_edid failed: %pe\n", edid);
		} else {
			drm_edid_free(apple_connector->drm_edid);
			apple_connector->drm_edid = edid;
		}
	}
	if (dcp->nr_modes && apple_connector->drm_edid)
		drm_edid_connector_update(connector, apple_connector->drm_edid);

	for (i = 0; i < dcp->nr_modes; ++i) {
		struct drm_display_mode *fw_mode = &dcp->modes[i].mode;

		fw_mode->status = MODE_OK;
		if (apple_connector->drm_edid &&
		    dcp_mode_requires_420(connector, fw_mode)) {
			fw_mode->status = MODE_NO_420;
			continue;
		}

		mode = drm_mode_duplicate(dev, fw_mode);
		if (!mode) {
			dev_err(dev->dev, "Failed to duplicate display mode\n");
			return 0;
		}

		drm_mode_probed_add(connector, mode);
		count++;
	}

	return count;
}

static struct dcp_display_mode *lookup_mode(struct apple_dcp *dcp,
				     const struct drm_display_mode *mode)
{
	int i;

	for (i = 0; i < dcp->nr_modes; ++i) {
		if (dcp->modes[i].mode.status == MODE_OK &&
		    drm_mode_match(mode, &dcp->modes[i].mode,
				   DRM_MODE_MATCH_TIMINGS |
					   DRM_MODE_MATCH_CLOCK))
			return &dcp->modes[i];
	}

	return NULL;
}

static bool dcp_vrr_requested(struct apple_dcp *dcp,
		       const struct drm_crtc_state *state)
{
	struct dcp_display_mode *mode;

	if (!state->active || !(state->vrr_enabled || dcp_force_vrr) ||
	    !dcp_vrr_capable(dcp))
		return false;

	mode = lookup_mode(dcp, &state->mode);
	return mode && mode->vrr;
}

enum drm_mode_status dcp_mode_valid(struct drm_connector *connector,
				    const struct drm_display_mode *mode)
{
	struct apple_connector *apple_connector = to_apple_connector(connector);
	struct platform_device *pdev = apple_connector->dcp;
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	return lookup_mode(dcp, mode) ? MODE_OK : MODE_BAD;
}

int dcp_crtc_atomic_modeset(struct drm_crtc *crtc,
			    struct drm_atomic_commit *commit)
{
	struct apple_crtc *apple_crtc = to_apple_crtc(crtc);
	struct apple_dcp *dcp = platform_get_drvdata(apple_crtc->dcp);
	struct drm_crtc_state *crtc_state;
	struct dcp_display_mode *mode;
	struct dcp_color_mode *cmode = NULL;
	struct dcp_rs_modeset_snap snap = {};
	bool modeset;

	crtc_state = drm_atomic_get_new_crtc_state(commit, crtc);
	if (!crtc_state)
		return 0;

	modeset = drm_atomic_crtc_needs_modeset(crtc_state) || !dcp->valid_mode;
	if (!modeset)
		return 0;

	/* ignore no mode, poweroff is handled elsewhere */
	if (crtc_state->mode.hdisplay == 0 && crtc_state->mode.vdisplay == 0)
		return 0;

	mode = lookup_mode(dcp, &crtc_state->mode);
	if (!mode) {
		dev_err(dcp->dev, "no match for " DRM_MODE_FMT "\n",
			DRM_MODE_ARG(&crtc_state->mode));
		return -EIO;
	}

	dev_info(dcp->dev,
		 "select_mode(color:%d timing:%d) " DRM_MODE_FMT "\n",
		 mode->color_mode_id, mode->timing_mode_id,
		 DRM_MODE_ARG(&crtc_state->mode));
	if (mode->color_mode_id == mode->sdr_rgb.id)
		cmode = &mode->sdr_rgb;
	else if (mode->color_mode_id == mode->sdr_444.id)
		cmode = &mode->sdr_444;
	else if (mode->color_mode_id == mode->sdr.id)
		cmode = &mode->sdr;
	else if (mode->color_mode_id == mode->best.id)
		cmode = &mode->best;
	if (cmode)
		dev_info(dcp->dev,
			 "select_mode() color mode depth:%hhu format:%u colorimetry:%u eotf:%u range:%u vrr:%u\n",
			 cmode->depth, cmode->format, cmode->colorimetry,
			 cmode->eotf, cmode->range, mode->vrr);

	dcp->mode = (struct dcp_set_digital_out_mode_req){
		.color_mode_id = mode->color_mode_id,
		.timing_mode_id = mode->timing_mode_id,
	};
	dcp->use_timestamps = mode->vrr;

	snap.color_mode_id = mode->color_mode_id;
	snap.timing_mode_id = mode->timing_mode_id;
	snap.bootstrap_color_mode_id = mode->bootstrap.id;
	snap.has_bootstrap = mode->bootstrap.score >= 0;
	snap.mode_vrr = mode->vrr;

	return dcp_rs_iomfb_modeset(dcp->iomfb_rs, &snap);
}

bool dcp_crtc_mode_fixup(struct drm_crtc *crtc,
			 const struct drm_display_mode *mode,
			 struct drm_display_mode *adjusted_mode)
{
	struct apple_crtc *apple_crtc = to_apple_crtc(crtc);
	struct platform_device *pdev = apple_crtc->dcp;
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	return lookup_mode(dcp, mode) != NULL;
}

void dcp_flush(struct drm_crtc *crtc, struct drm_atomic_commit *commit)
{
	struct platform_device *pdev = to_apple_crtc(crtc)->dcp;
	struct apple_dcp *dcp = platform_get_drvdata(pdev);
	struct drm_crtc_state *crtc_state;
	struct drm_plane *plane;
	struct drm_plane_state *old_state, *new_state;
	struct dcp_rs_flush_snapshot *snap;
	int plane_idx;

	if (dcp_rs_iomfb_cmd_busy(dcp->iomfb_rs)) {
		if (!dcp->warned_cmd_busy) {
			dev_err(dcp->dev, "unexpected busy command channel\n");
			dcp->warned_cmd_busy = true;
		}
		schedule_work(&dcp->vblank_wq);
		return;
	} else if (dcp->warned_cmd_busy) {
		dcp->warned_cmd_busy = false;
	}

	snap = kzalloc(sizeof(*snap), GFP_KERNEL);
	if (!snap) {
		schedule_work(&dcp->vblank_wq);
		return;
	}

	crtc_state = drm_atomic_get_new_crtc_state(commit, crtc);
	snap->color_mgmt_changed = crtc_state->color_mgmt_changed;
	if (crtc_state->ctm) {
		struct drm_color_ctm *ctm =
			(struct drm_color_ctm *)crtc_state->ctm->data;

		snap->has_ctm = true;
		memcpy(snap->ctm_matrix, ctm->matrix, sizeof(snap->ctm_matrix));
	}
	snap->crtc_enable = crtc_state->enable;
	snap->crtc_active = crtc_state->active;
	snap->planes_changed = crtc_state->planes_changed;
	snap->vrr_requested = dcp_vrr_requested(dcp, crtc_state);

	for_each_oldnew_plane_in_state(commit, plane, old_state, new_state,
				       plane_idx) {
		struct apple_plane_state *apple_state =
			to_apple_plane_state(new_state);
		struct apple_plane *apl_plane = to_apple_plane(plane);
		unsigned int l;

		if (old_state->crtc != crtc && new_state->crtc != crtc)
			continue;

		l = apl_plane->iomfb_surf;
		if (l >= SWAP_SURFACES)
			continue;

		if (old_state->fb && new_state->fb != old_state->fb) {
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

		snap->planes[l].present = true;
		snap->planes[l].surf_idx = l;
		snap->planes[l].modern = apl_plane->modern;
		snap->planes[l].plane_id = plane->base.id;

		if (!new_state->fb || !new_state->visible)
			continue;

		snap->planes[l].visible = true;
		snap->planes[l].src_x = apple_state->src_rect.x;
		snap->planes[l].src_y = apple_state->src_rect.y;
		snap->planes[l].src_w = apple_state->src_rect.w;
		snap->planes[l].src_h = apple_state->src_rect.h;
		snap->planes[l].dst_x = apple_state->dst_rect.x;
		snap->planes[l].dst_y = apple_state->dst_rect.y;
		snap->planes[l].dst_w = apple_state->dst_rect.w;
		snap->planes[l].dst_h = apple_state->dst_rect.h;
		snap->planes[l].iova = apple_state->iova;
		static_assert(sizeof(apple_state->surf) ==
			      sizeof(snap->planes[l].raw_surface));
		memcpy(snap->planes[l].raw_surface, &apple_state->surf,
		       sizeof(apple_state->surf));
	}

	dcp_rs_iomfb_flush(dcp->iomfb_rs, snap);
	kfree(snap);
}

/* ---- Unified IOMFB lifecycle & power entry points ---- */

bool dcp_is_initialized(struct platform_device *pdev)
{
	struct apple_dcp *dcp = platform_get_drvdata(pdev);

	return dcp->active;
}

bool iomfb_channels_idle(struct apple_dcp *dcp)
{
	return dcp_rs_iomfb_is_idle(dcp->iomfb_rs);
}

void iomfb_poweron(struct apple_dcp *dcp)
{
	int ret;

	dev_info(dcp->dev, "dcp_poweron() starting\n");
	ret = dcp_rs_iomfb_poweron(dcp->iomfb_rs);
	if (ret < 0) {
		if (ret == -ETIMEDOUT)
			dev_warn(dcp->dev,
				 "wait for power timed out, connector will be broken\n");
		else
			dev_warn(dcp->dev, "dcp_poweron failed: %d\n", ret);
		if (dcp->connector)
			drm_connector_set_link_status_property(
				&dcp->connector->base,
				DRM_MODE_LINK_STATUS_BAD);
	}
}

void iomfb_poweroff(struct apple_dcp *dcp)
{
	dcp_rs_iomfb_poweroff(dcp->iomfb_rs);
}

void iomfb_sleep(struct apple_dcp *dcp)
{
	dcp_rs_iomfb_sleep(dcp->iomfb_rs);
}

int iomfb_retained_display_off(struct apple_dcp *dcp, bool prepare_display)
{
	return dcp_rs_iomfb_retained_display_off(
		dcp->iomfb_rs, prepare_display,
		READ_ONCE(retire_display_off_settle_ms));
}

int iomfb_panel_prepare_idle(struct apple_dcp *dcp)
{
	return dcp_rs_iomfb_panel_prepare_idle(dcp->iomfb_rs);
}

void iomfb_recv_msg(struct apple_dcp *dcp, u64 message)
{
	dcp_rs_iomfb_recv_msg(dcp->iomfb_rs, message);
}

int iomfb_start_rtkit(struct apple_dcp *dcp)
{
	dma_addr_t shmem_iova;

	if (!dcp_fw_is_26_6(dcp))
		apple_rtkit_start_ep(dcp->rtk, IOMFB_ENDPOINT);
	dcp->shmem = dma_alloc_coherent(dcp->dev, DCP_SHMEM_SIZE,
					&shmem_iova, GFP_KERNEL);
	if (!dcp->shmem)
		return -ENOMEM;

	memset(dcp->shmem, 0, DCP_SHMEM_SIZE);
	dma_wmb();

	if (dcp->iomfb_rs) {
		dcp_rs_iomfb_destroy(dcp->iomfb_rs);
		dcp->iomfb_rs = NULL;
	}
	dcp->iomfb_rs = dcp_rs_iomfb_create(dcp, dcp->chip_profile, dcp->shmem);
	if (!dcp->iomfb_rs)
		return -ENOMEM;

	dcp_send_message(dcp, IOMFB_ENDPOINT, dcpep_set_shmem(shmem_iova));
	return 0;
}

void iomfb_shutdown(struct apple_dcp *dcp)
{
	dcp->active = false;
	dcp->valid_mode = false;
	dcp_rs_iomfb_shutdown(dcp->iomfb_rs);
}

void iomfb_destroy(struct apple_dcp *dcp)
{
	if (dcp->iomfb_rs) {
		dcp_rs_iomfb_destroy(dcp->iomfb_rs);
		dcp->iomfb_rs = NULL;
	}
}
