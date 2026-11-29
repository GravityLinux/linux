/* SPDX-License-Identifier: GPL-2.0 */
/*
 * Apple Video Decoder driver
 *
 * Copyright (C) 2026 The Asahi Linux Contributors
 * Copyright (C) 2026 Sofus Forstreuter <sofus.c@icloud.com>
 *
 * Based on rkvdec driver by Collabora, Ltd.
 * Copyright (C) 2019 Collabora, Ltd.
 * Based on rkvdec driver by Google LLC. (Tomasz Figa <tfiga@chromium.org>)
 * Based on s5p-mfc driver by Samsung Electronics Co., Ltd.
 * Copyright (C) 2011 Samsung Electronics Co., Ltd.
 */

#ifndef AVD_H_
#define AVD_H_

#include <linux/platform_device.h>
#include <linux/firmware.h>
#include <linux/iommu.h>
#include <linux/slab.h>

#include <media/v4l2-ctrls.h>
#include <media/v4l2-device.h>
#include <media/v4l2-mem2mem.h>
#include <media/v4l2-ioctl.h>

#define AVD_CAPABILITY_HEVC	BIT(0)
#define AVD_CAPABILITY_H264	BIT(1)
#define AVD_CAPABILITY_VP9	BIT(2)
#define AVD_CAPABILITY_AV1	BIT(3)

/* Shifts addresses right and bytesperline?? */
#define AVD_QUIRK_LSR		BIT(0)
#define AVD_QUIRK_NO_PIPE_STATE	BIT(1)
#define AVD_QUIRK_HEVC_EXTRA_SCRATCH_SLOT	BIT(2)

#define AVD_REG_RUN_CTRL	0x08
#define AVD_RUN_CTRL_UNK_RUN	BIT(0)
#define AVD_RUN_CTRL_UNK_STOP	(BIT(1) | BIT(2) | BIT(3))

#define AVD_REG_MBOX_IRQ_ENABLE	0x48
#define AVD_REG_MBOX_IRQ_CLR	0x4c
#define AVD_MBOX0_EMPTY		BIT(0)
#define AVD_MBOX0_NOT_EMPTY	BIT(1)

#define AVD_REG_MBOX0_STATUS	0x50
#define AVD_REG_MBOX0_RETRIEVE	0x58
#define AVD_REG_MBOX1_STATUS	0x5c
#define AVD_REG_MBOX1_SUBMIT	0x60
#define AVD_MBOX_ENABLE		BIT(0)

#define AVD_REG_FLAG0_SET	0x90
#define AVD_REG_FLAG0_CLR	0x98

/* size in number of words (u32) minus one */
#define AVD_PIODMA_CMD_SIZE(v)	FIELD_PREP(GENMASK(31, 18), v)
#define AVD_PIODMA_CMD_DEST(v)	(GENMASK(17, 2) & (v))
#define AVD_PIODMA_CMD_CONST	BIT(0)

/*
 * AVD needs most addresses to be aligned to 256
 * the only exception are the compressed buffers, they are aligned to 128
 * instead
 */
#define AVD_ALIGN	256
/* hevc, with a b slice where all references are active and weights are sent */
#define AVD_MAX_INST	512

struct avd_ctx;
struct avd_dev;

/* Matches hdr mode (inst stream) and register layout */
enum avd_codec {
	AVD_CODEC_HEVC = 0,
	AVD_CODEC_H264 = 1,
	AVD_CODEC_VP9 = 2,
	AVD_CODEC_AV1 = 3
};

struct avd_run {
	struct {
		struct vb2_v4l2_buffer *src; /* OUTPUT coded */
		struct vb2_v4l2_buffer *dst; /* CAPTURE decoded */
	} bufs;

	dma_addr_t coded_in;
	dma_addr_t y_out;
	dma_addr_t uv_out;
	dma_addr_t comp_out;
};

struct avd_ctrl_desc {
	struct v4l2_ctrl_config cfg;
};

struct avd_ctrls {
	const struct avd_ctrl_desc *ctrls;
	unsigned int num_ctrls;
};

struct avd_vp9_decoded_buffer_info {
	unsigned short width;
	unsigned short height;
	unsigned int bit_depth : 4;
};

struct avd_av1_decoded_buffer_info {
	unsigned short width;
	unsigned short height;
	unsigned short upscaled_width;
	unsigned int bit_depth : 4;
	enum v4l2_av1_frame_type frame_type;
	u32 order_hints[V4L2_AV1_TOTAL_REFS_PER_FRAME];
	u8 ref_frame_idx[V4L2_AV1_REFS_PER_FRAME];
	bool intrabc;
	size_t color_size;
};

struct avd_hevc_decoded_buffer_info {
	bool is_intra;
};

struct avd_comp {
	u32 size;
	/* offset to start of compressed data */
	size_t start_offset;
	/* relative offsets to start */
	u32 offsets[4];
};

struct avd_decoded_buffer {
	/* Must be the first field in this struct. */
	struct v4l2_m2m_buffer base;
	struct avd_comp comp;
	union {
		struct avd_vp9_decoded_buffer_info vp9;
		struct avd_hevc_decoded_buffer_info hevc;
		struct avd_av1_decoded_buffer_info av1;
	};
};

static inline struct avd_decoded_buffer *
vb2_to_avd_decoded_buf(struct vb2_buffer *buf)
{
	return container_of(buf, struct avd_decoded_buffer, base.vb.vb2_buf);
}

struct avd_decoded_buffer *avd_get_ref_buf(struct avd_ctx *ctx,
					   struct vb2_v4l2_buffer *dst,
					   u64 timestamp);

struct avd_coded_fmt_ops {
	void (*adjust_decoded_fmt)(struct avd_ctx *ctx,
				   struct v4l2_pix_format_mplane *pix_mp);
	int (*start)(struct avd_ctx *ctx);
	void (*stop)(struct avd_ctx *ctx);
	int (*run)(struct avd_ctx *ctx);
	void (*done)(struct avd_ctx *ctx, struct vb2_v4l2_buffer *src_buf,
		     struct vb2_v4l2_buffer *dst_buf,
		     enum vb2_buffer_state result);
	int (*try_ctrl)(struct avd_ctx *ctx, struct v4l2_ctrl *ctrl);
	enum avd_image_fmt (*get_image_fmt)(struct avd_ctx *ctx,
					    struct v4l2_ctrl *ctrl);
};

enum avd_image_fmt {
	AVD_IMG_FMT_ANY = 0,
	AVD_IMG_FMT_420_8BIT,
	AVD_IMG_FMT_420_10BIT,
	AVD_IMG_FMT_422_8BIT,
	AVD_IMG_FMT_422_10BIT,
};

struct avd_decoded_fmt_desc {
	u32 fourcc;
	enum avd_image_fmt image_fmt;
};

struct avd_coded_fmt_desc {
	u32 fourcc;
	struct v4l2_frmsize_stepwise frmsize;
	const struct avd_ctrls *ctrls;
	const struct avd_coded_fmt_ops *ops;
	u32 subsystem_flags;
	unsigned int capability;
};

struct avd_variant {
	unsigned int capabilities;
	const char *fw_name;
	unsigned char revision; /* the same as the device tree */
	unsigned int quirks;
};

struct avd_dev {
	struct device *dev;
	struct v4l2_device v4l2_dev;
	struct media_device mdev;
	struct video_device vdev;
	struct v4l2_m2m_dev *m2m_dev;
	struct platform_device *pdev;
	const struct firmware *fw; /* fw is lost on suspend */
	void __iomem *piodma;
	void __iomem *code;
	void __iomem *sram;
	void __iomem *mbox;
	void __iomem *ctrl;
	u32 sram_start;
	struct iommu_domain *domain;
	struct iommu_domain *empty_domain;
	struct mutex vdev_lock; /* serializes ioctls */
	struct reset_control *rstc;
	const struct avd_variant *variant;
};

struct avd_segment {
	u32 piodma_cmd;
	u32 num;
	u32 instructions[AVD_MAX_INST];
};

struct avd_buf {
	void *cpu;
	dma_addr_t addr;
	size_t size;
};

struct avd_job {
	enum avd_codec codec;
	int dest;
	size_t num;
	size_t num_alloc;
	size_t num_submit;
	struct avd_segment *segments;
	struct avd_buf buf;
};

struct avd_ctx {
	struct v4l2_fh fh;
	struct avd_dev *dev;
	struct v4l2_format coded_fmt;
	struct v4l2_format decoded_fmt;
	const struct avd_coded_fmt_desc *coded_fmt_desc;
	struct v4l2_ctrl_handler ctrl_hdl;
	enum avd_image_fmt image_fmt;
	bool decomp;
	struct delayed_work watchdog_work;
	void *priv;
	struct avd_comp comp;
	struct avd_job job;
	struct avd_buf inst;
	struct avd_buf pipe_state;
};

int avd_end_segment(struct avd_ctx *ctx, bool update_submit);
int avd_init_job(struct avd_ctx *ctx, enum avd_codec codec, size_t segments);
int avd_submit_job(struct avd_ctx *ctx);

int avd_buf_alloc(struct avd_dev *avd, struct avd_buf *buf, size_t size);
void avd_buf_free(struct avd_dev *avd, struct avd_buf *buf);

void avd_reset_coded_fmt(struct avd_ctx *ctx);
void avd_reset_decoded_fmt(struct avd_ctx *ctx);
int avd_init_ctrls(struct avd_ctx *ctx);

void avd_job_finish_no_pm(struct avd_ctx *ctx, enum vb2_buffer_state result);
void avd_job_finish(struct avd_ctx *ctx, enum vb2_buffer_state result);

void avd_run_preamble(struct avd_ctx *ctx, struct avd_run *run);
void avd_run_postamble(struct avd_ctx *ctx, struct avd_run *run);

extern const struct avd_coded_fmt_ops avd_h264_fmt_ops;
extern const struct avd_coded_fmt_ops avd_hevc_fmt_ops;
extern const struct avd_coded_fmt_ops avd_vp9_fmt_ops;
extern const struct avd_coded_fmt_ops avd_av1_fmt_ops;

extern const struct v4l2_ctrl_ops avd_ctrl_ops;
extern const struct v4l2_ioctl_ops avd_ioctl_ops;
extern const struct vb2_ops avd_queue_ops;

static inline u32 fmt_height(struct avd_ctx *ctx)
{
	return ctx->coded_fmt.fmt.pix_mp.height;
}

static inline u32 fmt_width(struct avd_ctx *ctx)
{
	return ctx->coded_fmt.fmt.pix_mp.width;
}

void fill_comp(struct avd_comp *comp, enum avd_image_fmt image_fmt, u32 width,
	       u32 height);

static inline struct avd_ctx *file_to_ctx(struct file *filp)
{
	return container_of(file_to_v4l2_fh(filp), struct avd_ctx, fh);
}

#endif /* AVD_H_ */
