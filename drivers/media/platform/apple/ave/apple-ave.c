// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * Apple Video Encoder firmware transport.
 *
 * Boot protocol and ring layout observed with caller-owned synthetic
 * encodes on T8142. Resident firmware comes from the bootloader handoff.
 */

#include <linux/bitops.h>
#include <linux/dma-mapping.h>
#include <linux/io.h>
#include <linux/iommu.h>
#include <linux/iopoll.h>
#include <linux/log2.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/platform_device.h>
#include <linux/pm_domain.h>
#include <linux/pm_runtime.h>
#include <linux/sizes.h>
#include <linux/string.h>
#include <linux/timex.h>
#include <linux/unaligned.h>
#include <linux/vmalloc.h>
#include <linux/workqueue.h>

#include <media/v4l2-common.h>
#include <media/v4l2-ctrls.h>
#include <media/v4l2-device.h>
#include <media/v4l2-fh.h>
#include <media/v4l2-ioctl.h>
#include <media/v4l2-mem2mem.h>
#include <media/videobuf2-vmalloc.h>

#define AVE_COPROC_RUN				0x600044
#define AVE_COPROC_RUN_ENABLE			BIT(4)
#define AVE_MBOX_DOORBELL			0x0c
#define AVE_MBOX_PENDING			0x10
#define AVE_MBOX_SCRATCH(n)			(0x18 + 4 * (n))
#define AVE_MBOX_STATUS				0x34
#define AVE_MBOX_IRQ_GATE			0x118

#define AVE_BOOT_IRQ				BIT(0)
#define AVE_HOST_IRQ				BIT(1)
#define AVE_REPLY_IRQ				BIT(3)
#define AVE_BOOT_MAGIC				0x08042006
#define AVE_BOOT_BYTES				(SZ_16M + SZ_4M)
#define AVE_WORK_BYTES				0x24000
#define AVE_POLL_US				500
#define AVE_TIMEOUT_US				2000000
#define AVE_LOCAL_MIN				0x80000000
#define AVE_LOCAL_LIMIT				0x84000000

#define AVE_RING_HEADERS			0x28000
#define AVE_RING_HEADER_BYTES			0x100
#define AVE_RING_HOST				0x28200
#define AVE_RING_REPLY				0x37a00
#define AVE_HOST_SLOTS				992
#define AVE_REPLY_SLOTS				993
#define AVE_SLOT_BYTES				0x40
#define AVE_SLOT_OWNED				BIT_ULL(0)
#define AVE_REPLY_START				0x14000
#define AVE_REPLY_END				0x24000
#define AVE_CONTROL_REPLY_BYTES			0x48
#define AVE_FRAME_REPLY_BYTES			0x50
#define AVE_OP_INITIALIZE			1
#define AVE_OP_OPEN_SESSION			3
#define AVE_OP_CLOSE_SESSION			4
#define AVE_OP_CONFIGURE			6
#define AVE_OP_RELEASE_BUFFERS			7
#define AVE_OP_ENCODE				8
#define AVE_OP_COMPLETE_PICTURE			9
#define AVE_OP_FINISH_SESSION			10
#define AVE_CODEC_AVC				1
#define AVE_CODEC_HEVC				2
#define AVE_AVC_CONFIG_OFFSET			0x5000
#define AVE_AVC_CONFIG_BYTES			0x3b40
#define AVE_AVC_CONFIG_BYTES_V26		0x3180
#define AVE_AVC_FRAME_OFFSET			0xa000
#define AVE_AVC_FRAME_BYTES			0x6e08
#define AVE_AVC_FRAME_BYTES_V26			0x63d8
#define AVE_HEVC_CONFIG_OFFSET			0x50000
#define AVE_HEVC_CONFIG_BYTES			0x13ee0
#define AVE_HEVC_CONFIG_BYTES_V26		0x13f28
#define AVE_HEVC_FRAME_OFFSET_V26		0x70000
#define AVE_HEVC_FRAME_BYTES			0x78c8
#define AVE_HEVC_FRAME_BYTES_V26		0xb1c0
#define AVE_FIXTURE_WIDTH			256
#define AVE_FIXTURE_HEIGHT			160
#define AVE_FIXTURE_FPS				30
#define AVE_FIXTURE_SESSION			10
#define AVE_HEVC_FIXTURE_SESSION		30
#define AVE_FIXTURE_SURFACES			5
#define AVE_SCRATCH_BYTES			SZ_32M
#define AVE_AVC_HEADER_OFFSET			0xb2fc
#define AVE_AVC_HEADER_OFFSET_V26		0xb2a4
#define AVE_HEVC_PARAMETER_COUNT		0xb1a8
#define AVE_HEVC_PARAMETER_TABLE		0xb1ac
#define AVE_HEVC_PARAMETER_COUNT_V26		0xb150
#define AVE_HEVC_PARAMETER_TABLE_V26		0xb154
#define AVE_AVC_CAPTURE_BYTES			(0x30000 + SZ_32K)
#define AVE_HEVC_CAPTURE_BYTES			(0x3c000 + SZ_64K + SZ_16K)

struct ave_word {
	u32 offset;
	u32 value;
};

struct ave_avc_format {
	u32 width;
	u32 height;
	u32 coded_bytes;
	u32 workspace_bytes;
	u32 recon_luma_bytes;
	u32 recon_chroma_bytes;
	u32 recon_luma_metadata_bytes;
	u32 recon_chroma_metadata_bytes;
	u32 paired_bytes;
	u32 group1_bytes;
	u32 bank_bytes;
	u8 level_idc;
	u8 level_selector;
	u8 v4l2_level;
	u8 v4l2_profile;
	u32 pixelformat;
};

static const struct ave_avc_format ave_avc_422_format = {
	.width = AVE_FIXTURE_WIDTH,
	.height = AVE_FIXTURE_HEIGHT,
	.coded_bytes = SZ_128K + SZ_64K,
	.workspace_bytes = 0xec000,
	.recon_luma_bytes = 0xc000,
	.recon_chroma_bytes = 0xb000,
	.recon_luma_metadata_bytes = SZ_2K,
	.recon_chroma_metadata_bytes = SZ_1K,
	.paired_bytes = 0x6800,
	.group1_bytes = SZ_16K,
	.bank_bytes = 0xc000,
	.level_idc = 12,
	.level_selector = 4,
	.v4l2_level = V4L2_MPEG_VIDEO_H264_LEVEL_1_2,
	.v4l2_profile = V4L2_MPEG_VIDEO_H264_PROFILE_HIGH_422,
	.pixelformat = V4L2_PIX_FMT_NV16,
};

static const struct ave_avc_format ave_avc_444_format = {
	.width = AVE_FIXTURE_WIDTH,
	.height = AVE_FIXTURE_HEIGHT,
	.coded_bytes = SZ_128K + SZ_64K,
	.workspace_bytes = 0x13c000,
	.recon_luma_bytes = 0xc000,
	.recon_chroma_bytes = 0x16000,
	.recon_luma_metadata_bytes = SZ_2K,
	.recon_chroma_metadata_bytes = SZ_2K,
	.paired_bytes = 0x6800,
	.group1_bytes = SZ_16K,
	.bank_bytes = 0xc000,
	.level_idc = 12,
	.level_selector = 4,
	.v4l2_level = V4L2_MPEG_VIDEO_H264_LEVEL_1_2,
	.v4l2_profile = V4L2_MPEG_VIDEO_H264_PROFILE_HIGH_444_PREDICTIVE,
	.pixelformat = V4L2_PIX_FMT_NV24,
};

static const u64 ave_h264_skip_profiles =
	GENMASK_ULL(V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_HIGH, 0) &
	~(BIT_ULL(V4L2_MPEG_VIDEO_H264_PROFILE_BASELINE) |
	  BIT_ULL(V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_BASELINE) |
	  BIT_ULL(V4L2_MPEG_VIDEO_H264_PROFILE_MAIN) |
	  BIT_ULL(V4L2_MPEG_VIDEO_H264_PROFILE_HIGH) |
	  BIT_ULL(V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_HIGH));

static const struct ave_avc_format ave_avc_formats[] = {
	{
		.width = AVE_FIXTURE_WIDTH,
		.height = AVE_FIXTURE_HEIGHT,
		.coded_bytes = SZ_128K,
		.workspace_bytes = 0x13c000,
		.recon_luma_bytes = 0xc000,
		.recon_chroma_bytes = 0x6000,
		.recon_luma_metadata_bytes = SZ_2K,
		.recon_chroma_metadata_bytes = SZ_512,
		.paired_bytes = 0x6800,
		.group1_bytes = SZ_16K,
		.bank_bytes = 0xc000,
		.level_idc = 12,
		.level_selector = 4,
		.v4l2_level = V4L2_MPEG_VIDEO_H264_LEVEL_1_2,
		.pixelformat = V4L2_PIX_FMT_NV12,
	}, {
		.width = 320,
		.height = 192,
		.coded_bytes = SZ_128K + SZ_64K,
		.workspace_bytes = 0xec000,
		.recon_luma_bytes = 0x11800,
		.recon_chroma_bytes = 0x8c00,
		.recon_luma_metadata_bytes = SZ_4K,
		.recon_chroma_metadata_bytes = SZ_1K,
		.paired_bytes = 0x9800,
		.group1_bytes = SZ_32K,
		.bank_bytes = 0xf000,
		.level_idc = 13,
		.level_selector = 5,
		.v4l2_level = V4L2_MPEG_VIDEO_H264_LEVEL_1_3,
		.pixelformat = V4L2_PIX_FMT_NV12,
	},
};

enum ave_hevc_chroma {
	AVE_HEVC_MONOCHROME,
	AVE_HEVC_420,
	AVE_HEVC_422,
	AVE_HEVC_444,
};

struct ave_hevc_format {
	u32 pixelformat;
	enum ave_hevc_chroma chroma;
	bool ten_bit;
	u32 coded_bytes;
	u32 workspace_bytes;
	u32 recon_chroma_bytes;
	u32 recon_chroma_metadata_bytes;
	u32 bank_bytes;
};

static const struct ave_hevc_format ave_hevc_formats[] = {
	{ V4L2_PIX_FMT_NV12, AVE_HEVC_420, false, 0x20000, 0x13c000, 0x6000, 0x200, 0xd800 },
	{ V4L2_PIX_FMT_P010, AVE_HEVC_420, true, 0x28000, 0xec000, 0x7800, 0x200, 0x1b000 },
	{ V4L2_PIX_FMT_P210, AVE_HEVC_422, true, 0x3c000, 0x13c000, 0xdc00, 0x400, 0x24000 },
	{ V4L2_PIX_FMT_NV24, AVE_HEVC_444, false, 0x30000, 0x13c000, 0x16000, 0x800, 0x1b000 },
	{ V4L2_PIX_FMT_P410, AVE_HEVC_444, true, 0x3c000, 0xec000, 0x1b800, 0x800, 0x36000 },
	{ V4L2_PIX_FMT_GREY, AVE_HEVC_MONOCHROME, false, 0x20000, 0xec000, 0, 0, 0x9000 },
	{ V4L2_PIX_FMT_Y10, AVE_HEVC_MONOCHROME, true, 0x28000, 0xec000, 0, 0, 0x12000 },
};

static unsigned int ave_hevc_chroma_bytes(const struct ave_hevc_format *format,
					 unsigned int luma_bytes)
{
	static const u8 relative_chroma_bytes[] = { 0, 1, 2, 4 };

	return luma_bytes * relative_chroma_bytes[format->chroma] / 2;
}

struct ave_scratch {
	u8 *cpu;
	dma_addr_t dma;
	unsigned int used;
};

struct ave_slot {
	__le64 address;
	__le64 length;
	u8 reserved[AVE_SLOT_BYTES - 16];
};

struct ave_context;

struct ave_v26_bufs {
	dma_addr_t dpb_luma_data[AVE_FIXTURE_SURFACES];
	dma_addr_t dpb_luma_meta[AVE_FIXTURE_SURFACES];
	dma_addr_t dpb_chroma_data[AVE_FIXTURE_SURFACES];
	dma_addr_t dpb_chroma_meta[AVE_FIXTURE_SURFACES];
	dma_addr_t lfs_data[AVE_FIXTURE_SURFACES];
	dma_addr_t lfs_meta[AVE_FIXTURE_SURFACES];
	dma_addr_t coloc[AVE_FIXTURE_SURFACES];
	unsigned int coded_off[AVE_FIXTURE_SURFACES];
	unsigned int coded_hdr_off[AVE_FIXTURE_SURFACES];
	dma_addr_t src_nbr_info[4];
	dma_addr_t src_nbr_pixel[4];
	dma_addr_t src_nbr_data[4];
	dma_addr_t src_nbr_fwdata[4];
	dma_addr_t ec_addr[4][4];
	u32 ec_sz1;
	u32 ec_sz2;
	u32 ec_rows;
	dma_addr_t lfs_res[4];
	dma_addr_t lrs_res[4];
	unsigned int hevc_aux_off;
	bool cabac;
};

struct apple_ave {
	struct device *dev;
	void __iomem *mbox;
	void __iomem *coproc;
	void *fw_data_map;
	void *fw_data_backup;
	struct ave_v26_bufs v26;
	size_t fw_data_len;
	bool abi_v26;
	u8 *boot;
	dma_addr_t boot_dma;
	u8 *work;
	dma_addr_t work_dma;
	void *extra;
	dma_addr_t extra_dma;
	u32 extra_bytes;
	struct ave_scratch scratch;
	struct ave_scratch pictures;
	u64 local;
	unsigned int host_index;
	unsigned int reply_index;
	struct v4l2_device v4l2;
	struct video_device video;
	struct v4l2_m2m_dev *m2m;
	struct mutex lock;
	struct ave_context *owner;
	bool firmware_ready;
	bool firmware_failed;
};

struct ave_context {
	struct v4l2_fh fh;
	struct v4l2_ctrl_handler controls;
	struct v4l2_ctrl *h264_profile;
	struct v4l2_ctrl *h264_level;
	struct v4l2_ctrl *hevc_profile;
	const struct ave_avc_format *format;
	const struct ave_hevc_format *hevc_format;
	struct apple_ave *ave;
	struct work_struct encode_work;
	struct mutex state_lock;
	u32 codec;
	u32 frame;
	bool failed;
};

static int ave_check_resident_firmware(struct apple_ave *ave)
{
	struct device *dev = ave->dev;
	struct iommu_domain *domain = iommu_get_domain_for_dev(dev);
	struct iommu_resv_region *region;
	unsigned int verified = 0;
	phys_addr_t data_phys = 0;
	size_t data_len = 0;
	LIST_HEAD(regions);
	int ret = 0;

	if (!domain)
		return -ENODEV;

	iommu_get_resv_regions(dev, &regions);
	list_for_each_entry(region, &regions, list) {
		size_t offset;

		if (region->type != IOMMU_RESV_TRANSLATED)
			continue;

		if (!IS_ALIGNED(region->start | region->dva | region->length, PAGE_SIZE) ||
		    !region->length) {
			ret = -EINVAL;
			break;
		}

		for (offset = 0; offset < region->length; offset += PAGE_SIZE) {
			if (iommu_iova_to_phys(domain, region->dva + offset) !=
			    region->start + offset) {
				ret = -EFAULT;
				goto out;
			}
		}
		if (verified == 1) {
			data_phys = region->start;
			data_len = region->length;
		}
		verified++;
	}

	if (!ret && verified < 2)
		ret = -ENODEV;
out:
	iommu_put_resv_regions(dev, &regions);
	if (ret)
		return ret;

	if (data_len) {
		ave->fw_data_map = devm_memremap(dev, data_phys, data_len, MEMREMAP_WC);
		if (IS_ERR(ave->fw_data_map)) {
			ret = PTR_ERR(ave->fw_data_map);
			ave->fw_data_map = NULL;
			return ret;
		}
		ave->fw_data_backup = vzalloc(data_len);
		if (!ave->fw_data_backup)
			return -ENOMEM;
		memcpy(ave->fw_data_backup, ave->fw_data_map, data_len);
		ave->fw_data_len = data_len;
	}
	return 0;
}

static void ave_init_ring(struct apple_ave *ave, unsigned int index,
			  const char *name, unsigned int ring,
			  unsigned int slots, unsigned int irq)
{
	u8 *header = ave->boot + AVE_RING_HEADERS + index * AVE_RING_HEADER_BYTES;
	struct ave_slot *slot = (void *)(ave->boot + ring);
	unsigned int i;

	memcpy(header, name, strlen(name) + 1);
	put_unaligned_le32(index, header + 0x40);
	put_unaligned_le32(irq, header + 0x44);
	put_unaligned_le32(slots, header + 0x48);
	put_unaligned_le64(ave->local + ring, header + 0x4c);
	for (i = 0; i < slots; i++)
		slot[i].address = cpu_to_le64(AVE_SLOT_OWNED);
}

static int ave_wait_boot_irq(struct apple_ave *ave)
{
	u32 pending;
	int ret;

	ret = readl_poll_timeout(ave->mbox + AVE_MBOX_PENDING, pending,
				pending & AVE_BOOT_IRQ, AVE_POLL_US, AVE_TIMEOUT_US);
	if (!ret)
		writel(AVE_BOOT_IRQ, ave->mbox + AVE_MBOX_PENDING);
	return ret;
}

static int ave_boot(struct apple_ave *ave, dma_addr_t work_dma)
{
	u8 *extra_header = ave->boot + 0xc8;
	u32 value, local, extra_bytes;
	int ret;

	put_unaligned_le64(0x1b00000000, ave->boot);
	put_unaligned_le64(0x100000001, ave->boot + 0x08);
	put_unaligned_le64(1, ave->boot + 0x10);
	put_unaligned_le64(work_dma, ave->boot + 0x20);
	put_unaligned_le64(AVE_WORK_BYTES, ave->boot + 0x28);
	put_unaligned_le64(0x77, ave->boot + 0x30);
	dma_wmb();

	writel(1, ave->mbox + AVE_MBOX_IRQ_GATE);
	writel(0, ave->mbox + AVE_MBOX_IRQ_GATE);
	writel(AVE_BOOT_MAGIC, ave->mbox + AVE_MBOX_SCRATCH(0));
	writel(lower_32_bits(ave->boot_dma), ave->mbox + AVE_MBOX_SCRATCH(1));
	writel(upper_32_bits(ave->boot_dma), ave->mbox + AVE_MBOX_SCRATCH(2));
	writel(1, ave->coproc + 0x600808);
	writel(0, ave->coproc + AVE_COPROC_RUN);
	writel(SZ_64K, ave->coproc + 0x600400);
	writel(AVE_COPROC_RUN_ENABLE, ave->coproc + AVE_COPROC_RUN);

	ret = readl_poll_timeout(ave->mbox + AVE_MBOX_SCRATCH(0), value,
				value > 0 && value < 32, AVE_POLL_US, AVE_TIMEOUT_US);
	if (ret)
		return dev_err_probe(ave->dev, ret, "firmware parameters timed out\n");

	extra_bytes = readl(ave->mbox + AVE_MBOX_SCRATCH(3));
	if (!extra_bytes || extra_bytes > SZ_16M || !IS_ALIGNED(extra_bytes, PAGE_SIZE))
		return -EPROTO;
	if (!ave->extra) {
		ave->extra = dmam_alloc_coherent(ave->dev, extra_bytes, &ave->extra_dma,
						 GFP_KERNEL);
		if (!ave->extra)
			return -ENOMEM;
		ave->extra_bytes = extra_bytes;
	} else if (ave->extra_bytes != extra_bytes) {
		return -EPROTO;
	} else {
		memset(ave->extra, 0, extra_bytes);
	}

	ret = ave_wait_boot_irq(ave);
	if (ret)
		return ret;

	writel(9, ave->mbox + AVE_MBOX_SCRATCH(4));
	writel(0, ave->mbox + AVE_MBOX_SCRATCH(5));
	writel(lower_32_bits(ave->boot_dma), ave->mbox + AVE_MBOX_SCRATCH(0));
	writel(upper_32_bits(ave->boot_dma), ave->mbox + AVE_MBOX_SCRATCH(1));
	writel(AVE_BOOT_BYTES, ave->mbox + AVE_MBOX_SCRATCH(2));
	writel(0, ave->mbox + AVE_MBOX_SCRATCH(3));
	writel(AVE_BOOT_IRQ, ave->mbox + AVE_MBOX_DOORBELL);

	ret = ave_wait_boot_irq(ave);
	if (ret)
		return ret;
	ret = readl_poll_timeout(ave->mbox + AVE_MBOX_SCRATCH(0), local,
				local >= AVE_LOCAL_MIN && local <= AVE_LOCAL_LIMIT - AVE_BOOT_BYTES,
				AVE_POLL_US, AVE_TIMEOUT_US);
	if (ret || readl(ave->mbox + AVE_MBOX_SCRATCH(1)) != U32_MAX)
		return -EPROTO;
	ave->local = 0xffffffff00000000 | local;

	put_unaligned_le64(ave->local + AVE_RING_HEADERS, extra_header);
	put_unaligned_le64(ave->local + AVE_REPLY_START, extra_header + 0x08);
	put_unaligned_le32(0x10000, extra_header + 0x10);
	put_unaligned_le64(ave->extra_dma, extra_header + 0x14);
	put_unaligned_le32(extra_bytes, extra_header + 0x1c);
	put_unaligned_le32(0x1b, extra_header + 0x20);
	put_unaligned_le32(0, extra_header + 0x24);
	dma_wmb();
	writel(local + 0xc0, ave->mbox + AVE_MBOX_SCRATCH(0));
	writel(U32_MAX, ave->mbox + AVE_MBOX_SCRATCH(1));
	writel(0, ave->mbox + AVE_MBOX_SCRATCH(2));
	writel(0, ave->mbox + AVE_MBOX_SCRATCH(3));
	writel(AVE_BOOT_IRQ, ave->mbox + AVE_MBOX_DOORBELL);

	ret = ave_wait_boot_irq(ave);
	if (ret)
		return ret;

	ave_init_ring(ave, 0, "IO", AVE_RING_HOST, AVE_HOST_SLOTS, 1);
	ave_init_ring(ave, 1, "IO_T2H", AVE_RING_REPLY, AVE_REPLY_SLOTS, 3);
	dma_wmb();
	writel(AVE_BOOT_MAGIC, ave->mbox + AVE_MBOX_SCRATCH(3));
	ret = readl_poll_timeout(ave->mbox + AVE_MBOX_SCRATCH(3), value,
				!value, AVE_POLL_US, AVE_TIMEOUT_US);
	if (ret)
		return ret;

	return readl_poll_timeout(ave->mbox + AVE_MBOX_STATUS, value,
				  value == 1, AVE_POLL_US, AVE_TIMEOUT_US);
}

/* The bring-up transport holds at most one outstanding request. */
static int ave_exchange(struct apple_ave *ave, unsigned int request_offset,
			unsigned int request_bytes, u32 operation, u32 session)
{
	struct ave_slot *host_ring = (void *)(ave->boot + AVE_RING_HOST);
	struct ave_slot *reply_ring = (void *)(ave->boot + AVE_RING_REPLY);
	struct ave_slot *host = &host_ring[ave->host_index];
	struct ave_slot *reply = &reply_ring[ave->reply_index];
	const u8 *response;
	unsigned int reply_bytes = operation == AVE_OP_ENCODE ?
				   AVE_FRAME_REPLY_BYTES : AVE_CONTROL_REPLY_BYTES;
	u64 pointer, offset, length;
	s32 status;
	int ret;

	if (!(le64_to_cpu(READ_ONCE(host->address)) & AVE_SLOT_OWNED))
		return -EBUSY;

	host->length = cpu_to_le64(request_bytes);
	dma_wmb();
	WRITE_ONCE(host->address, cpu_to_le64(ave->local + request_offset));
	writel(AVE_HOST_IRQ, ave->mbox + AVE_MBOX_DOORBELL);
	ave->host_index = (ave->host_index + 1) % AVE_HOST_SLOTS;

	ret = read_poll_timeout(le64_to_cpu, pointer, !(pointer & AVE_SLOT_OWNED),
				AVE_POLL_US, AVE_TIMEOUT_US, false, READ_ONCE(reply->address));
	if (ret) {
		dev_err(ave->dev, "firmware operation %u timed out, status=%#x\n",
			operation, readl(ave->mbox + AVE_MBOX_STATUS));
		return ret;
	}

	dma_rmb();
	length = le64_to_cpu(reply->length);
	offset = pointer - ave->local;
	if (length != reply_bytes || offset < AVE_REPLY_START ||
	    offset > AVE_REPLY_END - reply_bytes)
		return -EPROTO;
	response = ave->boot + offset;
	if (get_unaligned_le32(response) != operation ||
	    get_unaligned_le32(response + 0x10) != session)
		return -EPROTO;
	status = get_unaligned_le32(response + 0x40);

	writel(AVE_HOST_IRQ | AVE_REPLY_IRQ, ave->mbox + AVE_MBOX_PENDING);
	WRITE_ONCE(reply->address, cpu_to_le64(pointer | AVE_SLOT_OWNED));
	dma_wmb();
	writel(AVE_REPLY_IRQ, ave->mbox + AVE_MBOX_DOORBELL);
	ave->reply_index = (ave->reply_index + 1) % AVE_REPLY_SLOTS;
	if (status) {
		dev_err(ave->dev, "firmware operation %u returned %d\n", operation, status);
		return -EREMOTEIO;
	}
	return 0;
}

static int ave_initialize(struct apple_ave *ave)
{
	u8 *request = ave->boot + 0x140;

	memset(request, 0, 0x78);
	put_unaligned_le32(AVE_OP_INITIALIZE, request);
	put_unaligned_le32(U32_MAX, request + 0x20);
	put_unaligned_le32(3000000, request + 0x30);
	put_unaligned_le64(get_cycles(), request + 0x38);
	put_unaligned_le32(0x10100, request + 0x48);
	put_unaligned_le32(0x24, request + 0x60);
	if (ave->abi_v26) {
		put_unaligned_le64(ave->work_dma, request + 0x68);
		put_unaligned_le32(AVE_WORK_BYTES, request + 0x70);
	}
	return ave_exchange(ave, 0x140, 0x78, AVE_OP_INITIALIZE, 0);
}

static u32 ave_session(u32 codec)
{
	return codec == AVE_CODEC_HEVC ? AVE_HEVC_FIXTURE_SESSION : AVE_FIXTURE_SESSION;
}

static void ave_command(u8 *request, u32 codec, u32 operation, u32 sequence, u64 timestamp)
{
	put_unaligned_le32(operation, request);
	put_unaligned_le32(sequence, request + 0x08);
	put_unaligned_le32(ave_session(codec), request + 0x10);
	put_unaligned_le32(1, request + 0x18);
	put_unaligned_le32(codec, request + 0x1c);
	put_unaligned_le32(operation, request + 0x20);
	put_unaligned_le32(200, request + 0x24);
	put_unaligned_le32(54, request + 0x28);
	put_unaligned_le32(480, request + 0x2c);
	put_unaligned_le32(0x5a06e00, request + 0x30);
	put_unaligned_le64(timestamp, request + 0x38);
}

static void ave_set_buffer_descriptor(u8 *descriptor, dma_addr_t address, u32 bytes, u32 stride)
{
	put_unaligned_le64(address, descriptor);
	put_unaligned_le32(bytes, descriptor + 8);
	put_unaligned_le32(stride, descriptor + 12);
}

static unsigned int ave_add_fixture_buffer(struct ave_scratch *scratch,
					  u8 *descriptor, u32 bytes, u32 stride)
{
	unsigned int offset = scratch->used;

	ave_set_buffer_descriptor(descriptor, scratch->dma + offset, bytes, stride);
	scratch->used += ALIGN(bytes, SZ_16K);
	return offset;
}

static void ave_add_reconstruction(struct ave_scratch *scratch, u8 *descriptor,
				   u32 luma_bytes, u32 chroma_bytes,
				   u32 luma_metadata_bytes, u32 chroma_metadata_bytes)
{
	dma_addr_t luma_metadata = scratch->dma + scratch->used;
	dma_addr_t chroma_metadata = luma_metadata + luma_metadata_bytes;
	dma_addr_t luma = chroma_metadata + chroma_metadata_bytes;
	dma_addr_t chroma = luma + luma_bytes;
	u32 bytes = luma_metadata_bytes + chroma_metadata_bytes + luma_bytes + chroma_bytes;

	/* Each surface packs both metadata blocks before its contiguous planes. */
	ave_set_buffer_descriptor(descriptor, luma, luma_bytes, 0);
	ave_set_buffer_descriptor(descriptor + 0x10, luma_metadata, luma_metadata_bytes, 0);
	ave_set_buffer_descriptor(descriptor + 0x20, chroma, chroma_bytes, 0);
	ave_set_buffer_descriptor(descriptor + 0x30, chroma_metadata, chroma_metadata_bytes, 0);
	scratch->used += ALIGN(bytes, SZ_16K);
}

static void ave_avc_set_profile(u8 *request, u32 profile)
{
	static const struct {
		u8 idc;
		u8 selector;
		u8 references;
		u8 constraints;
	} profiles[] = {
		[V4L2_MPEG_VIDEO_H264_PROFILE_BASELINE] = { 66, 2, 1 },
		[V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_BASELINE] = { 66, 2, 1, 3 },
		[V4L2_MPEG_VIDEO_H264_PROFILE_MAIN] = { 77, 4, 4 },
		[V4L2_MPEG_VIDEO_H264_PROFILE_HIGH] = { 100, 6, 4 },
		[V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_HIGH] = { 100, 6, 1, 0x30 },
	};
	bool baseline = profiles[profile].idc == 66;
	bool high = profiles[profile].idc == 100;
	u32 references = profiles[profile].references;

	put_unaligned_le32(profiles[profile].idc, request + 0x3a98);
	put_unaligned_le32(profiles[profile].selector, request + 0x37b0);
	put_unaligned_le32(profiles[profile].constraints, request + 0x37b4);
	put_unaligned_le16(references, request + 0x37d0);
	put_unaligned_le32(!baseline, request + 0x380c);
	put_unaligned_le32(1 | (high ? BIT(24) : 0), request + 0x3820);
	put_unaligned_le32(high ? BIT(8) : 0, request + 0x3b0c);
	put_unaligned_le32(references << 16, request + 0x3abc);
	if (baseline) {
		put_unaligned_le32(0x200, request + 0x36d0);
		put_unaligned_le32(0, request + 0x36e0);
		put_unaligned_le32(1, request + 0x36e4);
		put_unaligned_le32(0, request + 0x3af8);
	}
	if (profile == V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_BASELINE)
		put_unaligned_le32(BIT(16) | BIT(24) | 66, request + 0x3a98);
	else if (profile == V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_HIGH)
		put_unaligned_le32(BIT(16) | BIT(24), request + 0x3a9c);
}

static void ave_configure_buffers(u8 *request, struct ave_scratch *scratch,
				  const struct ave_avc_format *avc,
				  const struct ave_hevc_format *hevc)
{
	const u16 surface_array[] = { 0x920, 0xb08, 0xdc0 };
	const u32 surface_bytes[] = { hevc ? hevc->coded_bytes : avc->coded_bytes,
				    SZ_64K, hevc ? SZ_16K : SZ_32K };
	const u16 bank[] = { 0x1bb8, 0x1db8 };
	const unsigned int entries = hevc ? 2 : 4;
	const bool monochrome = hevc && hevc->chroma == AVE_HEVC_MONOCHROME;
	const u32 recon_luma_bytes = avc ? avc->recon_luma_bytes : hevc->ten_bit ? 0xf000 : 0xc000;
	const u32 recon_chroma_bytes = avc ? avc->recon_chroma_bytes : hevc->recon_chroma_bytes;
	unsigned int i, j;

	ave_add_fixture_buffer(scratch, request + 0x48,
			       hevc ? hevc->workspace_bytes : avc->workspace_bytes, 0);
	if (hevc) {
		put_unaligned_le32(2, request + 0x68);
		ave_add_fixture_buffer(scratch, request + 0x70, SZ_16K, 0);
		ave_add_fixture_buffer(scratch, request + 0x80, SZ_16K, 0);
	}
	put_unaligned_le32(2, request + 0x90);
	put_unaligned_le32(AVE_FIXTURE_SURFACES, request + 0x94);
	put_unaligned_le32(AVE_FIXTURE_SURFACES, request + 0x918);
	put_unaligned_le32(AVE_FIXTURE_SURFACES, request + 0xb00);
	put_unaligned_le32(2, request + 0xdb8);
	put_unaligned_le32(AVE_FIXTURE_SURFACES, request + 0xdbc);
	put_unaligned_le32(2, request + 0xfe0);
	put_unaligned_le32(AVE_FIXTURE_SURFACES, request + 0xfe4);

	for (i = 0; i < AVE_FIXTURE_SURFACES; i++)
		ave_add_reconstruction(scratch, request + 0x98 + i * 0x40,
				       recon_luma_bytes, recon_chroma_bytes,
				       avc ? avc->recon_luma_metadata_bytes : SZ_2K,
				       avc ? avc->recon_chroma_metadata_bytes :
					     hevc->recon_chroma_metadata_bytes);
	for (i = 0; i < ARRAY_SIZE(surface_array); i++)
		for (j = 0; j < AVE_FIXTURE_SURFACES; j++)
			ave_add_fixture_buffer(scratch, request + surface_array[i] + j * 0x10,
					       surface_bytes[i], 0);
	for (i = 0; i < AVE_FIXTURE_SURFACES; i++) {
		u8 *descriptor = request + 0xfe8 + i * 0x40;

		put_unaligned_le64(scratch->dma + scratch->used, descriptor + 0x10);
		ave_add_fixture_buffer(scratch, descriptor,
				       avc ? avc->paired_bytes : monochrome ? 0xc00 : 0x1800, 0);
	}

	put_unaligned_le32(1, request + 0x1868);
	ave_add_fixture_buffer(scratch, request + 0x1870, SZ_32K, 0);
	for (i = 0; i < 3; i++) {
		u8 *group = request + 0x19b8 + i * 0x48;

		put_unaligned_le32(1, group);
		ave_add_fixture_buffer(scratch, group + 8,
				       avc && i == 1 ? avc->group1_bytes : SZ_16K, 0);
	}

	put_unaligned_le32(4, request + 0x1bb0);
	put_unaligned_le32(2 * entries, request + 0x1bb4);
	for (i = 0; i < ARRAY_SIZE(bank); i++)
		for (j = 0; j < entries; j++) {
			u8 *descriptor = request + bank[i] + j * 0x20;

			if (hevc) {
				dma_addr_t address = scratch->dma + scratch->used;
				u32 bank_bytes = hevc->bank_bytes;

				ave_set_buffer_descriptor(descriptor, address, bank_bytes, 0);
				ave_set_buffer_descriptor(descriptor + 0x10,
							  address + bank_bytes, 0x100, 0);
				scratch->used += ALIGN(bank_bytes + 0x100, SZ_16K);
			} else {
				ave_add_fixture_buffer(scratch, descriptor, avc->bank_bytes, 0);
				ave_add_fixture_buffer(scratch, descriptor + 0x10, 0x100, 0);
			}
		}
}

static void ave_set_fixed_rate(u8 *request)
{
	put_unaligned_le32(400000, request + 0x3618);
	put_unaligned_le32(26, request + 0x3620);
	put_unaligned_le32(26, request + 0x3624);
	put_unaligned_le32(26, request + 0x3628);
	put_unaligned_le32(AVE_FIXTURE_FPS, request + 0x36e8);
}

static void ave_avc_fixture_configure(u8 *request, struct ave_scratch *scratch,
				      const struct ave_avc_format *format, u32 profile)
{
	/* Geometry, rate control, SPS and PPS for the measured NV12 fixture. */
	static const struct ave_word controls[] = {
		{ 0x31f0, SZ_4K }, { 0x31f8, 2 }, { 0x3204, U32_MAX }, { 0x320c, AVE_FIXTURE_FPS },
		{ 0x321c, 54 },
		{ 0x3234, 8 }, { 0x3248, 1 }, { 0x324c, 1 }, { 0x3250, 1 }, { 0x3254, 1 },
		{ 0x3258, 1 }, { 0x325c, U32_MAX }, { 0x3298, 1 },
		{ 0x35e8, BIT(16) }, { 0x35f4, 925 }, { 0x35f8, 24 }, { 0x3600, AVE_FIXTURE_FPS },
		{ 0x3614, 1 }, { 0x37c0, 1 },
		{ 0x37c4, 0x80800 }, { 0x37cc, 0x60005 },
		{ 0x37e0, 0x20100 }, { 0x37e4, 0x20002 },
		{ 0x3810, 0x1010100 }, { 0x3814, 0x1a1a0000 },
		{ 0x382c, 499 }, { 0x3834, 0x100 },
		{ 0x3838, 1 }, { 0x383c, 8 }, { 0x3848, 0x100 }, { 0x3860, 1 },
		{ 0x3864, 4 }, { 0x3874, 21 },
		{ 0x3aa4, 1 }, { 0x3ab0, 0x20001 },
		{ 0x3ac4, 0x10001 }, { 0x3b1c, 1 },
	};
	static const struct ave_word high_chroma_controls[] = {
		{ 0x37d8, BIT(24) }, { 0x37dc, 5 },
		{ 0x3818, 0xf3f3f300 }, { 0x381c, 0xf3f3f3f3 },
		{ 0x3824, 0xf3f30000 }, { 0x3828, 0xf3f3f3f3 },
		{ 0x3884, 1 }, { 0x393c, 8 },
		{ 0x3ad0, BIT(24) }, { 0x3ad4, 5 }, { 0x3ad8, 0x20100 }, { 0x3adc, 0x20002 },
		{ 0x3af8, 0x100 }, { 0x3b00, 0xf3000000 }, { 0x3b04, 0xf3f3f3f3 },
		{ 0x3b08, 0x1f3f3 }, { 0x3b10, 0xf3f3f3f3 }, { 0x3b14, 0x1f3f3f3 },
	};
	unsigned int i;

	for (i = 0; i < ARRAY_SIZE(controls); i++)
		put_unaligned_le32(controls[i].value, request + controls[i].offset);
	ave_set_fixed_rate(request);
	ave_avc_set_profile(request, format->v4l2_profile ? V4L2_MPEG_VIDEO_H264_PROFILE_HIGH :
							    profile);
	put_unaligned_le32(format->width, request + 0x322c);
	put_unaligned_le32(format->height, request + 0x3230);
	put_unaligned_le32(format->height, request + 0x32a0);
	put_unaligned_le32(format->level_selector, request + 0x37b8);
	put_unaligned_le16(format->width / 16, request + 0x37d2);
	put_unaligned_le32(0x1010000 | (format->height / 16), request + 0x37d4);
	put_unaligned_le32(format->level_idc, request + 0x3aa0);
	put_unaligned_le16(format->width / 16 - 1, request + 0x3ac0);
	put_unaligned_le16(format->height / 16 - 1, request + 0x3ac2);
	if (format->v4l2_profile) {
		bool is_444 = format->pixelformat == V4L2_PIX_FMT_NV24;
		unsigned int chroma_idc = is_444 ? 3 : 2;

		for (i = 0; i < ARRAY_SIZE(high_chroma_controls); i++)
			put_unaligned_le32(high_chroma_controls[i].value,
					   request + high_chroma_controls[i].offset);
		put_unaligned_le32(is_444 ? 9 : 8, request + 0x37b0);
		put_unaligned_le32(chroma_idc, request + 0x37c0);
		put_unaligned_le32(chroma_idc, request + 0x3838);
		put_unaligned_le32(is_444 ? 244 : 122, request + 0x3a98);
		put_unaligned_le32(chroma_idc, request + 0x3aa4);
	}

	ave_configure_buffers(request, scratch, format, NULL);
}

static void ave_v26_calc_recon_sizes(bool is_hevc, u32 width, u32 height,
				     u32 bitdepth, u32 chroma_fmt,
				     u32 *luma_data, u32 *luma_meta,
				     u32 *chroma_data, u32 *chroma_meta)
{
	u32 tw = (width + (is_hevc ? 37 : 35)) >> 5;
	u32 th = (height + 35) >> 5;
	u32 tile_y = bitdepth == 8 ? 1024 : 1280;

	*luma_data = tw * th * tile_y;
	*luma_meta = ALIGN(32U * roundup_pow_of_two(tw) * roundup_pow_of_two(th), 128);
	if (!chroma_fmt) {
		*chroma_data = 0;
		*chroma_meta = 0;
		return;
	}
	{
		u32 pad = is_hevc ? 17 : 19;
		u32 cw = ((width >> (chroma_fmt < 3 ? 1 : 0)) + pad) >> 4;
		u32 ch = ((height >> (chroma_fmt == 1 ? 1 : 0)) + pad) >> 4;
		u32 tile_c = bitdepth == 8 ? 512 : 640;

		*chroma_data = cw * ch * tile_c;
		*chroma_meta = ALIGN(8U * roundup_pow_of_two(cw) * roundup_pow_of_two(ch), 128);
	}
}

static void ave_v26_configure_buffers(struct apple_ave *ave, u8 *request,
				      struct ave_scratch *scratch,
				      const struct ave_avc_format *avc,
				      const struct ave_hevc_format *hevc)
{
	struct ave_v26_bufs *v26 = &ave->v26;
	u8 *bufset = request + 0x390;
	const u32 coded_bytes = hevc ? hevc->coded_bytes : avc->coded_bytes;
	const u32 workspace_bytes = max_t(u32, hevc ? hevc->workspace_bytes : avc->workspace_bytes,
					  0x180000U);
	const u32 width = hevc ? AVE_FIXTURE_WIDTH : avc->width;
	const u32 height = hevc ? AVE_FIXTURE_HEIGHT : avc->height;
	const u32 bitdepth = (hevc && hevc->ten_bit) ? 10 : 8;
	const u32 chroma_fmt = hevc ? hevc->chroma :
			       avc->pixelformat == V4L2_PIX_FMT_NV24 ? 3 :
			       avc->pixelformat == V4L2_PIX_FMT_NV16 ? 2 : 1;
	const u32 bank_bytes = hevc ? hevc->bank_bytes : avc->bank_bytes;
	const unsigned int ec_rows = hevc ? 2 : 4;
	u32 recon_luma_bytes, recon_luma_meta, recon_chroma_bytes, recon_chroma_meta;
	unsigned int i, j;

	ave_v26_calc_recon_sizes(!!hevc, width, height, bitdepth, chroma_fmt,
				 &recon_luma_bytes, &recon_luma_meta,
				 &recon_chroma_bytes, &recon_chroma_meta);

	memset(v26, 0, sizeof(*v26));
	v26->ec_rows = ec_rows;
	v26->ec_sz1 = bank_bytes;
	v26->ec_sz2 = 0x100;

	ave_add_fixture_buffer(scratch, request + 0x48, workspace_bytes, 0);

	/* Reconstructed reference surfaces */
	for (i = 0; i < AVE_FIXTURE_SURFACES; i++) {
		dma_addr_t meta = scratch->dma + scratch->used;
		dma_addr_t cmeta = meta + recon_luma_meta;
		dma_addr_t ldata = cmeta + recon_chroma_meta;
		dma_addr_t cdata = ldata + recon_luma_bytes;
		u32 total = recon_luma_meta + recon_chroma_meta +
			    recon_luma_bytes + recon_chroma_bytes;
		u8 *desc = bufset + i * 0x20;

		v26->dpb_luma_meta[i] = meta;
		v26->dpb_chroma_meta[i] = recon_chroma_meta ? cmeta : 0;
		v26->dpb_luma_data[i] = ldata;
		v26->dpb_chroma_data[i] = recon_chroma_bytes ? cdata : 0;
		put_unaligned_le64(ldata, desc);
		put_unaligned_le32(recon_luma_bytes, desc + 8);
		put_unaligned_le64(meta, desc + 16);
		put_unaligned_le32(recon_luma_meta, desc + 24);
		scratch->used += ALIGN(total, SZ_16K);
	}

	/* Low-resolution reference surfaces */
	for (i = 0; i < AVE_FIXTURE_SURFACES; i++) {
		dma_addr_t base = scratch->dma + scratch->used;
		u32 meta_sz = SZ_2K;
		u32 data_sz = SZ_32K;
		u8 *desc = bufset + 0x440 + i * 0x20;

		v26->lfs_meta[i] = base;
		v26->lfs_data[i] = base + meta_sz;
		put_unaligned_le64(base + meta_sz, desc);
		put_unaligned_le32(data_sz, desc + 8);
		put_unaligned_le64(base, desc + 16);
		put_unaligned_le32(meta_sz, desc + 24);
		scratch->used += ALIGN(meta_sz + data_sz, SZ_16K);
	}

	/* Per-surface rate-control and static-area buffers */
	for (i = 0; i < AVE_FIXTURE_SURFACES; i++) {
		ave_add_fixture_buffer(scratch, bufset + 0x880 + i * 0x10, SZ_16K, 0);
		ave_add_fixture_buffer(scratch, bufset + 0x920 + i * 0x10, SZ_16K, 0);
	}

	/* Coded bitstream, transcode, and sideband header buffers */
	for (i = 0; i < AVE_FIXTURE_SURFACES; i++) {
		v26->coded_off[i] = ave_add_fixture_buffer(scratch, bufset + 0x9c0 + i * 0x10,
							   coded_bytes, 0);
		v26->coded_hdr_off[i] = ave_add_fixture_buffer(scratch, bufset + 0xbc0 + i * 0x10,
							       SZ_64K, 0);
	}
	for (i = 0; i < 2; i++)
		ave_add_fixture_buffer(scratch, bufset + 0xba0 + i * 0x10, coded_bytes, 0);

	/* Colocated motion vector buffers */
	for (i = 0; i < AVE_FIXTURE_SURFACES; i++) {
		unsigned int off = ave_add_fixture_buffer(scratch, bufset + 0xda0 + i * 0x10,
							  hevc ? SZ_16K : SZ_32K, 0);
		v26->coloc[i] = scratch->dma + off;
	}

	/* Neighbor information and pixel line buffers */
	for (i = 0; i < 4; i++) {
		v26->src_nbr_info[i] = scratch->dma +
			ave_add_fixture_buffer(scratch, bufset + 0xfc0 + i * 0x10, SZ_16K, 0);
		v26->src_nbr_pixel[i] = scratch->dma +
			ave_add_fixture_buffer(scratch, bufset + 0x1000 + i * 0x10, SZ_32K, 0);
		v26->src_nbr_data[i] = scratch->dma +
			ave_add_fixture_buffer(scratch, bufset + 0x1040 + i * 0x10, SZ_16K, 0);
		v26->src_nbr_fwdata[i] = scratch->dma +
			ave_add_fixture_buffer(scratch, bufset + 0x21b0 + i * 0x10, SZ_16K, 0);
	}

	/* Entropy coding scratch banks */
	for (i = 0; i < ec_rows; i++) {
		for (j = 0; j < 4; j++) {
			dma_addr_t addr = scratch->dma + scratch->used;
			u8 *desc = bufset + 0x1080 + i * 0x80 + j * 0x20;

			v26->ec_addr[i][j] = addr;
			put_unaligned_le64(addr, desc);
			put_unaligned_le32(bank_bytes, desc + 8);
			put_unaligned_le64(addr + bank_bytes, desc + 16);
			put_unaligned_le32(0x100, desc + 24);
			scratch->used += ALIGN(bank_bytes + 0x100, SZ_16K);
		}
	}

	/* Low-resolution motion estimation result buffers */
	for (i = 0; i < 4; i++) {
		v26->lfs_res[i] = scratch->dma +
			ave_add_fixture_buffer(scratch, bufset + 0x1880 + i * 0x10, SZ_16K, 0);
		v26->lrs_res[i] = scratch->dma +
			ave_add_fixture_buffer(scratch, bufset + 0x18c0 + i * 0x10, SZ_16K, 0);
	}

	/* Hardware statistics output buffers */
	for (i = 0; i < 7; i++) {
		dma_addr_t addr = scratch->dma + scratch->used;
		u8 *desc = bufset + 0x1900 + i * 0x40;

		for (j = 0; j < 4; j++) {
			put_unaligned_le64(addr + j * SZ_16K, desc + j * 0x10);
			put_unaligned_le32(SZ_16K, desc + j * 0x10 + 8);
		}
		scratch->used += SZ_64K;
	}

	/* Auxiliary motion and macroblock control buffers */
	ave_add_fixture_buffer(scratch, bufset + 0x1d80, SZ_16K, 0);
	for (i = 0; i < 2; i++)
		ave_add_fixture_buffer(scratch, bufset + 0x2190 + i * 0x10, SZ_16K, 0);

	if (hevc) {
		v26->hevc_aux_off = scratch->used;
		scratch->used += SZ_256K;
	}
}

static void ave_v26_avc_configure(struct apple_ave *ave, u8 *request,
				  struct ave_scratch *scratch,
				  const struct ave_avc_format *format, u32 profile)
{
	static const struct {
		u8 selector;
		u8 references;
		bool baseline;
		bool high;
	} profiles[] = {
		[V4L2_MPEG_VIDEO_H264_PROFILE_BASELINE] = { 2, 1, true, false },
		[V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_BASELINE] = { 2, 1, true, false },
		[V4L2_MPEG_VIDEO_H264_PROFILE_MAIN] = { 4, 4, false, false },
		[V4L2_MPEG_VIDEO_H264_PROFILE_HIGH] = { 6, 4, false, true },
		[V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_HIGH] = { 6, 1, false, true },
	};
	u32 p = format->v4l2_profile ? V4L2_MPEG_VIDEO_H264_PROFILE_HIGH : profile;
	u32 selector = profiles[p].selector;
	u32 refs = profiles[p].references;
	bool baseline = profiles[p].baseline;
	bool high = profiles[p].high;
	u32 chroma_idc = 1;

	if (format->v4l2_profile) {
		bool is_444 = format->pixelformat == V4L2_PIX_FMT_NV24;

		chroma_idc = is_444 ? 3 : 2;
		selector = is_444 ? 9 : 8;
	}

	/* Session configuration */
	put_unaligned_le32(BIT(16), request + 0x208);
	put_unaligned_le32(925, request + 0x214);
	put_unaligned_le32(24, request + 0x218);
	put_unaligned_le32(AVE_FIXTURE_FPS, request + 0x220);
	put_unaligned_le32(1, request + 0x234);
	put_unaligned_le32(400000, request + 0x238);
	put_unaligned_le32(26, request + 0x240);
	put_unaligned_le32(26, request + 0x244);
	put_unaligned_le32(26, request + 0x248);
	put_unaligned_le32(10, request + 0x298);
	put_unaligned_le32(51, request + 0x29c);
	put_unaligned_le32(1, request + 0x2a8);
	put_unaligned_le32(29, request + 0x2ac);
	put_unaligned_le32(0, request + 0x2b0);
	put_unaligned_le32(1, request + 0x2b4);
	put_unaligned_le32(1, request + 0x2d0);
	put_unaligned_le32(1, request + 0x2e4);
	put_unaligned_le32(1, request + 0x2e8);
	put_unaligned_le32(1, request + 0x2f0);
	put_unaligned_le32(1, request + 0x2f4);

	/* Video parameters */
	put_unaligned_le32(format->width, request + 0x368);
	put_unaligned_le32(format->height, request + 0x36c);
	put_unaligned_le32(16, request + 0x384);
	put_unaligned_le32(16, request + 0x388);

	/* Encoder tuning parameters */
	put_unaligned_le16(0, request + 0x2580);
	request[0x2584] = 1;
	put_unaligned_le32(high ? 1 : 0, request + 0x2588);
	put_unaligned_le32(0x100, request + 0x2590);
	put_unaligned_le32(chroma_idc, request + 0x2594);
	put_unaligned_le32(8, request + 0x2598);
	put_unaligned_le32(refs, request + 0x259c);
	request[0x25a4] = 0;
	request[0x25a5] = 1;
	put_unaligned_le32(1, request + 0x25bc);
	put_unaligned_le32(4, request + 0x25c0);
	put_unaligned_le32(1, request + 0x25d4);
	put_unaligned_le32(chroma_idc, request + 0x26dc);
	request[0x26ea] = 1;
	put_unaligned_le32(1, request + 0x2704);
	put_unaligned_le32(1, request + 0x2708);

	/* H.264 sequence parameter set */
	put_unaligned_le32(selector, request + 0x291c + 0);
	if (p == V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_BASELINE) {
		put_unaligned_le32(1, request + 0x291c + 4);
		put_unaligned_le32(1, request + 0x291c + 8);
	} else if (p == V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_HIGH) {
		put_unaligned_le32(1, request + 0x291c + 20);
		put_unaligned_le32(1, request + 0x291c + 24);
	}
	put_unaligned_le32(format->level_selector, request + 0x291c + 28);
	put_unaligned_le32(chroma_idc, request + 0x291c + 36);
	put_unaligned_le32(12, request + 0x291c + 1056);
	put_unaligned_le32(refs, request + 0x291c + 1064);
	put_unaligned_le32(format->width / 16 - 1, request + 0x291c + 1072);
	put_unaligned_le32(format->height / 16 - 1, request + 0x291c + 1076);
	put_unaligned_le32(1, request + 0x291c + 1080);
	request[0x291c + 1196] = 1;

	/* H.264 picture parameter set */
	put_unaligned_le32(!baseline, request + 0x2fd0 + 8);
	request[0x2fd0 + 80] = 1;
	request[0x2fd0 + 83] = high;
	request[0x2fd0 + 120] = 1;

	/* Execution unit selection */
	put_unaligned_le32(0, request + 0x3154);
	put_unaligned_le32(1, request + 0x3154 + 4);
	put_unaligned_le32(0, request + 0x3154 + 8);

	ave_v26_configure_buffers(ave, request, scratch, format, NULL);
	ave->v26.cabac = !baseline;
}

static void ave_v26_hevc_set_ptl(u8 *ptl, const struct ave_hevc_format *format, int profile)
{
	bool ten_bit = format->ten_bit;
	bool mono = format->chroma == AVE_HEVC_MONOCHROME;

	put_unaligned_le32(1, ptl + 4);		/* tier = Main */
	put_unaligned_le32(2, ptl + 60);	/* level = 2.0 */
	put_unaligned_le32(0x01010001, ptl + 44);

	if (format->chroma != AVE_HEVC_420) {
		put_unaligned_le32(4, ptl + 8);		/* RExt */
		put_unaligned_le32(0, ptl + 12);
		put_unaligned_le32(1, ptl + 16);
		if (format->chroma == AVE_HEVC_444)
			put_unaligned_le32(ten_bit ? 0x101 : 0x10101, ptl + 48);
		else
			put_unaligned_le32(ten_bit ? 0x1000101 : 0x1010101, ptl + 48);
		put_unaligned_le32(mono ? 0x101 : 0, ptl + 52);
		put_unaligned_le32(1, ptl + 56);
	} else if (ten_bit) {
		put_unaligned_le32(2, ptl + 8);		/* Main 10 */
		put_unaligned_le32(0x10000, ptl + 12);
		put_unaligned_le32(0x1000101, ptl + 48);
		put_unaligned_le32(1, ptl + 52);
	} else if (profile == V4L2_MPEG_VIDEO_HEVC_PROFILE_MAIN_STILL_PICTURE) {
		put_unaligned_le32(3, ptl + 8);		/* Main Still Picture */
		put_unaligned_le32(0x1010100, ptl + 12);
		put_unaligned_le32(0x1010101, ptl + 48);
		put_unaligned_le32(1, ptl + 52);
	} else {
		put_unaligned_le32(1, ptl + 8);		/* Main */
		put_unaligned_le32(0x10100, ptl + 12);
		put_unaligned_le32(0x1010101, ptl + 48);
		put_unaligned_le32(1, ptl + 52);
	}
}

static void ave_v26_hevc_init_rps_entry(u8 *e, u32 num_neg)
{
	u32 k;

	e[0] = 0;
	put_unaligned_le32(num_neg, e + 48);
	put_unaligned_le32(0, e + 52);
	put_unaligned_le32(num_neg, e + 184);
	put_unaligned_le32(0, e + 188);
	put_unaligned_le32(num_neg, e + 352);
	for (k = 0; k < num_neg; k++) {
		e[88 + k] = 1;
		e[192 + k] = 1;
		put_unaligned_le32((u32)(-(s32)(k + 1)), e + 224 + k * 4);
		put_unaligned_le32(k + 1, e + 288 + k * 4);
	}
}

static void ave_v26_hevc_configure(struct apple_ave *ave, u8 *request,
				   struct ave_scratch *scratch,
				   const struct ave_hevc_format *format, int profile)
{
	const bool ten_bit = format->ten_bit;
	u8 *vps = request + 0x291c;
	u8 *sps = request + 0x58e8;
	u8 *pps = request + 0x95e0;
	u32 refs = 4;
	unsigned int i;

	/* Session configuration */
	put_unaligned_le32(0x100, request + 0x78);
	put_unaligned_le32(ten_bit ? 0x10040 : 0x10041, request + 0x208);
	put_unaligned_le32(10, request + 0x210);
	put_unaligned_le32(925, request + 0x214);
	put_unaligned_le32(24, request + 0x218);
	put_unaligned_le32(AVE_FIXTURE_FPS, request + 0x220);
	put_unaligned_le32(0x20000000, request + 0x228);
	put_unaligned_le32(1, request + 0x234);
	put_unaligned_le32(400000, request + 0x238);
	put_unaligned_le32(26, request + 0x240);
	put_unaligned_le32(26, request + 0x244);
	put_unaligned_le32(26, request + 0x248);
	put_unaligned_le32(10, request + 0x298);
	put_unaligned_le32(51, request + 0x29c);
	put_unaligned_le32(1, request + 0x2a8);
	put_unaligned_le32(29, request + 0x2ac);
	put_unaligned_le32(0, request + 0x2b0);
	put_unaligned_le32(1, request + 0x2b4);
	put_unaligned_le32(1, request + 0x2d0);
	put_unaligned_le32(1, request + 0x2e4);
	put_unaligned_le32(1, request + 0x2e8);
	put_unaligned_le32(1, request + 0x2f0);
	put_unaligned_le32(1, request + 0x2f4);

	/* Video parameters */
	put_unaligned_le32(AVE_FIXTURE_WIDTH, request + 0x368);
	put_unaligned_le32(AVE_FIXTURE_HEIGHT, request + 0x36c);
	put_unaligned_le32(2, request + 0x370);
	put_unaligned_le32(16, request + 0x384);
	put_unaligned_le32(16, request + 0x388);

	/* Encoder tuning parameters */
	put_unaligned_le16(3, request + 0x2580);
	request[0x2584] = 1;
	put_unaligned_le32(0x100, request + 0x2590);
	put_unaligned_le32(format->chroma, request + 0x2594);
	put_unaligned_le32(ten_bit ? 10 : 8, request + 0x2598);
	put_unaligned_le32(refs, request + 0x259c);
	request[0x25a4] = 0;
	request[0x25a5] = 1;
	put_unaligned_le32(1, request + 0x25bc);
	put_unaligned_le32(4, request + 0x25c0);
	put_unaligned_le32(1, request + 0x25cc);
	put_unaligned_le32(1, request + 0x25d4);
	request[0x25d8] = DIV_ROUND_UP(AVE_FIXTURE_HEIGHT, 32);
	put_unaligned_le32(format->chroma, request + 0x26dc);
	request[0x26ea] = 1;
	put_unaligned_le32(1, request + 0x2704);
	put_unaligned_le32(1, request + 0x2708);

	/* HEVC video parameter set */
	vps[4] = 1;
	vps[5] = 1;
	vps[16] = 1;
	ave_v26_hevc_set_ptl(vps + 20, format, profile);
	for (i = 0; i < 7; i++)
		put_unaligned_le32(refs, vps + 1308 + i * 4);
	put_unaligned_le32(1001, vps + 2428);
	put_unaligned_le32(24000, vps + 2432);

	/* HEVC sequence parameter set */
	sps[16] = 1;
	ave_v26_hevc_set_ptl(sps + 20, format, profile);
	put_unaligned_le32(format->chroma, sps + 0x1c4);
	put_unaligned_le32(AVE_FIXTURE_WIDTH, sps + 0x1cc);
	put_unaligned_le32(AVE_FIXTURE_HEIGHT, sps + 0x1d0);
	put_unaligned_le32(DIV_ROUND_UP(AVE_FIXTURE_WIDTH, 32), sps + 0x1d4);
	put_unaligned_le32(DIV_ROUND_UP(AVE_FIXTURE_HEIGHT, 32), sps + 0x1d8);
	put_unaligned_le32(ten_bit ? 2 : 0, sps + 0x1f0);
	put_unaligned_le32(ten_bit ? 2 : 0, sps + 0x1f4);
	put_unaligned_le32(7, sps + 0x1f8);
	for (i = 0; i < 7; i++)
		put_unaligned_le32(refs, sps + 0x200 + i * 4);
	put_unaligned_le32(2, sps + 0x258);
	put_unaligned_le32(3, sps + 0x260);
	put_unaligned_le32(1, sps + 0x264);
	put_unaligned_le32(1, sps + 0x26c);
	put_unaligned_le32(0x100, sps + 0x1b18);
	put_unaligned_le32(7, sps + 0x1b1c);
	put_unaligned_le32(7, sps + 0x1b20);
	put_unaligned_le32(1, sps + 0x1b24);
	put_unaligned_le32(1, sps + 0x1b2c);
	put_unaligned_le32(0x100, sps + 0x1c70);

	/* HEVC picture parameter set */
	put_unaligned_le32(1, pps + 28);
	pps[42] = 1;
	put_unaligned_le32(2, pps + 44);
	for (i = 1; i < 8; i++) {
		put_unaligned_le32(-13, pps + 48 + i * 4);
		put_unaligned_le32(-13, pps + 80 + i * 4);
	}
	pps[117] = 1;
	put_unaligned_le32(0x10000, pps + 0x884);
	pps[0x2194] = 1;

	/* Firmware parameter-set generation and execution unit selection */
	request[0x13ef8] = 1;
	put_unaligned_le32(0, request + 0x13efc);
	put_unaligned_le32(1, request + 0x13efc + 4);
	put_unaligned_le32(0, request + 0x13efc + 8);

	ave_v26_configure_buffers(ave, request, scratch, NULL, format);
}

static void ave_hevc_fixture_configure(u8 *request, struct ave_scratch *scratch,
				      const struct ave_hevc_format *format, int profile)
{
	/* Main 10 scalar controls measured with the authored P010 fixture. */
	static const struct ave_word controls[] = {
		{ 0x31f0, 0x1000 }, { 0x31f8, 0x42 }, { 0x3204, 0xffffffff },
		{ 0x320c, 0x1e }, { 0x321c, 0x36 }, { 0x322c, 0x100 },
		{ 0x3230, 0xa0 }, { 0x3234, 0xa }, { 0x3248, 0x2 },
		{ 0x324c, 0x1 }, { 0x3250, 0x1 }, { 0x3254, 0x1 },
		{ 0x3258, 0x1 }, { 0x325c, 0xffffffff }, { 0x3260, 0xffffffff },
		{ 0x3298, 0x1 }, { 0x32a0, 0xa0 }, { 0x35e8, 0x10040 },
		{ 0x35f0, 0xa }, { 0x35f4, 0x39d }, { 0x35f8, 0x18 },
		{ 0x3600, 0x1e }, { 0x3614, 0x1 },
		{ 0x37b8, 0x100 }, { 0x37bc, 0x1 }, { 0x37c0, 0xa },
		{ 0x37c4, 0x4 }, { 0x37cc, 0x100 }, { 0x37e4, 0x1 },
		{ 0x37e8, 0x4 }, { 0x37ec, 0x1 }, { 0x37f8, 0x15 },
		{ 0x37fc, 0x15 }, { 0x3800, 0x2 }, { 0x3804, 0x2 },
		{ 0x3808, 0x1 }, { 0x38c0, 0x8 }, { 0x3a20, 0x10100 },
		{ 0x3a2c, 0x1 }, { 0x3a34, 0x1 }, { 0x3a38, 0x2 },
		{ 0x3a3c, 0x10000 }, { 0x3a5c, 0x1010001 }, { 0x3a60, 0x1000101 },
		{ 0x3a64, 0x1 }, { 0x3a6c, 0x2 }, { 0x3b8c, 0x1010101 },
		{ 0x3b90, 0x1010101 }, { 0x3b94, 0x1010101 }, { 0x3b98, 0x1010101 },
		{ 0x3b9c, 0x1010101 }, { 0x3ba0, 0x1010101 }, { 0x3ba4, 0x1010101 },
		{ 0x3ba8, 0x101 }, { 0x3bbc, 0x1010101 }, { 0x3bc0, 0x101 },
		{ 0x4940, 0x4 }, { 0x4944, 0x4 }, { 0x4948, 0x4 },
		{ 0x494c, 0x4 }, { 0x4950, 0x4 }, { 0x4954, 0x4 },
		{ 0x4958, 0x4 }, { 0x495c, 0x2 }, { 0x4da0, 0x3e9 },
		{ 0x4da4, 0x5dc0 }, { 0x64fc, 0x1 }, { 0x6504, 0x1 },
		{ 0x6508, 0x2 }, { 0x650c, 0x10000 }, { 0x652c, 0x1010001 },
		{ 0x6530, 0x1000000 }, { 0x6534, 0x1 }, { 0x653c, 0x2 },
		{ 0x66b0, 0x1 }, { 0x66b8, 0x100 }, { 0x66bc, 0xa0 },
		{ 0x66c0, 0x8 }, { 0x66c4, 0x5 }, { 0x66dc, 0x2 },
		{ 0x66e0, 0x2 }, { 0x66e4, 0x7 }, { 0x66ec, 0x4 },
		{ 0x66f0, 0x4 }, { 0x66f4, 0x4 }, { 0x66f8, 0x4 },
		{ 0x66fc, 0x4 }, { 0x6700, 0x4 }, { 0x6704, 0x4 },
		{ 0x6708, 0x2 }, { 0x6744, 0x2 }, { 0x674c, 0x3 },
		{ 0x6750, 0x1 }, { 0x6758, 0x1 }, { 0x8004, 0x100 },
		{ 0x8008, 0x7 }, { 0x800c, 0x7 }, { 0x8010, 0x1 },
		{ 0x8018, 0x1 }, { 0x80a0, 0x1 }, { 0x80b4, 0x100 },
		{ 0x80b8, 0x5 }, { 0x80c0, 0x1 }, { 0x80c4, 0x2 },
		{ 0x80c8, 0x2 }, { 0x80cc, 0x2 }, { 0x80f4, 0x3e9 },
		{ 0x80f8, 0x5dc0 }, { 0x8104, 0x101 }, { 0x8108, 0x1 },
		{ 0x810c, 0x3 }, { 0x8110, 0x5 }, { 0x8114, 0x17 },
		{ 0x8118, 0x17 }, { 0x811c, 0x17 }, { 0x8128, 0xbebb },
		{ 0x812c, 0xbebb }, { 0x815c, 0x100 }, { 0x9de8, 0x10000 },
		{ 0x9df0, 0x10000 }, { 0x9df4, 0x2 }, { 0x9dfc, 0xfffffff3 },
		{ 0x9e00, 0xfffffff3 }, { 0x9e04, 0xfffffff3 }, { 0x9e08, 0xfffffff3 },
		{ 0x9e0c, 0xfffffff3 }, { 0x9e10, 0xfffffff3 }, { 0x9e14, 0xfffffff3 },
		{ 0x9e1c, 0xfffffff3 }, { 0x9e20, 0xfffffff3 }, { 0x9e24, 0xfffffff3 },
		{ 0x9e28, 0xfffffff3 }, { 0x9e2c, 0xfffffff3 }, { 0x9e30, 0xfffffff3 },
		{ 0x9e34, 0xfffffff3 }, { 0x9e3c, 0x100 }, { 0xa64c, 0x10000 },
		{ 0xbf10, 0x2 }, { 0xbf50, 0x1 }, { 0x13eac, 0x1 },
		{ 0x13eb0, 0x1 }, { 0x13eb8, 0x1 },
	};
	static const struct ave_word main_controls[] = {
		{ 0x3234, 0x8 }, { 0x35e8, 0x10041 }, { 0x37c0, 0x8 }, { 0x3a38, 0x1 },
		{ 0x3a3c, 0x10100 }, { 0x3a60, 0x1010101 }, { 0x6508, 0x1 },
		{ 0x650c, 0x10100 }, { 0x6530, 0x1010000 }, { 0x66dc, 0x0 },
		{ 0x66e0, 0x0 },
	};
	const bool ten_bit = format->ten_bit;
	unsigned int i;

	for (i = 0; i < ARRAY_SIZE(controls); i++)
		put_unaligned_le32(controls[i].value, request + controls[i].offset);
	/* The fixed-rate block completes both intra and inter pictures. */
	ave_set_fixed_rate(request);

	if (!ten_bit) {
		for (i = 0; i < ARRAY_SIZE(main_controls); i++)
			put_unaligned_le32(main_controls[i].value, request + main_controls[i].offset);
		if (profile == V4L2_MPEG_VIDEO_HEVC_PROFILE_MAIN_STILL_PICTURE) {
			put_unaligned_le32(3, request + 0x3a38);
			put_unaligned_le32(0x1010100, request + 0x3a3c);
			put_unaligned_le32(3, request + 0x6508);
			put_unaligned_le32(0x1010100, request + 0x650c);
		}
	}

	if (format->chroma != AVE_HEVC_420) {
		bool monochrome = format->chroma == AVE_HEVC_MONOCHROME;

		put_unaligned_le32(format->chroma ?: AVE_HEVC_420, request + 0x37bc);
		put_unaligned_le32(4, request + 0x3a38);
		put_unaligned_le32(1, request + 0x3a40);
		put_unaligned_le32(1, request + 0x3a68);
		put_unaligned_le32(4, request + 0x6508);
		put_unaligned_le32(0, request + 0x650c);
		put_unaligned_le32(1, request + 0x6510);
		put_unaligned_le32(monochrome ? 0x101 : 0, request + 0x6534);
		put_unaligned_le32(1, request + 0x6538);
		put_unaligned_le32(format->chroma, request + 0x66b0);
		if (format->chroma == AVE_HEVC_444) {
			u32 depths = ten_bit ? 0x101 : 0x10101;

			put_unaligned_le32(depths, request + 0x3a60);
			put_unaligned_le32(depths, request + 0x6530);
		} else {
			put_unaligned_le32(ten_bit ? 0x1000101 : 0x1010101, request + 0x6530);
		}
		if (monochrome) {
			put_unaligned_le32(0x101, request + 0x3a64);
			put_unaligned_le32(1, request + 0x80a4);
			put_unaligned_le32(1, request + 0x80bc);
			put_unaligned_le32(4, request + 0x810c);
			put_unaligned_le32(6, request + 0x8110);
			put_unaligned_le32(0x86, request + 0x8128);
			put_unaligned_le32(0x86, request + 0x812c);
		}
	}

	ave_configure_buffers(request, scratch, NULL, format);
}

static unsigned int ave_avc_chroma_bytes(u32 pixelformat, unsigned int luma_bytes)
{
	switch (pixelformat) {
	case V4L2_PIX_FMT_NV24:
		return luma_bytes * 2;
	case V4L2_PIX_FMT_NV16:
		return luma_bytes;
	default:
		return luma_bytes / 2;
	}
}

struct ave_bitwriter {
	u8 *buf;
	u32 bits;
};

static void ave_bw_put(struct ave_bitwriter *bw, u32 val, unsigned int n)
{
	while (n--) {
		if ((val >> n) & 1)
			bw->buf[bw->bits >> 3] |= 1U << (7 - (bw->bits & 7));
		bw->bits++;
	}
}

static void ave_bw_ue(struct ave_bitwriter *bw, u32 val)
{
	u32 code = val + 1;
	unsigned int bits = fls(code);

	ave_bw_put(bw, 0, bits - 1);
	ave_bw_put(bw, code, bits);
}

static void ave_bw_se(struct ave_bitwriter *bw, s32 val)
{
	u32 mapped = val <= 0 ? (u32)(-2 * val) : (u32)(2 * val - 1);

	ave_bw_ue(bw, mapped);
}

static void ave_v26_avc_write_slice_header(u8 *slice, bool is_idr, bool cabac, u32 number)
{
	struct ave_bitwriter bw = { .buf = slice + 1312, .bits = 0 };

	/* H.264 slice header template (hardware prepends first_mb_in_slice) */
	ave_bw_ue(&bw, is_idr ? 2 : 0);		/* slice_type: 2=I, 0=P */
	ave_bw_ue(&bw, 0);			/* pic_parameter_set_id */
	ave_bw_put(&bw, number & 0xf, 4);	/* frame_num (log2_max_frame_num=4) */
	if (is_idr)
		ave_bw_ue(&bw, 0);		/* idr_pic_id */
	ave_bw_put(&bw, (number * 2) & 0xffff, 16); /* pic_order_cnt_lsb (16 bits) */
	if (!is_idr) {
		ave_bw_put(&bw, 0, 1);		/* num_ref_idx_active_override_flag */
		ave_bw_put(&bw, 0, 1);		/* ref_pic_list_modification_flag_l0 */
	}
	/* dec_ref_pic_marking (nal_ref_idc != 0) */
	if (is_idr) {
		ave_bw_put(&bw, 0, 1);		/* no_output_of_prior_pics_flag */
		ave_bw_put(&bw, 0, 1);		/* long_term_reference_flag */
	} else {
		ave_bw_put(&bw, 0, 1);		/* adaptive_ref_pic_marking_mode_flag */
	}
	if (cabac && !is_idr)
		ave_bw_ue(&bw, 0);		/* cabac_init_idc */
	ave_bw_se(&bw, 0);			/* slice_qp_delta */
	/* deblocking_filter_control_present_flag == 1 */
	ave_bw_ue(&bw, 0);			/* disable_deblocking_filter_idc */
	ave_bw_se(&bw, 0);			/* slice_alpha_c0_offset_div2 */
	ave_bw_se(&bw, 0);			/* slice_beta_offset_div2 */

	put_unaligned_le32(bw.bits, slice + 1308);
}

static int ave_v26_avc_encode(struct apple_ave *ave, const struct ave_avc_format *format,
			      u32 number, const u8 *raw, u8 *bitstream, size_t capacity,
			      bool *keyframe)
{
	struct ave_scratch scratch = ave->pictures;
	const struct ave_v26_bufs *v26 = &ave->v26;
	const unsigned int luma_bytes = format->width * format->height;
	const unsigned int chroma_bytes = ave_avc_chroma_bytes(format->pixelformat, luma_bytes);
	const unsigned int chroma_stride = format->width *
					   (format->pixelformat == V4L2_PIX_FMT_NV24 ? 2 : 1);
	const unsigned int cur = number % AVE_FIXTURE_SURFACES;
	const unsigned int prev = (number ? number - 1 : 1) % AVE_FIXTURE_SURFACES;
	const unsigned int lr_idx = number % 4;
	const bool is_idr = (number == 0);
	u8 *request = ave->boot + AVE_AVC_FRAME_OFFSET;
	u8 *slice = request + 0x099c;
	u8 *pic = request + 0x12c0;
	const u8 *sideband, *coded;
	unsigned int luma, chroma, output, metadata, i, j;
	u32 slice_bytes, total_bytes, header_bytes;
	int ret;

	memset(request, 0, AVE_AVC_FRAME_BYTES_V26);
	ave_command(request, AVE_CODEC_AVC, AVE_OP_ENCODE, 600 + 200 * number, get_cycles());
	put_unaligned_le32(0x13, request + 0x20);
	put_unaligned_le32(200, request + 0x24);
	put_unaligned_le32(54, request + 0x28);
	put_unaligned_le32(0, request + 0x2c);
	put_unaligned_le32(46400000, request + 0x30);

	/* H.264 slice parameters at request + 0x099c */
	put_unaligned_le32(1, slice + 0);
	put_unaligned_le32(is_idr ? 5 : 1, slice + 4);
	put_unaligned_le32(is_idr ? 2 : 0, slice + 12);
	put_unaligned_le32(number, slice + 24);
	slice[30] = is_idr ? 1 : 0;
	put_unaligned_le32(0, slice + 32);
	put_unaligned_le32(number * 2, slice + 36);
	put_unaligned_le32(is_idr ? U32_MAX : 0, slice + 64);
	put_unaligned_le32(U32_MAX, slice + 68);
	ave_v26_avc_write_slice_header(slice, is_idr, v26->cabac, number);

	/* Picture management parameters at request + 0x12c0 */
	put_unaligned_le64(1, pic + 0x0000);
	put_unaligned_le32(400000 / AVE_FIXTURE_FPS, pic + 0x0360);
	put_unaligned_le32(U32_MAX, pic + 0x173c);

	/* Reference picture L0[0] */
	if (!is_idr) {
		put_unaligned_le64(v26->dpb_luma_data[prev], pic + 0x4228);
		put_unaligned_le64(v26->dpb_luma_meta[prev], pic + 0x4248);
		put_unaligned_le64(v26->dpb_chroma_data[prev], pic + 0x4268);
		put_unaligned_le64(v26->dpb_chroma_meta[prev], pic + 0x4288);
		put_unaligned_le64(v26->lfs_data[prev], pic + 0x42a8);
		put_unaligned_le64(v26->lfs_meta[prev], pic + 0x42c8);
		put_unaligned_le64(number - 1, pic + 0x4508);
	}

	/* Reconstructed surface */
	put_unaligned_le64(v26->dpb_luma_data[cur], pic + 0x4548);
	put_unaligned_le64(v26->dpb_luma_meta[cur], pic + 0x4550);
	put_unaligned_le64(v26->dpb_chroma_data[cur], pic + 0x4558);
	put_unaligned_le64(v26->dpb_chroma_meta[cur], pic + 0x4560);
	put_unaligned_le64(v26->coloc[cur], pic + 0x4568);

	/* Input linear luma and chroma */
	luma = ave_add_fixture_buffer(&scratch, pic + 0x4570, luma_bytes, format->width);
	chroma = ave_add_fixture_buffer(&scratch, pic + 0x4590, chroma_bytes, chroma_stride);

	/* Auxiliary neighbor and entropy coding buffers */
	for (i = 0; i < 4; i++) {
		put_unaligned_le64(v26->src_nbr_info[i], pic + 0x4670 + i * 8);
		put_unaligned_le64(v26->src_nbr_pixel[i], pic + 0x4690 + i * 8);
		put_unaligned_le64(v26->src_nbr_data[i], pic + 0x46b0 + i * 8);
		put_unaligned_le64(v26->src_nbr_fwdata[i], pic + 0x46d0 + i * 8);
	}
	for (i = 0; i < v26->ec_rows; i++) {
		for (j = 0; j < 4; j++) {
			u8 *desc = pic + 0x46f0 + i * 0x80 + j * 0x20;
			dma_addr_t addr = v26->ec_addr[i][j];

			put_unaligned_le64(addr, desc);
			put_unaligned_le32(v26->ec_sz1, desc + 8);
			put_unaligned_le64(addr + v26->ec_sz1, desc + 16);
			put_unaligned_le32(v26->ec_sz2, desc + 24);
		}
	}

	output = v26->coded_off[cur];
	metadata = v26->coded_hdr_off[cur];
	if (WARN_ON(scratch.used > AVE_SCRATCH_BYTES))
		return -EOVERFLOW;

	/* Coded output and low-res outputs */
	pic[0x4ef0] = 0;
	put_unaligned_le32(cur, pic + 0x4ef4);
	put_unaligned_le64(ave->scratch.dma + output, pic + 0x4ef8);
	put_unaligned_le64(ave->scratch.dma + metadata, pic + 0x4f00);
	put_unaligned_le32(format->coded_bytes, pic + 0x4f08);
	put_unaligned_le64(v26->lfs_data[cur], pic + 0x4f10);
	put_unaligned_le64(v26->lfs_meta[cur], pic + 0x4f18);
	put_unaligned_le64(v26->lrs_res[lr_idx], pic + 0x4f48);
	put_unaligned_le32(SZ_16K, pic + 0x4f50);
	put_unaligned_le64(v26->lfs_res[lr_idx], pic + 0x4f58);
	put_unaligned_le32(SZ_16K, pic + 0x4f60);

	/* Frame timing and picture type */
	put_unaligned_le64(number, pic + 0x4f68);
	put_unaligned_le64(number, pic + 0x4f70);
	put_unaligned_le32(is_idr ? 3 : 1, pic + 0x4f78);
	put_unaligned_le32(0, pic + 0x4f7c);
	put_unaligned_le32(0, pic + 0x4f80);
	put_unaligned_le32(1, pic + 0x4f8c);
	put_unaligned_le32(0, pic + 0x4fa4);
	put_unaligned_le64(0x403e000000000000ULL, pic + 0x4fa8);
	put_unaligned_le64((u64)number * (14400000 / AVE_FIXTURE_FPS), pic + 0x4fe0);
	put_unaligned_le32(14400000, pic + 0x4fe8);

	memcpy(scratch.cpu + luma, raw, luma_bytes);
	memcpy(scratch.cpu + chroma, raw + luma_bytes, chroma_bytes);
	memset(ave->scratch.cpu + output, 0, format->coded_bytes);
	memset(ave->scratch.cpu + metadata, 0, SZ_64K);
	dma_wmb();

	ret = ave_exchange(ave, AVE_AVC_FRAME_OFFSET, AVE_AVC_FRAME_BYTES_V26,
			   AVE_OP_ENCODE, AVE_FIXTURE_SESSION);
	if (ret)
		return ret;

	dma_rmb();
	coded = ave->scratch.cpu + output;
	sideband = ave->scratch.cpu + metadata;
	slice_bytes = get_unaligned_le32(sideband + 0x120);
	total_bytes = get_unaligned_le32(sideband + 0x60);
	if (slice_bytes <= 4 || slice_bytes > format->coded_bytes || total_bytes < slice_bytes ||
	    total_bytes > capacity || memcmp(coded, "\0\0\0\1", 4))
		return -EPROTO;
	header_bytes = total_bytes - slice_bytes;
	if (header_bytes > SZ_64K - AVE_AVC_HEADER_OFFSET_V26)
		return -EPROTO;

	*keyframe = (coded[4] & 31) == 5;
	memcpy(bitstream, sideband + AVE_AVC_HEADER_OFFSET_V26, header_bytes);
	memcpy(bitstream + header_bytes, coded, slice_bytes);
	return total_bytes;
}

static int ave_avc_encode(struct apple_ave *ave, const struct ave_avc_format *format,
			  u32 number, const u8 *raw, u8 *bitstream, size_t capacity, bool *keyframe)
{
	struct ave_scratch scratch = ave->pictures;
	const unsigned int luma_bytes = format->width * format->height;
	const unsigned int chroma_bytes = ave_avc_chroma_bytes(format->pixelformat, luma_bytes);
	const unsigned int chroma_stride = format->width *
					   (format->pixelformat == V4L2_PIX_FMT_NV24 ? 2 : 1);
	u8 *request = ave->boot + AVE_AVC_FRAME_OFFSET;
	const u8 *sideband, *coded;
	unsigned int luma, chroma, output, metadata;
	u32 slice_bytes, total_bytes, header_bytes;
	int ret;

	if (ave->abi_v26)
		return ave_v26_avc_encode(ave, format, number, raw, bitstream, capacity, keyframe);

	memset(request, 0, AVE_AVC_FRAME_BYTES);
	ave_command(request, AVE_CODEC_AVC, AVE_OP_ENCODE, 600 + 200 * number, get_cycles());
	put_unaligned_le32(0x13, request + 0x20);
	put_unaligned_le32(0, request + 0x24);
	put_unaligned_le32(64, request + 0x2c);
	put_unaligned_le32(46400000, request + 0x30);
	put_unaligned_le32(number == 0, request + 0xdc0);
	put_unaligned_le32(AVE_FIXTURE_FPS, request + 0x1328);
	put_unaligned_le32(1, request + 0x25e4);
	put_unaligned_le32(1, request + 0x25ec);
	put_unaligned_le32(U32_MAX, request + 0x29dc);
	put_unaligned_le32(format->width, request + 0x5648);
	put_unaligned_le32(format->height, request + 0x564c);
	put_unaligned_le32(number, request + 0x5650);
	put_unaligned_le32(AVE_FIXTURE_SURFACES, request + 0x5660);
	/* 30.0 in the firmware's IEEE-754 frame-rate field. */
	put_unaligned_le64(0x403e000000000000ULL, request + 0x5758);
	put_unaligned_le64(number * (14400000 / AVE_FIXTURE_FPS), request + 0x5760);
	put_unaligned_le32(14400000, request + 0x5768);
	put_unaligned_le32(number, request + 0x57b8);

	luma = ave_add_fixture_buffer(&scratch, request + 0x57c0, luma_bytes, format->width);
	chroma = ave_add_fixture_buffer(&scratch, request + 0x57e0, chroma_bytes, chroma_stride);
	output = ave_add_fixture_buffer(&scratch, request + 0x58a0, format->coded_bytes, 0);
	metadata = ave_add_fixture_buffer(&scratch, request + 0x58b0, SZ_64K, 0);
	ave_add_fixture_buffer(&scratch, request + 0x58c0, SZ_16K, 0);
	if (WARN_ON(scratch.used > AVE_SCRATCH_BYTES))
		return -EOVERFLOW;

	memcpy(scratch.cpu + luma, raw, luma_bytes);
	memcpy(scratch.cpu + chroma, raw + luma_bytes, chroma_bytes);
	memset(scratch.cpu + output, 0, scratch.used - output);
	ret = ave_exchange(ave, AVE_AVC_FRAME_OFFSET, AVE_AVC_FRAME_BYTES,
			   AVE_OP_ENCODE, AVE_FIXTURE_SESSION);
	if (ret)
		return ret;

	coded = scratch.cpu + output;
	sideband = scratch.cpu + metadata;
	slice_bytes = get_unaligned_le32(sideband + 0x120);
	total_bytes = get_unaligned_le32(sideband + 0x60);
	if (slice_bytes <= 4 || slice_bytes > format->coded_bytes || total_bytes < slice_bytes ||
	    total_bytes > capacity || memcmp(coded, "\0\0\0\1", 4))
		return -EPROTO;
	header_bytes = total_bytes - slice_bytes;
	if (header_bytes > SZ_64K - AVE_AVC_HEADER_OFFSET)
		return -EPROTO;

	*keyframe = (coded[4] & 31) == 5;
	memcpy(bitstream, sideband + AVE_AVC_HEADER_OFFSET, header_bytes);
	memcpy(bitstream + header_bytes, coded, slice_bytes);
	return total_bytes;
}

static int ave_hevc_parameter_bytes(const u8 *sideband, bool abi_v26)
{
	u32 count_off = abi_v26 ? AVE_HEVC_PARAMETER_COUNT_V26 : AVE_HEVC_PARAMETER_COUNT;
	u32 table_off = abi_v26 ? AVE_HEVC_PARAMETER_TABLE_V26 : AVE_HEVC_PARAMETER_TABLE;
	u32 hdr_off = abi_v26 ? AVE_AVC_HEADER_OFFSET_V26 : AVE_AVC_HEADER_OFFSET;
	u32 count = get_unaligned_le32(sideband + count_off);
	u32 end = 0;
	unsigned int i;

	if (!count)
		return 0;
	if (count != 3)
		return -EPROTO;

	for (i = 0; i < count; i++) {
		const u8 *record = sideband + table_off + 16 * i;
		u32 offset = get_unaligned_le32(record + 8);
		u32 bytes = get_unaligned_le32(record + 12);
		const u8 *nal;

		if (get_unaligned_le32(record) != i + 1 || offset != end || bytes < 6 ||
		    bytes > SZ_64K - hdr_off - end)
			return -EPROTO;
		nal = sideband + hdr_off + offset;
		if (memcmp(nal, "\0\0\0\1", 4) || nal[4] & 0x80 ||
		    ((nal[4] >> 1) & 63) != 32 + i || !(nal[5] & 7))
			return -EPROTO;
		end += bytes;
	}
	return end;
}

static int ave_v26_hevc_encode(struct apple_ave *ave, const struct ave_hevc_format *format,
			       u32 number, const u8 *raw, u8 *bitstream, size_t capacity,
			       bool *keyframe)
{
	struct ave_scratch scratch = ave->pictures;
	const struct ave_v26_bufs *v26 = &ave->v26;
	const bool mono = format->chroma == AVE_HEVC_MONOCHROME;
	const unsigned int stride = AVE_FIXTURE_WIDTH * (format->ten_bit ? 2 : 1);
	const unsigned int luma_bytes = stride * AVE_FIXTURE_HEIGHT;
	const unsigned int padding = mono ? 64 : 0;
	const unsigned int chroma_bytes = ave_hevc_chroma_bytes(format, luma_bytes);
	const unsigned int chroma_stride = mono ? 0 : stride * (format->chroma == AVE_HEVC_444 ? 2 : 1);
	const unsigned int cur = number % AVE_FIXTURE_SURFACES;
	const unsigned int prev = (number ? number - 1 : 1) % AVE_FIXTURE_SURFACES;
	const unsigned int lr_idx = number % 4;
	const bool is_idr = (number == 0);
	u8 *request = ave->boot + AVE_HEVC_FRAME_OFFSET_V26;
	u8 *slice = request + 0x09a0;
	u8 *pic = request + 0x5d90;
	dma_addr_t aux_dma = ave->scratch.dma + v26->hevc_aux_off;
	const u8 *sideband, *header;
	unsigned int luma, chroma = 0, output, metadata, i, j;
	u32 payload_bytes, header_bytes, total_bytes;
	u8 nal_type;
	int parameter_bytes, ret;

	memset(request, 0, AVE_HEVC_FRAME_BYTES_V26);
	ave_command(request, AVE_CODEC_HEVC, AVE_OP_ENCODE, 600 + 200 * number, get_cycles());
	put_unaligned_le32(0x13, request + 0x20);
	put_unaligned_le32(200, request + 0x24);
	put_unaligned_le32(54, request + 0x28);
	put_unaligned_le32(0, request + 0x2c);
	put_unaligned_le32(46400000, request + 0x30);

	/* HEVC slice parameters at request + 0x09a0 */
	slice[8] = 1;				/* first_slice_segment_in_pic_flag */
	put_unaligned_le32(is_idr ? 20 : 1, slice + 4);
	put_unaligned_le32(is_idr ? 2 : 0, slice + 24);
	slice[28] = 1;				/* pic_output_flag */
	put_unaligned_le32(number, slice + 36);
	put_unaligned_le32(is_idr ? U32_MAX : 0, slice + 284);
	put_unaligned_le32(U32_MAX, slice + 288);
	put_unaligned_le32(5, slice + 428);
	put_unaligned_le32(5, slice + 432);
	put_unaligned_le32(is_idr ? 0 : 4, slice + 860);
	put_unaligned_le32(format->ten_bit ? -12 : 0, slice + 936);
	put_unaligned_le32(DIV_ROUND_UP(AVE_FIXTURE_HEIGHT, 32), slice + 980);
	slice[988] = 1;
	for (i = 0; i < 256; i++)
		put_unaligned_le64(aux_dma + i * SZ_1K, slice + 1000 + i * 8);

	/* HEVC per-frame slice short-term RPS at request + 0xaea8 */
	if (!is_idr) {
		slice[40] = 0;
		request[0xaea8] = 0;
		ave_v26_hevc_init_rps_entry(request + 0xaeb0, 1);
	}

	/* Picture management parameters at request + 0x5d90 */
	put_unaligned_le64(1, pic + 0x0000);
	put_unaligned_le32(400000 / AVE_FIXTURE_FPS, pic + 0x0360);
	put_unaligned_le32(U32_MAX, pic + 0x173c);

	if (!is_idr) {
		put_unaligned_le64(v26->dpb_luma_data[prev], pic + 0x4228);
		put_unaligned_le64(v26->dpb_luma_meta[prev], pic + 0x4248);
		put_unaligned_le64(v26->dpb_chroma_data[prev], pic + 0x4268);
		put_unaligned_le64(v26->dpb_chroma_meta[prev], pic + 0x4288);
		put_unaligned_le64(v26->lfs_data[prev], pic + 0x42a8);
		put_unaligned_le64(v26->lfs_meta[prev], pic + 0x42c8);
		put_unaligned_le64(number - 1, pic + 0x4508);
	}

	put_unaligned_le64(v26->dpb_luma_data[cur], pic + 0x4548);
	put_unaligned_le64(v26->dpb_luma_meta[cur], pic + 0x4550);
	put_unaligned_le64(v26->dpb_chroma_data[cur], pic + 0x4558);
	put_unaligned_le64(v26->dpb_chroma_meta[cur], pic + 0x4560);
	put_unaligned_le64(v26->coloc[cur], pic + 0x4618);

	luma = ave_add_fixture_buffer(&scratch, pic + 0x4570, luma_bytes + padding, stride);
	if (chroma_bytes)
		chroma = ave_add_fixture_buffer(&scratch, pic + 0x4590, chroma_bytes, chroma_stride);

	for (i = 0; i < 4; i++) {
		put_unaligned_le64(v26->src_nbr_info[i], pic + 0x4670 + i * 8);
		put_unaligned_le64(v26->src_nbr_pixel[i], pic + 0x4690 + i * 8);
		put_unaligned_le64(v26->src_nbr_data[i], pic + 0x46b0 + i * 8);
		put_unaligned_le64(v26->src_nbr_fwdata[i], pic + 0x46d0 + i * 8);
	}
	for (i = 0; i < v26->ec_rows; i++) {
		for (j = 0; j < 4; j++) {
			u8 *desc = pic + 0x46f0 + i * 0x80 + j * 0x20;
			dma_addr_t addr = v26->ec_addr[i][j];

			put_unaligned_le64(addr, desc);
			put_unaligned_le32(v26->ec_sz1, desc + 8);
			put_unaligned_le64(addr + v26->ec_sz1, desc + 16);
			put_unaligned_le32(v26->ec_sz2, desc + 24);
		}
	}

	output = v26->coded_off[cur];
	metadata = v26->coded_hdr_off[cur];
	if (WARN_ON(scratch.used > AVE_SCRATCH_BYTES))
		return -EOVERFLOW;

	pic[0x4ef0] = 0;
	put_unaligned_le32(cur, pic + 0x4ef4);
	put_unaligned_le64(ave->scratch.dma + output, pic + 0x4ef8);
	put_unaligned_le64(ave->scratch.dma + metadata, pic + 0x4f00);
	put_unaligned_le32(format->coded_bytes, pic + 0x4f08);
	put_unaligned_le64(v26->lfs_data[cur], pic + 0x4f10);
	put_unaligned_le64(v26->lfs_meta[cur], pic + 0x4f18);
	put_unaligned_le64(v26->lrs_res[lr_idx], pic + 0x4f48);
	put_unaligned_le32(SZ_16K, pic + 0x4f50);
	put_unaligned_le64(v26->lfs_res[lr_idx], pic + 0x4f58);
	put_unaligned_le32(SZ_16K, pic + 0x4f60);

	put_unaligned_le64(number, pic + 0x4f68);
	put_unaligned_le64(number, pic + 0x4f70);
	put_unaligned_le32(is_idr ? 3 : 1, pic + 0x4f78);
	put_unaligned_le32(0, pic + 0x4f7c);
	put_unaligned_le32(0, pic + 0x4f80);
	put_unaligned_le32(1, pic + 0x4f8c);
	put_unaligned_le32(0, pic + 0x4fa4);
	put_unaligned_le64(0x403e000000000000ULL, pic + 0x4fa8);
	put_unaligned_le64((u64)number * (14400000 / AVE_FIXTURE_FPS), pic + 0x4fe0);
	put_unaligned_le32(14400000, pic + 0x4fe8);

	if (format->pixelformat == V4L2_PIX_FMT_Y10) {
		for (i = 0; i < luma_bytes; i += 2)
			put_unaligned_le16(get_unaligned_le16(raw + i) << 6,
					   scratch.cpu + luma + i);
	} else {
		memcpy(scratch.cpu + luma, raw, luma_bytes);
	}
	memset(scratch.cpu + luma + luma_bytes, 0, padding);
	if (chroma_bytes)
		memcpy(scratch.cpu + chroma, raw + luma_bytes, chroma_bytes);
	memset(ave->scratch.cpu + output, 0, format->coded_bytes);
	memset(ave->scratch.cpu + metadata, 0, SZ_64K);
	memset(ave->scratch.cpu + v26->hevc_aux_off, 0, SZ_256K);
	dma_wmb();

	ret = ave_exchange(ave, AVE_HEVC_FRAME_OFFSET_V26, AVE_HEVC_FRAME_BYTES_V26,
			   AVE_OP_ENCODE, AVE_HEVC_FIXTURE_SESSION);
	if (ret)
		return ret;

	memset(ave->boot, 0, AVE_CONTROL_REPLY_BYTES);
	ave_command(ave->boot, AVE_CODEC_HEVC, AVE_OP_COMPLETE_PICTURE, 700 + 200 * number,
		    get_cycles());
	put_unaligned_le32(200, ave->boot + 0x24);
	put_unaligned_le32(54, ave->boot + 0x28);
	put_unaligned_le32(0, ave->boot + 0x2c);
	ret = ave_exchange(ave, 0, AVE_CONTROL_REPLY_BYTES, AVE_OP_COMPLETE_PICTURE,
			   AVE_HEVC_FIXTURE_SESSION);
	if (ret)
		return ret;

	dma_rmb();
	sideband = ave->scratch.cpu + metadata;
	header = ave->scratch.cpu + v26->hevc_aux_off;
	header_bytes = get_unaligned_le32(sideband + 0x128);
	payload_bytes = get_unaligned_le32(sideband + 0x12c);
	if (get_unaligned_le32(sideband + 0x118) != 1 ||
	    payload_bytes != get_unaligned_le32(sideband + 0x120) ||
	    !payload_bytes || payload_bytes > format->coded_bytes ||
	    header_bytes < 6 || header_bytes > SZ_1K ||
	    memcmp(header, "\0\0\0\1", 4) || header[4] & 0xc0 || !(header[5] & 7))
		return -EPROTO;

	parameter_bytes = ave_hevc_parameter_bytes(sideband, true);
	if (parameter_bytes < 0 || (!number && !parameter_bytes))
		return -EPROTO;
	total_bytes = parameter_bytes + header_bytes + payload_bytes;
	if (total_bytes > capacity)
		return -ENOSPC;

	nal_type = (header[4] >> 1) & 63;
	*keyframe = nal_type >= 16 && nal_type <= 21;
	memcpy(bitstream, sideband + AVE_AVC_HEADER_OFFSET_V26, parameter_bytes);
	memcpy(bitstream + parameter_bytes, header, header_bytes);
	memcpy(bitstream + parameter_bytes + header_bytes, ave->scratch.cpu + output, payload_bytes);
	return total_bytes;
}

static int ave_hevc_encode(struct apple_ave *ave, const struct ave_hevc_format *format,
			   u32 number, const u8 *raw, u8 *bitstream, size_t capacity, bool *keyframe)
{
	struct ave_scratch scratch = ave->pictures;
	const bool mono = format->chroma == AVE_HEVC_MONOCHROME;
	const unsigned int stride = AVE_FIXTURE_WIDTH * (format->ten_bit ? 2 : 1);
	const unsigned int luma_bytes = stride * AVE_FIXTURE_HEIGHT;
	const unsigned int padding = mono ? 64 : 0;
	const unsigned int chroma_bytes = ave_hevc_chroma_bytes(format, luma_bytes);
	const unsigned int chroma_stride = mono ? 0 : stride * (format->chroma == AVE_HEVC_444 ? 2 : 1);
	u8 *request = ave->boot + AVE_AVC_FRAME_OFFSET;
	const u8 *sideband, *header;
	unsigned int luma, chroma, output, metadata, auxiliary;
	u32 payload_bytes, header_bytes, total_bytes;
	u8 nal_type;
	int parameter_bytes, ret;

	if (ave->abi_v26)
		return ave_v26_hevc_encode(ave, format, number, raw, bitstream, capacity, keyframe);

	memset(request, 0, AVE_HEVC_FRAME_BYTES);
	ave_command(request, AVE_CODEC_HEVC, AVE_OP_ENCODE, 600 + 200 * number, get_cycles());
	put_unaligned_le32(0x13, request + 0x20);
	put_unaligned_le32(0, request + 0x24);
	put_unaligned_le32(32, request + 0x2c);
	put_unaligned_le32(46400000, request + 0x30);
	put_unaligned_le32(1, request + 0x9a4);
	put_unaligned_le32(2, request + 0x9ac);
	put_unaligned_le32(0x10100, request + 0xaa8);
	put_unaligned_le32(SZ_64K, request + 0xb30);
	put_unaligned_le32(AVE_FIXTURE_SURFACES, request + 0xb38);
	put_unaligned_le32(AVE_FIXTURE_SURFACES, request + 0xb3c);
	put_unaligned_le32(number == 0, request + 0x1568);
	put_unaligned_le32(AVE_FIXTURE_FPS, request + 0x1ad0);
	put_unaligned_le32(U32_MAX, request + 0x3184);
	put_unaligned_le32(1, request + 0x3194);
	put_unaligned_le32(AVE_FIXTURE_WIDTH, request + 0x5df0);
	put_unaligned_le32(AVE_FIXTURE_HEIGHT, request + 0x5df4);
	put_unaligned_le32(number, request + 0x5df8);
	put_unaligned_le32(AVE_FIXTURE_SURFACES, request + 0x5e08);
	/* 30.0 in the firmware's IEEE-754 frame-rate field. */
	put_unaligned_le64(0x403e000000000000ULL, request + 0x5f00);
	put_unaligned_le64((u64)number * (14400000 / AVE_FIXTURE_FPS), request + 0x5f08);
	put_unaligned_le32(14400000, request + 0x5f10);
	put_unaligned_le32(U32_MAX, request + 0x5f48);
	put_unaligned_le32(number, request + 0x5f60);

	luma = ave_add_fixture_buffer(&scratch, request + 0x5f68, luma_bytes + padding, stride);
	chroma = ave_add_fixture_buffer(&scratch, request + 0x5f88, chroma_bytes, chroma_stride);
	output = ave_add_fixture_buffer(&scratch, request + 0x6048, format->coded_bytes, 0);
	metadata = ave_add_fixture_buffer(&scratch, request + 0x6058, SZ_64K, 0);
	auxiliary = ave_add_fixture_buffer(&scratch, request + 0x6068, SZ_16K, 0);
	if (WARN_ON(scratch.used > AVE_SCRATCH_BYTES))
		return -EOVERFLOW;

	if (format->pixelformat == V4L2_PIX_FMT_Y10) {
		unsigned int i;

		/* Y10 is LSB-aligned. Firmware reads the high ten bits. */
		for (i = 0; i < luma_bytes; i += 2)
			put_unaligned_le16(get_unaligned_le16(raw + i) << 6,
					   scratch.cpu + luma + i);
	} else {
		memcpy(scratch.cpu + luma, raw, luma_bytes);
	}
	memset(scratch.cpu + luma + luma_bytes, 0, padding);
	memcpy(scratch.cpu + chroma, raw + luma_bytes, chroma_bytes);
	memset(scratch.cpu + output, 0, scratch.used - output);
	ret = ave_exchange(ave, AVE_AVC_FRAME_OFFSET, AVE_HEVC_FRAME_BYTES,
			   AVE_OP_ENCODE, AVE_HEVC_FIXTURE_SESSION);
	if (ret)
		return ret;

	memset(ave->boot, 0, AVE_CONTROL_REPLY_BYTES);
	ave_command(ave->boot, AVE_CODEC_HEVC, AVE_OP_COMPLETE_PICTURE, 700 + 200 * number,
		    get_cycles());
	put_unaligned_le32(0, ave->boot + 0x24);
	put_unaligned_le32(32, ave->boot + 0x2c);
	ret = ave_exchange(ave, 0, AVE_CONTROL_REPLY_BYTES, AVE_OP_COMPLETE_PICTURE,
			   AVE_HEVC_FIXTURE_SESSION);
	if (ret)
		return ret;

	sideband = scratch.cpu + metadata;
	header = scratch.cpu + auxiliary;
	header_bytes = get_unaligned_le32(sideband + 0x128);
	payload_bytes = get_unaligned_le32(sideband + 0x12c);
	if (get_unaligned_le32(sideband + 0x118) != 1 ||
	    payload_bytes != get_unaligned_le32(sideband + 0x120) ||
	    !payload_bytes || payload_bytes > format->coded_bytes ||
	    header_bytes < 6 || header_bytes > SZ_16K ||
	    memcmp(header, "\0\0\0\1", 4) || header[4] & 0xc0 || !(header[5] & 7))
		return -EPROTO;

	parameter_bytes = ave_hevc_parameter_bytes(sideband, false);
	if (parameter_bytes < 0 || (!number && !parameter_bytes))
		return -EPROTO;
	total_bytes = parameter_bytes + header_bytes + payload_bytes;
	if (total_bytes > capacity)
		return -ENOSPC;

	nal_type = (header[4] >> 1) & 63;
	*keyframe = nal_type >= 16 && nal_type <= 21;
	memcpy(bitstream, sideband + AVE_AVC_HEADER_OFFSET, parameter_bytes);
	memcpy(bitstream + parameter_bytes, header, header_bytes);
	memcpy(bitstream + parameter_bytes + header_bytes, scratch.cpu + output, payload_bytes);
	return total_bytes;
}

static void ave_power_down(struct apple_ave *ave)
{
	writel(0, ave->coproc + AVE_COPROC_RUN);
	readl(ave->coproc + AVE_COPROC_RUN);
	pm_runtime_put_sync_suspend(ave->dev);
	if (ave->fw_data_map && ave->fw_data_backup && ave->fw_data_len) {
		memcpy(ave->fw_data_map, ave->fw_data_backup, ave->fw_data_len);
		dma_wmb();
		ave->firmware_failed = false;
	}
	ave->firmware_ready = false;
}

static int ave_start_firmware(struct apple_ave *ave)
{
	int ret;

	if (ave->firmware_failed)
		return -EIO;
	if (ave->firmware_ready)
		return 0;

	ret = pm_runtime_resume_and_get(ave->dev);
	if (ret < 0)
		return ret;

	ave->host_index = 0;
	ave->reply_index = 0;
	memset(ave->boot, 0, AVE_BOOT_BYTES);
	memset(ave->work, 0, AVE_WORK_BYTES);
	put_unaligned_le32(AVE_WORK_BYTES, ave->work);
	put_unaligned_le32(0x200, ave->work + 4);
	put_unaligned_le32(0x20000, ave->work + 8);
	if (ave->abi_v26)
		memset(ave->work + 12, 0x04, 256);

	ret = ave_boot(ave, ave->work_dma);
	if (!ret)
		ret = ave_initialize(ave);
	if (ret) {
		ave->firmware_failed = true;
		ave_power_down(ave);
		return ret;
	}
	ave->firmware_ready = true;
	return 0;
}

static int ave_start_session(struct ave_context *ctx)
{
	struct apple_ave *ave = ctx->ave;
	bool hevc = ctx->codec == AVE_CODEC_HEVC;
	unsigned int offset = hevc ? AVE_HEVC_CONFIG_OFFSET : AVE_AVC_CONFIG_OFFSET;
	unsigned int bytes = hevc ? (ave->abi_v26 ? AVE_HEVC_CONFIG_BYTES_V26 :
						    AVE_HEVC_CONFIG_BYTES)
				  : (ave->abi_v26 ? AVE_AVC_CONFIG_BYTES_V26 :
						    AVE_AVC_CONFIG_BYTES);
	u8 *config = ave->boot + offset;
	u32 session = ave_session(ctx->codec);
	u64 opened_at;
	int ret;

	ret = ave_start_firmware(ave);
	if (ret)
		return ret;

	memset(ave->boot, 0, 0x48);
	opened_at = get_cycles();
	ave_command(ave->boot, ctx->codec, AVE_OP_OPEN_SESSION, 400, opened_at);
	ret = ave_exchange(ave, 0, 0x48, AVE_OP_OPEN_SESSION, session);
	if (ret)
		goto failed;

	memset(config, 0, bytes);
	memset(ave->scratch.cpu, 0, AVE_SCRATCH_BYTES);
	ave->pictures = ave->scratch;
	ave_command(config, ctx->codec, AVE_OP_CONFIGURE, 500, hevc ? opened_at : get_cycles());
	if (hevc && ave->abi_v26)
		ave_v26_hevc_configure(ave, config, &ave->pictures, ctx->hevc_format,
				       v4l2_ctrl_g_ctrl(ctx->hevc_profile));
	else if (hevc)
		ave_hevc_fixture_configure(config, &ave->pictures, ctx->hevc_format,
					   v4l2_ctrl_g_ctrl(ctx->hevc_profile));
	else if (ave->abi_v26)
		ave_v26_avc_configure(ave, config, &ave->pictures, ctx->format,
				      v4l2_ctrl_g_ctrl(ctx->h264_profile));
	else
		ave_avc_fixture_configure(config, &ave->pictures, ctx->format,
					  v4l2_ctrl_g_ctrl(ctx->h264_profile));
	ret = ave_exchange(ave, offset, bytes, AVE_OP_CONFIGURE, session);
	if (!ret)
		return 0;

failed:
	ave->firmware_failed = true;
	ave_power_down(ave);
	return ret;
}

static void ave_stop_session(struct ave_context *ctx)
{
	static const u32 operations[] = {
		AVE_OP_FINISH_SESSION, AVE_OP_RELEASE_BUFFERS, AVE_OP_CLOSE_SESSION,
	};
	struct apple_ave *ave = ctx->ave;
	u32 sequence = 600 + 200 * ctx->frame;
	unsigned int i;
	int ret = -EIO;

	if (!READ_ONCE(ctx->failed)) {
		for (i = 0; i < ARRAY_SIZE(operations); i++) {
			memset(ave->boot, 0, 0x48);
			ave_command(ave->boot, ctx->codec, operations[i], sequence + 100 * i,
				    get_cycles());
			put_unaligned_le32(ctx->codec == AVE_CODEC_HEVC ? 32 : 64,
					   ave->boot + 0x2c);
			ret = ave_exchange(ave, 0, 0x48, operations[i], ave_session(ctx->codec));
			if (ret)
				break;
		}
	}
	if (ret) {
		dev_err(ave->dev, "encoder session teardown failed: %d\n", ret);
		ave->firmware_failed = true;
		ave_power_down(ave);
	}
}

static unsigned int ave_plane_size(const struct ave_avc_format *format,
				   const struct ave_hevc_format *hevc,
				   enum v4l2_buf_type type)
{
	if (V4L2_TYPE_IS_OUTPUT(type)) {
		unsigned int luma_bytes = format->width * format->height;

		if (hevc) {
			luma_bytes *= hevc->ten_bit ? 2 : 1;
			return luma_bytes + ave_hevc_chroma_bytes(hevc, luma_bytes);
		}
		return luma_bytes + ave_avc_chroma_bytes(format->pixelformat, luma_bytes);
	}
	/* CAPTURE can be negotiated before the raw format is selected. */
	return hevc ? AVE_HEVC_CAPTURE_BYTES : AVE_AVC_CAPTURE_BYTES;
}

static int ave_querycap(struct file *file, void *priv, struct v4l2_capability *cap)
{
	struct apple_ave *ave = video_drvdata(file);

	strscpy(cap->driver, "apple-ave", sizeof(cap->driver));
	strscpy(cap->card, "Apple Video Encoder", sizeof(cap->card));
	snprintf(cap->bus_info, sizeof(cap->bus_info), "platform:%s", dev_name(ave->dev));
	return 0;
}

static int ave_enum_fmt(struct file *file, void *priv, struct v4l2_fmtdesc *fmt)
{
	static const u32 avc_raw_formats[] = { V4L2_PIX_FMT_NV12, V4L2_PIX_FMT_NV16, V4L2_PIX_FMT_NV24 };
	struct ave_context *ctx = container_of(file_to_v4l2_fh(file), struct ave_context, fh);
	bool hevc = ctx->codec == AVE_CODEC_HEVC;

	if (V4L2_TYPE_IS_OUTPUT(fmt->type)) {
		if (fmt->index >= (hevc ? ARRAY_SIZE(ave_hevc_formats) : ARRAY_SIZE(avc_raw_formats)))
			return -EINVAL;
		fmt->pixelformat = hevc ? ave_hevc_formats[fmt->index].pixelformat :
					 avc_raw_formats[fmt->index];
	} else {
		if (fmt->index > 1)
			return -EINVAL;
		fmt->pixelformat = fmt->index ? V4L2_PIX_FMT_HEVC : V4L2_PIX_FMT_H264;
	}
	return 0;
}

static bool ave_has_format(u32 pixelformat)
{
	unsigned int i;

	if (pixelformat == V4L2_PIX_FMT_HEVC)
		return true;
	for (i = 0; i < ARRAY_SIZE(ave_hevc_formats); i++)
		if (pixelformat == ave_hevc_formats[i].pixelformat)
			return true;
	return pixelformat == V4L2_PIX_FMT_NV12 || pixelformat == V4L2_PIX_FMT_NV16 ||
	       pixelformat == V4L2_PIX_FMT_NV24 || pixelformat == V4L2_PIX_FMT_H264;
}

static int ave_enum_framesizes(struct file *file, void *priv, struct v4l2_frmsizeenum *size)
{
	struct ave_context *ctx = container_of(file_to_v4l2_fh(file), struct ave_context, fh);
	const struct ave_avc_format *format;
	unsigned int count = 1;

	if (size->pixel_format == V4L2_PIX_FMT_H264 ||
	    (size->pixel_format == V4L2_PIX_FMT_NV12 && ctx->codec == AVE_CODEC_AVC))
		count = ARRAY_SIZE(ave_avc_formats);
	if (size->index >= count || !ave_has_format(size->pixel_format))
		return -EINVAL;
	switch (size->pixel_format) {
	case V4L2_PIX_FMT_NV16:
		format = &ave_avc_422_format;
		break;
	case V4L2_PIX_FMT_NV24:
		format = &ave_avc_444_format;
		break;
	default:
		format = &ave_avc_formats[size->index];
		break;
	}
	size->type = V4L2_FRMSIZE_TYPE_DISCRETE;
	size->discrete.width = format->width;
	size->discrete.height = format->height;
	return 0;
}

static int ave_enum_frameintervals(struct file *file, void *priv, struct v4l2_frmivalenum *ival)
{
	struct v4l2_frmsizeenum size = { .pixel_format = ival->pixel_format };
	int ret;

	if (ival->index)
		return -EINVAL;

	do {
		ret = ave_enum_framesizes(file, priv, &size);
		if (ret)
			return ret;
		size.index++;
	} while (size.discrete.width != ival->width || size.discrete.height != ival->height);

	ival->type = V4L2_FRMIVAL_TYPE_DISCRETE;
	ival->discrete.numerator = 1;
	ival->discrete.denominator = AVE_FIXTURE_FPS;
	return 0;
}

static void ave_fill_format(struct v4l2_format *fmt, const struct ave_avc_format *format,
			    const struct ave_hevc_format *hevc)
{
	struct v4l2_pix_format_mplane *pix = &fmt->fmt.pix_mp;
	bool raw = V4L2_TYPE_IS_OUTPUT(fmt->type);
	bool ten_bit = hevc && hevc->ten_bit;

	memset(pix, 0, sizeof(*pix));
	pix->width = format->width;
	pix->height = format->height;
	if (raw)
		pix->pixelformat = hevc ? hevc->pixelformat : format->pixelformat;
	else
		pix->pixelformat = hevc ? V4L2_PIX_FMT_HEVC : V4L2_PIX_FMT_H264;
	pix->field = V4L2_FIELD_NONE;
	pix->colorspace = V4L2_COLORSPACE_REC709;
	pix->num_planes = 1;
	pix->plane_fmt[0].sizeimage = ave_plane_size(format, hevc, fmt->type);
	pix->plane_fmt[0].bytesperline = raw ? format->width * (ten_bit ? 2 : 1) : 0;
}

static u32 ave_requested_codec(const struct ave_context *ctx, const struct v4l2_format *fmt)
{
	if (V4L2_TYPE_IS_OUTPUT(fmt->type))
		return ctx->codec;

	if (fmt->fmt.pix_mp.pixelformat == V4L2_PIX_FMT_HEVC)
		return AVE_CODEC_HEVC;

	return AVE_CODEC_AVC;
}

static const struct ave_hevc_format *
ave_requested_hevc_format(const struct ave_context *ctx, const struct v4l2_format *fmt, u32 codec)
{
	unsigned int i;

	if (codec != AVE_CODEC_HEVC)
		return NULL;

	if (V4L2_TYPE_IS_OUTPUT(fmt->type))
		for (i = 0; i < ARRAY_SIZE(ave_hevc_formats); i++)
			if (fmt->fmt.pix_mp.pixelformat == ave_hevc_formats[i].pixelformat)
				return &ave_hevc_formats[i];

	return ctx->hevc_format ?: &ave_hevc_formats[1];
}

static int ave_hevc_default_profile(const struct ave_hevc_format *format)
{
	if (format->chroma != AVE_HEVC_420)
		return V4L2_MPEG_VIDEO_HEVC_PROFILE_REXT;
	return format->ten_bit ? V4L2_MPEG_VIDEO_HEVC_PROFILE_MAIN_10 :
				 V4L2_MPEG_VIDEO_HEVC_PROFILE_MAIN;
}

static bool ave_hevc_profile_matches_format(struct ave_context *ctx,
					    const struct ave_hevc_format *format)
{
	int profile = v4l2_ctrl_g_ctrl(ctx->hevc_profile);

	if (profile == V4L2_MPEG_VIDEO_HEVC_PROFILE_MAIN_STILL_PICTURE)
		return format->chroma == AVE_HEVC_420 && !format->ten_bit;
	return profile == ave_hevc_default_profile(format);
}

static const struct ave_avc_format *
ave_requested_format(const struct ave_context *ctx, const struct v4l2_format *fmt, u32 codec)
{
	if (codec == AVE_CODEC_HEVC)
		return &ave_avc_formats[0];
	if (!V4L2_TYPE_IS_OUTPUT(fmt->type))
		return ctx->format;

	if (fmt->fmt.pix_mp.pixelformat == V4L2_PIX_FMT_NV16)
		return &ave_avc_422_format;
	if (fmt->fmt.pix_mp.pixelformat == V4L2_PIX_FMT_NV24)
		return &ave_avc_444_format;

	return v4l2_find_nearest_size(ave_avc_formats, ARRAY_SIZE(ave_avc_formats), width, height,
				      fmt->fmt.pix_mp.width, fmt->fmt.pix_mp.height);
}

static int ave_fmt(struct file *file, void *priv, struct v4l2_format *fmt)
{
	struct ave_context *ctx = container_of(file_to_v4l2_fh(file), struct ave_context, fh);

	ave_fill_format(fmt, ctx->format, ctx->hevc_format);
	return 0;
}

static int ave_try_fmt(struct file *file, void *priv, struct v4l2_format *fmt)
{
	struct ave_context *ctx = container_of(file_to_v4l2_fh(file), struct ave_context, fh);
	u32 codec = ave_requested_codec(ctx, fmt);

	ave_fill_format(fmt, ave_requested_format(ctx, fmt, codec),
			ave_requested_hevc_format(ctx, fmt, codec));
	return 0;
}

static int ave_set_fmt(struct file *file, void *priv, struct v4l2_format *fmt)
{
	struct v4l2_fh *fh = file_to_v4l2_fh(file);
	struct ave_context *ctx = container_of(fh, struct ave_context, fh);
	struct vb2_queue *q = v4l2_m2m_get_vq(fh->m2m_ctx, fmt->type);
	struct vb2_queue *dst = v4l2_m2m_get_dst_vq(fh->m2m_ctx);
	struct vb2_queue *src = v4l2_m2m_get_src_vq(fh->m2m_ctx);
	u32 codec = ave_requested_codec(ctx, fmt);
	const struct ave_avc_format *format = ave_requested_format(ctx, fmt, codec);
	const struct ave_hevc_format *hevc = ave_requested_hevc_format(ctx, fmt, codec);
	int ret;

	if (vb2_is_busy(q) ||
	    ((codec != ctx->codec || format != ctx->format || hevc != ctx->hevc_format) &&
	     (vb2_is_busy(src) || vb2_is_busy(dst))))
		return -EBUSY;
	if (hevc && !ave_hevc_profile_matches_format(ctx, hevc)) {
		ret = v4l2_ctrl_s_ctrl(ctx->hevc_profile, ave_hevc_default_profile(hevc));
		if (ret)
			return ret;
	}
	if (format != ctx->format) {
		unsigned int level = format->v4l2_level;

		ret = v4l2_ctrl_modify_range(ctx->h264_level, level, level, 0, level);
		if (ret)
			return ret;
	}
	if (format->v4l2_profile != ctx->format->v4l2_profile) {
		unsigned int profile = format->v4l2_profile;
		unsigned int high = V4L2_MPEG_VIDEO_H264_PROFILE_HIGH;

		if (profile)
			ret = v4l2_ctrl_modify_range(ctx->h264_profile, profile, profile, 0, profile);
		else
			ret = v4l2_ctrl_modify_range(ctx->h264_profile, 0,
						     V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_HIGH,
						     ave_h264_skip_profiles, high);
		if (ret)
			return ret;
	}
	ctx->codec = codec;
	ctx->hevc_format = hevc;
	ctx->format = format;
	return ave_fmt(file, priv, fmt);
}

static int ave_queue_setup(struct vb2_queue *q, unsigned int *buffers,
			   unsigned int *planes, unsigned int sizes[], struct device *devs[])
{
	struct ave_context *ctx = vb2_get_drv_priv(q);
	unsigned int size = ave_plane_size(ctx->format, ctx->hevc_format, q->type);

	if (*planes)
		return *planes == 1 && sizes[0] >= size ? 0 : -EINVAL;
	*planes = 1;
	sizes[0] = size;
	return 0;
}

static int ave_buf_prepare(struct vb2_buffer *buf)
{
	struct ave_context *ctx = vb2_get_drv_priv(buf->vb2_queue);
	unsigned int size = ave_plane_size(ctx->format, ctx->hevc_format,
					   buf->vb2_queue->type);
	unsigned int offset = buf->planes[0].data_offset;

	if (vb2_plane_size(buf, 0) < size)
		return -EINVAL;
	if (V4L2_TYPE_IS_OUTPUT(buf->vb2_queue->type)) {
		unsigned int used = vb2_get_plane_payload(buf, 0);

		if (offset > used || used - offset < size)
			return -EINVAL;
		to_vb2_v4l2_buffer(buf)->field = V4L2_FIELD_NONE;
	}
	return 0;
}

static void ave_buf_queue(struct vb2_buffer *buf)
{
	struct ave_context *ctx = vb2_get_drv_priv(buf->vb2_queue);

	v4l2_m2m_buf_queue(ctx->fh.m2m_ctx, to_vb2_v4l2_buffer(buf));
}

static void ave_return_buffers(struct vb2_queue *q, enum vb2_buffer_state state)
{
	struct ave_context *ctx = vb2_get_drv_priv(q);
	struct vb2_v4l2_buffer *buf;

	for (;;) {
		if (V4L2_TYPE_IS_OUTPUT(q->type))
			buf = v4l2_m2m_src_buf_remove(ctx->fh.m2m_ctx);
		else
			buf = v4l2_m2m_dst_buf_remove(ctx->fh.m2m_ctx);
		if (!buf)
			return;
		v4l2_m2m_buf_done(buf, state);
	}
}

static int ave_start_streaming(struct vb2_queue *q, unsigned int count)
{
	struct ave_context *ctx = vb2_get_drv_priv(q);
	struct apple_ave *ave = ctx->ave;
	int ret = -EBUSY;

	if (ave->owner && ave->owner != ctx)
		goto return_buffers;

	if (!ave->owner) {
		if (ctx->hevc_format && !ave_hevc_profile_matches_format(ctx, ctx->hevc_format)) {
			ret = -EINVAL;
			goto return_buffers;
		}
		ret = ave_start_session(ctx);
		if (ret)
			goto return_buffers;
		v4l2_ctrl_grab(ctx->codec == AVE_CODEC_HEVC ? ctx->hevc_profile :
							   ctx->h264_profile, true);
		ctx->frame = 0;
		WRITE_ONCE(ctx->failed, false);
		ave->owner = ctx;
	}

	v4l2_m2m_update_start_streaming_state(ctx->fh.m2m_ctx, q);
	return 0;

return_buffers:
	ave_return_buffers(q, VB2_BUF_STATE_QUEUED);
	return ret;
}

static void ave_stop_streaming(struct vb2_queue *q)
{
	struct ave_context *ctx = vb2_get_drv_priv(q);
	struct apple_ave *ave = ctx->ave;

	/* The mem2mem core has waited for the running job to finish. */
	cancel_work_sync(&ctx->encode_work);
	if (ave->owner == ctx) {
		ave_stop_session(ctx);
		ave->owner = NULL;
		v4l2_ctrl_grab(ctx->codec == AVE_CODEC_HEVC ? ctx->hevc_profile :
							   ctx->h264_profile, false);
	}
	ave_return_buffers(q, VB2_BUF_STATE_ERROR);
	v4l2_m2m_update_stop_streaming_state(ctx->fh.m2m_ctx, q);
}

static const struct vb2_ops ave_queue_ops = {
	.queue_setup = ave_queue_setup,
	.buf_prepare = ave_buf_prepare,
	.buf_queue = ave_buf_queue,
	.start_streaming = ave_start_streaming,
	.stop_streaming = ave_stop_streaming,
};

static int ave_queue_init(void *priv, struct vb2_queue *src, struct vb2_queue *dst)
{
	struct ave_context *ctx = priv;
	struct vb2_queue *queues[] = { src, dst };
	unsigned int i;

	src->type = V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE;
	dst->type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
	for (i = 0; i < ARRAY_SIZE(queues); i++) {
		struct vb2_queue *q = queues[i];
		int ret;

		q->io_modes = VB2_MMAP;
		q->drv_priv = ctx;
		q->buf_struct_size = sizeof(struct v4l2_m2m_buffer);
		q->ops = &ave_queue_ops;
		q->mem_ops = &vb2_vmalloc_memops;
		q->timestamp_flags = V4L2_BUF_FLAG_TIMESTAMP_COPY;
		q->lock = &ctx->ave->lock;
		q->dev = ctx->ave->dev;
		ret = vb2_queue_init(q);
		if (ret)
			return ret;
	}
	return 0;
}

static int ave_encoder_cmd(struct file *file, void *priv, struct v4l2_encoder_cmd *cmd)
{
	struct ave_context *ctx = container_of(file_to_v4l2_fh(file), struct ave_context, fh);
	int ret;

	mutex_lock(&ctx->state_lock);
	ret = v4l2_m2m_ioctl_encoder_cmd(file, priv, cmd);
	mutex_unlock(&ctx->state_lock);
	return ret;
}

static const struct v4l2_ioctl_ops ave_ioctl_ops = {
	.vidioc_querycap = ave_querycap,
	.vidioc_enum_fmt_vid_cap = ave_enum_fmt,
	.vidioc_enum_fmt_vid_out = ave_enum_fmt,
	.vidioc_enum_framesizes = ave_enum_framesizes,
	.vidioc_enum_frameintervals = ave_enum_frameintervals,
	.vidioc_g_fmt_vid_cap_mplane = ave_fmt,
	.vidioc_g_fmt_vid_out_mplane = ave_fmt,
	.vidioc_try_fmt_vid_cap_mplane = ave_try_fmt,
	.vidioc_try_fmt_vid_out_mplane = ave_try_fmt,
	.vidioc_s_fmt_vid_cap_mplane = ave_set_fmt,
	.vidioc_s_fmt_vid_out_mplane = ave_set_fmt,
	.vidioc_reqbufs = v4l2_m2m_ioctl_reqbufs,
	.vidioc_create_bufs = v4l2_m2m_ioctl_create_bufs,
	.vidioc_querybuf = v4l2_m2m_ioctl_querybuf,
	.vidioc_prepare_buf = v4l2_m2m_ioctl_prepare_buf,
	.vidioc_qbuf = v4l2_m2m_ioctl_qbuf,
	.vidioc_dqbuf = v4l2_m2m_ioctl_dqbuf,
	.vidioc_streamon = v4l2_m2m_ioctl_streamon,
	.vidioc_streamoff = v4l2_m2m_ioctl_streamoff,
	.vidioc_encoder_cmd = ave_encoder_cmd,
	.vidioc_try_encoder_cmd = v4l2_m2m_ioctl_try_encoder_cmd,
};

static void ave_encode_work(struct work_struct *work)
{
	struct ave_context *ctx = container_of(work, struct ave_context, encode_work);
	struct v4l2_m2m_ctx *m2m = ctx->fh.m2m_ctx;
	struct vb2_v4l2_buffer *src = v4l2_m2m_next_src_buf(m2m);
	struct vb2_v4l2_buffer *dst = v4l2_m2m_next_dst_buf(m2m);
	const u8 *raw = vb2_plane_vaddr(&src->vb2_buf, 0);
	u8 *bitstream = vb2_plane_vaddr(&dst->vb2_buf, 0);
	enum vb2_buffer_state state = VB2_BUF_STATE_DONE;
	bool keyframe;
	int ret;

	raw += src->planes[0].data_offset;
	if (ctx->codec == AVE_CODEC_HEVC)
		ret = ave_hevc_encode(ctx->ave, ctx->hevc_format, ctx->frame, raw, bitstream,
				      vb2_plane_size(&dst->vb2_buf, 0), &keyframe);
	else
		ret = ave_avc_encode(ctx->ave, ctx->format, ctx->frame, raw, bitstream,
				     vb2_plane_size(&dst->vb2_buf, 0), &keyframe);

	mutex_lock(&ctx->state_lock);
	v4l2_m2m_buf_copy_metadata(src, dst);
	dst->flags &= ~(V4L2_BUF_FLAG_KEYFRAME | V4L2_BUF_FLAG_PFRAME | V4L2_BUF_FLAG_LAST);
	if (ret < 0) {
		dev_err_ratelimited(ctx->ave->dev, "encode failed: %d\n", ret);
		WRITE_ONCE(ctx->failed, true);
		vb2_queue_error(v4l2_m2m_get_src_vq(m2m));
		vb2_queue_error(v4l2_m2m_get_dst_vq(m2m));
		state = VB2_BUF_STATE_ERROR;
		ret = 0;
	} else {
		dst->flags |= keyframe ? V4L2_BUF_FLAG_KEYFRAME : V4L2_BUF_FLAG_PFRAME;
	}
	dst->sequence = ctx->frame;
	src->sequence = ctx->frame++;
	dst->planes[0].data_offset = 0;
	vb2_set_plane_payload(&dst->vb2_buf, 0, ret);
	if (v4l2_m2m_is_last_draining_src_buf(m2m, src)) {
		dst->flags |= V4L2_BUF_FLAG_LAST;
		v4l2_m2m_mark_stopped(m2m);
	}
	v4l2_m2m_buf_done_and_job_finish(ctx->ave->m2m, m2m, state);
	mutex_unlock(&ctx->state_lock);
}

static void ave_device_run(void *priv)
{
	struct ave_context *ctx = priv;

	schedule_work(&ctx->encode_work);
}

static int ave_job_ready(void *priv)
{
	struct ave_context *ctx = priv;

	return !READ_ONCE(ctx->failed);
}

static const struct v4l2_m2m_ops ave_m2m_ops = {
	.device_run = ave_device_run,
	.job_ready = ave_job_ready,
};

static int ave_open(struct file *file)
{
	const unsigned int level = V4L2_MPEG_VIDEO_H264_LEVEL_1_2;
	const unsigned int hevc_level_id = V4L2_MPEG_VIDEO_HEVC_LEVEL_2;
	struct apple_ave *ave = video_drvdata(file);
	struct ave_context *ctx;
	struct v4l2_ctrl *hevc_level;
	int ret;

	ctx = kzalloc_obj(*ctx);
	if (!ctx)
		return -ENOMEM;
	ctx->ave = ave;
	ctx->codec = AVE_CODEC_AVC;
	ctx->format = &ave_avc_formats[0];
	mutex_init(&ctx->state_lock);
	INIT_WORK(&ctx->encode_work, ave_encode_work);
	v4l2_fh_init(&ctx->fh, &ave->video);
	v4l2_ctrl_handler_init(&ctx->controls, 4);
	ctx->h264_profile = v4l2_ctrl_new_std_menu(&ctx->controls, NULL,
						 V4L2_CID_MPEG_VIDEO_H264_PROFILE,
						 V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_HIGH,
						 ave_h264_skip_profiles,
						 V4L2_MPEG_VIDEO_H264_PROFILE_HIGH);
	ctx->h264_level = v4l2_ctrl_new_std_menu(&ctx->controls, NULL, V4L2_CID_MPEG_VIDEO_H264_LEVEL,
						level, 0, level);
	ctx->hevc_profile = v4l2_ctrl_new_std_menu(&ctx->controls, NULL,
						 V4L2_CID_MPEG_VIDEO_HEVC_PROFILE,
						 V4L2_MPEG_VIDEO_HEVC_PROFILE_REXT, 0,
						 V4L2_MPEG_VIDEO_HEVC_PROFILE_MAIN_10);
	hevc_level = v4l2_ctrl_new_std_menu(&ctx->controls, NULL, V4L2_CID_MPEG_VIDEO_HEVC_LEVEL,
					  hevc_level_id, 0, hevc_level_id);
	if (ctx->controls.error) {
		ret = ctx->controls.error;
		goto free_context;
	}
	ret = v4l2_ctrl_modify_range(ctx->h264_level, level, level, 0, level);
	if (ret)
		goto free_context;
	ret = v4l2_ctrl_modify_range(hevc_level, hevc_level_id, hevc_level_id, 0, hevc_level_id);
	if (ret)
		goto free_context;
	ctx->fh.ctrl_handler = &ctx->controls;
	ctx->fh.m2m_ctx = v4l2_m2m_ctx_init(ave->m2m, ctx, ave_queue_init);
	if (IS_ERR(ctx->fh.m2m_ctx)) {
		ret = PTR_ERR(ctx->fh.m2m_ctx);
		goto free_context;
	}

	v4l2_fh_add(&ctx->fh, file);
	return 0;

free_context:
	v4l2_fh_exit(&ctx->fh);
	v4l2_ctrl_handler_free(&ctx->controls);
	kfree(ctx);
	return ret;
}

static int ave_release(struct file *file)
{
	struct ave_context *ctx = container_of(file_to_v4l2_fh(file), struct ave_context, fh);
	struct apple_ave *ave = ctx->ave;

	mutex_lock(&ave->lock);
	v4l2_m2m_ctx_release(ctx->fh.m2m_ctx);
	cancel_work_sync(&ctx->encode_work);
	mutex_unlock(&ave->lock);
	v4l2_fh_del(&ctx->fh, file);
	v4l2_fh_exit(&ctx->fh);
	v4l2_ctrl_handler_free(&ctx->controls);
	kfree(ctx);
	return 0;
}

static const struct v4l2_file_operations ave_fops = {
	.owner = THIS_MODULE,
	.open = ave_open,
	.release = ave_release,
	.poll = v4l2_m2m_fop_poll,
	.mmap = v4l2_m2m_fop_mmap,
	.unlocked_ioctl = video_ioctl2,
};

static int ave_probe_transport(struct platform_device *pdev, struct apple_ave *ave)
{
	const struct dev_pm_domain_attach_data pd_data = {
		.pd_flags = PD_FLAG_DEV_LINK_ON,
	};
	struct dev_pm_domain_list *domains;
	struct device *dev = &pdev->dev;
	int ret;

	ave->abi_v26 = !!of_device_get_match_data(dev);
	ret = ave_check_resident_firmware(ave);
	if (ret)
		return dev_err_probe(dev, ret, "resident firmware mappings unavailable\n");

	ret = dma_set_mask_and_coherent(dev, DMA_BIT_MASK(42));
	if (ret)
		return ret;

	ave->mbox = devm_platform_ioremap_resource_byname(pdev, "mbox");
	if (IS_ERR(ave->mbox))
		return PTR_ERR(ave->mbox);
	ave->coproc = devm_platform_ioremap_resource_byname(pdev, "coproc");
	if (IS_ERR(ave->coproc))
		return PTR_ERR(ave->coproc);

	ave->boot = dmam_alloc_coherent(dev, AVE_BOOT_BYTES, &ave->boot_dma, GFP_KERNEL);
	ave->work = dmam_alloc_coherent(dev, AVE_WORK_BYTES, &ave->work_dma, GFP_KERNEL);
	ave->scratch.cpu = dmam_alloc_coherent(dev, AVE_SCRATCH_BYTES, &ave->scratch.dma, GFP_KERNEL);
	if (!ave->boot || !ave->work || !ave->scratch.cpu)
		return -ENOMEM;

	ret = devm_pm_domain_attach_list(dev, &pd_data, &domains);
	if (ret < 0)
		return dev_err_probe(dev, ret, "failed to attach power domains\n");
	if (ret != 4)
		return -ENODEV;

	return devm_pm_runtime_enable(dev);
}

static void ave_v4l2_release(struct v4l2_device *v4l2)
{
	struct apple_ave *ave = container_of(v4l2, struct apple_ave, v4l2);

	v4l2_m2m_release(ave->m2m);
	vfree(ave->fw_data_backup);
	kfree(ave);
}

static int apple_ave_probe(struct platform_device *pdev)
{
	struct apple_ave *ave;
	struct video_device *video;
	int ret;

	ave = kzalloc_obj(*ave);
	if (!ave)
		return -ENOMEM;
	ave->dev = &pdev->dev;
	mutex_init(&ave->lock);

	ret = ave_probe_transport(pdev, ave);
	if (ret)
		goto free_ave;

	ret = v4l2_device_register(ave->dev, &ave->v4l2);
	if (ret)
		goto free_ave;
	ave->v4l2.release = ave_v4l2_release;

	ave->m2m = v4l2_m2m_init(&ave_m2m_ops);
	if (IS_ERR(ave->m2m)) {
		ret = PTR_ERR(ave->m2m);
		v4l2_device_unregister(&ave->v4l2);
		goto free_ave;
	}

	video = &ave->video;
	strscpy(video->name, "Apple Video Encoder", sizeof(video->name));
	video->v4l2_dev = &ave->v4l2;
	video->fops = &ave_fops;
	video->ioctl_ops = &ave_ioctl_ops;
	video->release = video_device_release_empty;
	video->lock = &ave->lock;
	video->vfl_dir = VFL_DIR_M2M;
	video->device_caps = V4L2_CAP_VIDEO_M2M_MPLANE | V4L2_CAP_STREAMING;
	video_set_drvdata(video, ave);
	platform_set_drvdata(pdev, ave);
	ret = video_register_device(video, VFL_TYPE_VIDEO, -1);
	if (ret) {
		v4l2_device_unregister(&ave->v4l2);
		v4l2_device_put(&ave->v4l2);
	}
	return ret;

free_ave:
	vfree(ave->fw_data_backup);
	kfree(ave);
	return ret;
}

static void apple_ave_remove(struct platform_device *pdev)
{
	struct apple_ave *ave = platform_get_drvdata(pdev);
	struct ave_context *ctx;

	video_unregister_device(&ave->video);
	mutex_lock(&ave->lock);
	v4l2_m2m_suspend(ave->m2m);
	ctx = ave->owner;
	if (ctx) {
		vb2_queue_error(v4l2_m2m_get_src_vq(ctx->fh.m2m_ctx));
		vb2_queue_error(v4l2_m2m_get_dst_vq(ctx->fh.m2m_ctx));
		ave->owner = NULL;
	}
	if (ave->firmware_ready)
		ave_power_down(ave);
	else if (ave->fw_data_map && ave->fw_data_backup && ave->fw_data_len) {
		memcpy(ave->fw_data_map, ave->fw_data_backup, ave->fw_data_len);
		dma_wmb();
	}
	mutex_unlock(&ave->lock);

	v4l2_device_unregister(&ave->v4l2);
	v4l2_device_put(&ave->v4l2);
}

static int apple_ave_suspend(struct device *dev)
{
	struct apple_ave *ave = dev_get_drvdata(dev);

	mutex_lock(&ave->lock);
	if (ave->owner) {
		mutex_unlock(&ave->lock);
		return -EBUSY;
	}
	if (ave->firmware_ready)
		ave_power_down(ave);
	mutex_unlock(&ave->lock);
	return 0;
}

static DEFINE_SIMPLE_DEV_PM_OPS(apple_ave_pm_ops, apple_ave_suspend, NULL);

static const struct of_device_id apple_ave_match[] = {
	{ .compatible = "apple,t8140-ave", .data = (void *)1 },
	{ .compatible = "apple,t6041-ave", .data = (void *)1 },
	{ .compatible = "apple,t8142-ave" },
	{ .compatible = "apple,t6050-ave" },
	{ }
};
MODULE_DEVICE_TABLE(of, apple_ave_match);

static struct platform_driver apple_ave_driver = {
	.probe = apple_ave_probe,
	.remove = apple_ave_remove,
	.driver = {
		.name = "apple-ave",
		.of_match_table = apple_ave_match,
		.pm = pm_sleep_ptr(&apple_ave_pm_ops),
	},
};
module_platform_driver(apple_ave_driver);

MODULE_DESCRIPTION("Apple Video Encoder");
MODULE_LICENSE("GPL");
