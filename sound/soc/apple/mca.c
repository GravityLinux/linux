// SPDX-License-Identifier: GPL-2.0-only
//
// Apple SoCs MCA driver
//
// Copyright (C) The Asahi Linux Contributors
//
// The MCA peripheral is made up of a number of identical units called clusters.
// Each cluster has its separate clock parent, SYNC signal generator, carries
// four SERDES units and has a dedicated I2S port on the SoC's periphery.
//
// The clusters can operate independently, or can be combined together in a
// configurable manner. We mostly treat them as self-contained independent
// units and don't configure any cross-cluster connections except for the I2S
// ports. The I2S ports can be routed to any of the clusters (irrespective
// of their native cluster). We map this onto ASoC's (DPCM) notion of backend
// and frontend DAIs. The 'cluster guts' are frontends which are dynamically
// routed to backend I2S ports.
//
// DAI references in devicetree are resolved to backends. The routing between
// frontends and backends is determined by the machine driver in the DAPM paths
// it supplies.

#include <linux/bitfield.h>
#include <linux/clk.h>
#include <linux/dma-mapping.h>
#include <linux/init.h>
#include <linux/iopoll.h>
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/dmaengine.h>
#include <linux/of.h>
#include <linux/property.h>
#include <linux/of_clk.h>
#include <linux/of_dma.h>
#include <linux/platform_device.h>
#include <linux/pm_domain.h>
#include <linux/regmap.h>
#include <linux/reset.h>
#include <linux/slab.h>

#include <sound/core.h>
#include <sound/pcm.h>
#include <sound/pcm_params.h>
#include <sound/soc.h>

#include "mca.h"
#include "speaker_safety.h"
#include <sound/dmaengine_pcm.h>

#define USE_RXB_FOR_CAPTURE

/* Relative to cluster base */
#define REG_STATUS		0x0
#define STATUS_MCLK_EN		BIT(0)
#define REG_MCLK_CONF		0x4
#define MCLK_CONF_DIV		GENMASK(11, 8)

#define REG_SYNCGEN_STATUS	0x100
#define SYNCGEN_STATUS_EN	BIT(0)
#define REG_SYNCGEN_MCLK_SEL	0x104
#define SYNCGEN_MCLK_SEL	GENMASK(3, 0)
#define REG_SYNCGEN_HI_PERIOD	0x108
#define REG_SYNCGEN_LO_PERIOD	0x10c

#define REG_PORT_ENABLES	0x600
#define PORT_ENABLES_CLOCKS	GENMASK(2, 1)
#define PORT_ENABLES_TX_DATA	BIT(3)
#define REG_PORT_CLOCK_SEL	0x604
#define PORT_CLOCK_SEL		GENMASK(11, 8)
#define REG_PORT_DATA_SEL	0x608
#define PORT_DATA_SEL_TXA(cl)	(1 << ((cl)*2))
#define PORT_DATA_SEL_TXB(cl)	(2 << ((cl)*2))

#define REG_INTSTATE		0x700
#define REG_INTMASK		0x704

/* Bases of serdes units (relative to cluster) */
#define CLUSTER_RXA_OFF	0x200
#define CLUSTER_TXA_OFF	0x300
#define CLUSTER_RXB_OFF	0x400
#define CLUSTER_TXB_OFF	0x500

#define CLUSTER_TX_OFF	CLUSTER_TXA_OFF

#ifndef USE_RXB_FOR_CAPTURE
#define CLUSTER_RX_OFF	CLUSTER_RXA_OFF
#else
#define CLUSTER_RX_OFF	CLUSTER_RXB_OFF
#endif

/* Relative to serdes unit base */
#define REG_SERDES_STATUS	0x00
#define SERDES_STATUS_EN	BIT(0)
#define SERDES_STATUS_RST	BIT(1)
#define REG_TX_SERDES_CONF	0x04
#define REG_RX_SERDES_CONF	0x08
#define SERDES_CONF_NCHANS	GENMASK(3, 0)
#define SERDES_CONF_WIDTH_MASK	GENMASK(8, 4)
#define SERDES_CONF_WIDTH_16BIT 0x40
#define SERDES_CONF_WIDTH_20BIT 0x80
#define SERDES_CONF_WIDTH_24BIT 0xc0
#define SERDES_CONF_WIDTH_32BIT 0x100
#define SERDES_CONF_BCLK_POL	0x400
#define SERDES_CONF_LSB_FIRST	0x800
#define SERDES_CONF_UNK1	BIT(12)
#define SERDES_CONF_UNK2	BIT(13)
#define SERDES_CONF_UNK3	BIT(14)
#define SERDES_CONF_NO_DATA_FEEDBACK	BIT(15)
#define SERDES_CONF_SYNC_SEL	GENMASK(18, 16)
#define REG_TX_SERDES_BITSTART	0x08
#define REG_RX_SERDES_BITSTART	0x0c
#define REG_TX_SERDES_SLOTMASK	0x0c
#define REG_RX_SERDES_SLOTMASK	0x10
#define REG_RX_SERDES_PORT	0x04

/* Relative to switch base */
#define REG_DMA_ADAPTER_B(cl)	(0x8000 * (cl) + 0x4000)
#define DMA_ADAPTER_TX_LSB_PAD	GENMASK(4, 0)
#define DMA_ADAPTER_TX_NCHANS	GENMASK(6, 5)
#define DMA_ADAPTER_RX_MSB_PAD	GENMASK(12, 8)
#define DMA_ADAPTER_RX_NCHANS	GENMASK(14, 13)
#define DMA_ADAPTER_NCHANS	GENMASK(22, 20)

#define SWITCH_STRIDE	0x8000
#define CLUSTER_STRIDE	0x4000

/* T8132 only, relative to controller base: staged enables and their latch */
#define REG_T8132_OUTPUT_CLOCK_SEL(n)	(0x100 + 4 * (n))
#define REG_T8132_OUTPUT_SET	0x140
#define REG_T8132_OUTPUT_CLR	0x144
#define REG_T8132_RX_SET	0x150
#define REG_T8132_RX_CLR	0x154
#define REG_T8132_RX_STATUS	0x158	/* receivers enabled after the latch */
#define REG_T8132_TX_SET	0x160
#define REG_T8132_TX_CLR	0x164
#define REG_T8132_LATCH		0x170
/* T8132 only, relative to switch base */
#define REG_T8132_SWITCH_UNK_04	0x4
#define T8132_SWITCH_RX_EN	BIT(4)	/* receive DMA requests; macOS speakers: 0x11 */
#define REG_T8132_SWITCH_UNK_08	0x8

#define MAX_NCLUSTERS	6

#define APPLE_MCA_FMTBITS (SNDRV_PCM_FMTBIT_S16_LE | \
			   SNDRV_PCM_FMTBIT_S24_LE | \
			   SNDRV_PCM_FMTBIT_S32_LE)

struct mca_cluster {
	int no;
	__iomem void *base;
	struct mca_data *host;
	struct device *pd_dev;
	struct clk *clk_parent;
	struct dma_chan *dma_chans[SNDRV_PCM_STREAM_LAST + 1];

	bool clk_provider;
	/* Capture follows the clocks of this cluster's playback (see mca_capture_follows()) */
	bool capture_follows;

	bool port_clk_started[SNDRV_PCM_STREAM_LAST + 1];
	int port_clk_driver; /* The cluster driving this cluster's port */

	bool clocks_in_use[SNDRV_PCM_STREAM_LAST + 1];
	struct device_link *pd_link;
	/* Keeps this cluster's domain up while another cluster's FE uses its port */
	struct device_link *port_pd_link[SNDRV_PCM_STREAM_LAST + 1];

	/* In case of clock consumer FE */
	int syncgen_in_use;

	/* T8132: streams of this FE holding its staged output enable */
	unsigned int output_users;
	/* T8132: capture DMA requests enabled (switch unit 0x04 bit 4) */
	bool rx_req;
	/*
	 * T8132 serializer state for the staged enables. A following capture is
	 * armed by its own trigger but receives only while playback runs; when
	 * playback stops, the capture is suspended so that it restarts with its
	 * DMA aligned to the frame (see mca_fe_trigger_staged()).
	 */
	bool tx_running, rx_armed, rx_running;
	struct snd_pcm *follower_pcm;
	struct work_struct follower_work;

	unsigned int bclk_ratio;
	unsigned long configured_bclk;
	u32 mclk_sel_flags;

	/*
	 * Masks etc. picked up via the set_tdm_slot method, per direction:
	 * one frontend can transmit 32-bit slots while it receives 16-bit ones.
	 */
	int tdm_slots[SNDRV_PCM_STREAM_LAST + 1];
	int tdm_slot_width[SNDRV_PCM_STREAM_LAST + 1];
	unsigned int tdm_mask[SNDRV_PCM_STREAM_LAST + 1];

	/* Explicitly marked by macaudio when a speaker lease constrains this FE. */
	bool lease_constrained[SNDRV_PCM_STREAM_LAST + 1];
};

struct mca_data {
	struct device *dev;

	__iomem void *switch_base;
	__iomem void *base;
	const struct mca_variant *variant;

	struct device *pd_dev;
	struct reset_control *rstc;
	struct device_link *pd_link;

	/* Mutex for accessing port_clk_driver of foreign clusters */
	struct mutex port_mutex;

	int nclusters;
	struct mca_cluster clusters[] __counted_by(nclusters);
};

/*
 * Per-SoC layout and capabilities. Register offsets throughout this file
 * follow the T8103 cluster layout; group_off[] relocates each 0x100 group of
 * that layout within a cluster, so the T8103 mapping is the identity.
 */
#define MCA_GROUP_UNMAPPED	0xffffffff

struct mca_variant {
	unsigned int cluster_stride;
	unsigned int aperture_size;
	unsigned int adapter_stride;
	unsigned int group_off[8];
	unsigned int switch_off;	/* inside the cluster region if switch_in_cluster */
	bool switch_in_cluster;
	u32 mclk_sel_flags;		/* extra bits in REG_SYNCGEN_MCLK_SEL */
	u32 dma_adapter_flags;		/* constant bits of the DMA adapter word */
	unsigned int dma_adapter_nchans; /* fixed NCHANS field, 0: the stream's channels */
	bool serdes_reset;		/* pulse SERDES_STATUS_RST before starting */
	bool staged_enables;		/* enables are staged and latched, not serdes EN */
	bool port_pd;			/* a port unit needs its own cluster's domain */
	bool cluster_divider;		/* divide a fixed parent instead of setting its rate */
	bool has_rx;
	bool clk_consumer;
	bool capture_follower;		/* consumer requests make capture follow playback */
	/* receive serializer register offsets within its unit */
	u8 rx_conf, rx_bitstart, rx_slotmask, rx_port;
};

static const struct mca_variant mca_t8103_variant = {
	.cluster_stride = CLUSTER_STRIDE,
	.adapter_stride = SWITCH_STRIDE,
	.group_off = { 0x000, 0x100, 0x200, 0x300, 0x400, 0x500, 0x600, 0x700 },
	.dma_adapter_flags = FIELD_PREP_CONST(DMA_ADAPTER_TX_NCHANS, 0x2) |
			     FIELD_PREP_CONST(DMA_ADAPTER_RX_NCHANS, 0x2),
	.serdes_reset = true,
	.has_rx = true,
	.clk_consumer = true,
	.rx_conf = REG_RX_SERDES_CONF,
	.rx_bitstart = REG_RX_SERDES_BITSTART,
	.rx_slotmask = REG_RX_SERDES_SLOTMASK,
	.rx_port = REG_RX_SERDES_PORT,
};

/*
 * T8132 has separate banks for clocks, ports, serializers and adapters.
 * Each bank contains 0x100-byte units; the global enable registers are shared.
 * The receive serializers (bank 0x4000, used as the RXB unit, so the DMA
 * channel is "rx<n>b") lay out their registers like the
 * transmit ones: configuration at 0x04, bit start 0x08, slot masks 0x0c/0x10
 * and the port mask at 0x14 (macOS speaker sense capture: 0x0001b047,
 * 0xffffff00, ports 0x3).
 */
static const struct mca_variant mca_t8132_variant = {
	.cluster_stride = 0x100,
	.aperture_size = 0xc000,
	.adapter_stride = 0x100,
	/* capture uses the RXB unit (USE_RXB_FOR_CAPTURE): T8132's receive bank */
	.group_off = { 0x2000, 0x2020, MCA_GROUP_UNMAPPED, 0x6000, 0x4000,
		       MCA_GROUP_UNMAPPED, 0x2060, MCA_GROUP_UNMAPPED },
	.switch_off = 0x8000,
	.switch_in_cluster = true,
	.mclk_sel_flags = BIT(9),
	.dma_adapter_flags = BIT(29),
	/*
	 * macOS programs 1 here for 2-channel headphone and 4-channel speaker
	 * streams alike; with 4 the ADMAC is no longer paced by the serializer
	 * and drains the buffer in a few milliseconds.
	 */
	.dma_adapter_nchans = 1,
	.staged_enables = true,
	/*
	 * The port units live in their cluster's domain: on J713 the right-hand
	 * speaker amplifiers sit on port 1, fed from cluster 0, and see no
	 * clock unless audio_mca1_m is up as well.
	 */
	.port_pd = true,
	.cluster_divider = true,
	.has_rx = true,
	.capture_follower = true,
	.rx_conf = 0x04,
	.rx_bitstart = 0x08,
	.rx_slotmask = 0x0c,
	.rx_port = 0x14,
};

static void __iomem *mca_reg(struct mca_cluster *cl, unsigned int reg)
{
	unsigned int off = cl->host->variant->group_off[reg >> 8];

	if (WARN_ON_ONCE(off == MCA_GROUP_UNMAPPED))
		off = 0;
	return cl->base + off + (reg & 0xff);
}

static void mca_modify(struct mca_cluster *cl, int regoffset, u32 mask, u32 val)
{
	__iomem void *ptr = mca_reg(cl, regoffset);
	u32 newval;

	newval = (val & mask) | (readl_relaxed(ptr) & ~mask);
	writel_relaxed(newval, ptr);
}

/*
 * Get the cluster of FE or BE DAI
 */
static struct mca_cluster *mca_dai_to_cluster(struct snd_soc_dai *dai)
{
	struct mca_data *mca = snd_soc_dai_get_drvdata(dai);
	/*
	 * FE DAIs are         0 ... nclusters - 1
	 * BE DAIs are nclusters ... 2*nclusters - 1
	 */
	int cluster_no = dai->id % mca->nclusters;

	return &mca->clusters[cluster_no];
}

/*
 * T8132: re-align a serializer to the frame before it starts, by resetting it
 * and re-selecting its sync source as on T8103. Without this, the playback
 * channels and the sense channels land in different TDM slots at every
 * start. The cluster's clocks must run and the serializer must be disabled:
 * touching a receive serializer while it runs, or without clocks, wedges the
 * SoC.
 */
static void mca_t8132_resync(struct mca_cluster *cl, int serdes_unit, int serdes_conf)
{
	mca_modify(cl, serdes_conf, SERDES_CONF_SYNC_SEL,
		   FIELD_PREP(SERDES_CONF_SYNC_SEL, 0));
	mca_modify(cl, serdes_conf, SERDES_CONF_SYNC_SEL,
		   FIELD_PREP(SERDES_CONF_SYNC_SEL, 7));
	mca_modify(cl, serdes_unit + REG_SERDES_STATUS,
		   SERDES_STATUS_EN | SERDES_STATUS_RST, SERDES_STATUS_RST);
	udelay(50);
	mca_modify(cl, serdes_conf, SERDES_CONF_SYNC_SEL,
		   FIELD_PREP(SERDES_CONF_SYNC_SEL, 0));
	mca_modify(cl, serdes_conf, SERDES_CONF_SYNC_SEL,
		   FIELD_PREP(SERDES_CONF_SYNC_SEL, cl->no + 1));
}

/* called before PCM trigger */
static void mca_fe_early_trigger(struct snd_pcm_substream *substream, int cmd,
				 struct snd_soc_dai *dai)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	bool is_tx = substream->stream == SNDRV_PCM_STREAM_PLAYBACK;
	int serdes_unit = is_tx ? CLUSTER_TX_OFF : CLUSTER_RX_OFF;
	int serdes_conf =
		serdes_unit + (is_tx ? REG_TX_SERDES_CONF : cl->host->variant->rx_conf);
	int rx_conf = CLUSTER_RX_OFF + cl->host->variant->rx_conf;

	if (cl->host->variant->staged_enables) {
		if (cmd != SNDRV_PCM_TRIGGER_START && cmd != SNDRV_PCM_TRIGGER_RESUME &&
		    cmd != SNDRV_PCM_TRIGGER_PAUSE_RELEASE)
			return;
		if (is_tx) {
			/* the clocks run from back-end prepare on */
			mca_t8132_resync(cl, serdes_unit, serdes_conf);
			/* an armed following capture starts with this playback */
			if (cl->rx_armed && !cl->rx_running)
				mca_t8132_resync(cl, CLUSTER_RX_OFF, rx_conf);
		} else if (!cl->capture_follows || cl->tx_running) {
			mca_t8132_resync(cl, serdes_unit, serdes_conf);
		}
		return;
	}

	if (!cl->host->variant->serdes_reset)
		return;

	switch (cmd) {
	case SNDRV_PCM_TRIGGER_START:
	case SNDRV_PCM_TRIGGER_RESUME:
	case SNDRV_PCM_TRIGGER_PAUSE_RELEASE:
		mca_modify(cl, serdes_conf, SERDES_CONF_SYNC_SEL,
			   FIELD_PREP(SERDES_CONF_SYNC_SEL, 0));
		mca_modify(cl, serdes_conf, SERDES_CONF_SYNC_SEL,
			   FIELD_PREP(SERDES_CONF_SYNC_SEL, 7));
		mca_modify(cl, serdes_unit + REG_SERDES_STATUS,
			   SERDES_STATUS_EN | SERDES_STATUS_RST,
			   SERDES_STATUS_RST);
		/*
		 * The SERDES cluster needs a bit of time to reset itself
		 * and settle before we start poking it. This is... slow...
		 */
		udelay(50);
		WARN_ON(readl_relaxed(mca_reg(cl, serdes_unit + REG_SERDES_STATUS)) &
			SERDES_STATUS_RST);
		mca_modify(cl, serdes_conf, SERDES_CONF_SYNC_SEL,
			   FIELD_PREP(SERDES_CONF_SYNC_SEL, 0));
		mca_modify(cl, serdes_conf, SERDES_CONF_SYNC_SEL,
			   FIELD_PREP(SERDES_CONF_SYNC_SEL, cl->no + 1));
		/*
		 * ADMAC gets started right after this. This delay seems
		 * to be needed for that to be reliable, e.g. ensure the
		 * clock is stable?
		 */
		udelay(100);
		break;
	default:
		break;
	}
}

/*
 * T8132 stages the output enable and the per-direction serializer enables,
 * then latches them together. The output stays on while either direction of
 * this FE runs.
 */
static void mca_fe_trigger_staged(struct mca_cluster *cl,
				  struct snd_pcm_substream *substream, bool enable)
{
	void __iomem *base = cl->host->base;
	bool is_tx = substream->stream == SNDRV_PCM_STREAM_PLAYBACK;
	bool rx_was_running = cl->rx_running;
	u32 bit = BIT(cl->no);

	if (enable && !cl->output_users++)
		writel_relaxed(bit, base + REG_T8132_OUTPUT_SET);
	else if (!enable && cl->output_users && !--cl->output_users)
		writel_relaxed(bit, base + REG_T8132_OUTPUT_CLR);

	if (is_tx) {
		cl->tx_running = enable;
		writel_relaxed(bit, base + (enable ? REG_T8132_TX_SET : REG_T8132_TX_CLR));
		/*
		 * A following capture receives exactly while playback runs, so
		 * its first word is the first slot of a frame. Its DMA has
		 * consumed a partial frame by the time playback stops, so
		 * suspend it: the reader restarts it, aligned, before the next
		 * playback (speakersafetyd reopens the PCM on ESTRPIPE).
		 */
		if (cl->rx_armed && cl->rx_running != enable) {
			writel_relaxed(bit, base + (enable ? REG_T8132_RX_SET : REG_T8132_RX_CLR));
			cl->rx_running = enable;
			if (!enable)
				schedule_work(&cl->follower_work);
		}
	} else if (cl->capture_follows) {
		cl->rx_armed = enable;
		if (enable)
			cl->follower_pcm = substream->pcm;
		if (enable ? cl->tx_running : cl->rx_running) {
			writel_relaxed(bit, base + (enable ? REG_T8132_RX_SET : REG_T8132_RX_CLR));
			cl->rx_running = enable;
		}
	} else {
		writel_relaxed(bit, base + (enable ? REG_T8132_RX_SET : REG_T8132_RX_CLR));
	}
	writel_relaxed(1, base + REG_T8132_LATCH);

	/*
	 * A receive serializer stopped while the clocks still run keeps the
	 * words of a partial frame. Flush them now, or the next capture DMA
	 * starts with them and its channels are shifted.
	 */
	if (!enable && (is_tx || cl->capture_follows) && rx_was_running && !cl->rx_running) {
		u32 v;

		/* only once the latched disable has taken effect */
		if (readl_relaxed_poll_timeout_atomic(base + REG_T8132_RX_STATUS, v,
						      !(v & bit), 1, 200))
			dev_warn_ratelimited(cl->host->dev,
					     "cluster %d: receiver did not stop, not flushed\n", cl->no);
		else
			mca_t8132_resync(cl, CLUSTER_RX_OFF,
					 CLUSTER_RX_OFF + cl->host->variant->rx_conf);
	}
}

static void mca_follower_work(struct work_struct *work)
{
	struct mca_cluster *cl = container_of(work, struct mca_cluster, follower_work);
	struct snd_pcm *pcm = READ_ONCE(cl->follower_pcm);

	if (pcm && !READ_ONCE(cl->rx_running))
		snd_pcm_suspend_all(pcm);
}

static int mca_fe_trigger(struct snd_pcm_substream *substream, int cmd,
			  struct snd_soc_dai *dai)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	bool is_tx = substream->stream == SNDRV_PCM_STREAM_PLAYBACK;
	int serdes_unit = is_tx ? CLUSTER_TX_OFF : CLUSTER_RX_OFF;
	bool enable;

	switch (cmd) {
	case SNDRV_PCM_TRIGGER_START:
	case SNDRV_PCM_TRIGGER_RESUME:
	case SNDRV_PCM_TRIGGER_PAUSE_RELEASE:
		enable = true;
		break;

	case SNDRV_PCM_TRIGGER_STOP:
	case SNDRV_PCM_TRIGGER_SUSPEND:
	case SNDRV_PCM_TRIGGER_PAUSE_PUSH:
		enable = false;
		break;

	default:
		return -EINVAL;
	}

	if (cl->host->variant->staged_enables)
		mca_fe_trigger_staged(cl, substream, enable);
	else if (enable)
		mca_modify(cl, serdes_unit + REG_SERDES_STATUS,
			   SERDES_STATUS_EN | SERDES_STATUS_RST,
			   SERDES_STATUS_EN);
	else
		mca_modify(cl, serdes_unit + REG_SERDES_STATUS,
			   SERDES_STATUS_EN, 0);

	return 0;
}

static int mca_fe_get_portmask(struct snd_pcm_substream *substream)
{
	struct snd_soc_pcm_runtime *fe = snd_soc_substream_to_rtd(substream);
	struct snd_soc_dpcm *dpcm;
	int mask = 0;

	for_each_dpcm_be(fe, substream->stream, dpcm) {
		int no = mca_dai_to_cluster(snd_soc_rtd_to_cpu(dpcm->be, 0))->no;

		mask |= 1 << no;
	}

	return mask;
}

static int mca_fe_enable_clocks(struct mca_cluster *cl)
{
	struct mca_data *mca = cl->host;
	int ret;

	if (!cl->clk_provider)
		return -EINVAL;

	ret = clk_prepare_enable(cl->clk_parent);
	if (ret) {
		dev_err(mca->dev,
			"cluster %d: unable to enable clock parent: %d\n",
			cl->no, ret);
		return ret;
	}

	/*
	 * We can't power up the device earlier than this because
	 * the power state driver would error out on seeing the device
	 * as clock-gated.
	 */
	WARN_ON(cl->pd_link);
	cl->pd_link = device_link_add(mca->dev, cl->pd_dev,
				      DL_FLAG_STATELESS | DL_FLAG_PM_RUNTIME |
					      DL_FLAG_RPM_ACTIVE);
	if (!cl->pd_link) {
		dev_err(mca->dev,
			"cluster %d: unable to prop-up power domain\n", cl->no);
		clk_disable_unprepare(cl->clk_parent);
		return -EINVAL;
	}

	writel_relaxed((cl->no + 1) | cl->mclk_sel_flags,
		       mca_reg(cl, REG_SYNCGEN_MCLK_SEL));
	mca_modify(cl, REG_SYNCGEN_STATUS, SYNCGEN_STATUS_EN,
		   SYNCGEN_STATUS_EN);
	mca_modify(cl, REG_STATUS, STATUS_MCLK_EN, STATUS_MCLK_EN);

	return 0;
}

static void mca_fe_disable_clocks(struct mca_cluster *cl)
{
	mca_modify(cl, REG_SYNCGEN_STATUS, SYNCGEN_STATUS_EN, 0);
	mca_modify(cl, REG_STATUS, STATUS_MCLK_EN, 0);

	if (cl->pd_link) {
		device_link_del(cl->pd_link);
		cl->pd_link = NULL;
	}

	clk_disable_unprepare(cl->clk_parent);
}

static bool mca_fe_clocks_in_use(struct mca_cluster *cl)
{
	struct mca_data *mca = cl->host;
	struct mca_cluster *be_cl;
	int stream, i;

	guard(mutex)(&mca->port_mutex);
	for (i = 0; i < mca->nclusters; i++) {
		be_cl = &mca->clusters[i];

		if (be_cl->port_clk_driver != cl->no)
			continue;

		for_each_pcm_streams(stream) {
			if (be_cl->clocks_in_use[stream]) {
				return true;
			}
		}
	}
	return false;
}

static int mca_fe_prepare(struct snd_pcm_substream *substream,
			  struct snd_soc_dai *dai)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	struct mca_data *mca = cl->host;

	if (cl->clk_provider)
		return 0;

	/* Turn on the cluster power domain if not already in use */
	if (!cl->syncgen_in_use) {
		int port = ffs(mca_fe_get_portmask(substream));

		WARN_ON(cl->pd_link);
		cl->pd_link = device_link_add(mca->dev, cl->pd_dev,
					      DL_FLAG_STATELESS | DL_FLAG_PM_RUNTIME |
						DL_FLAG_RPM_ACTIVE);
		if (!cl->pd_link) {
			dev_err(mca->dev,
				"cluster %d: unable to prop-up power domain\n", cl->no);
			return -EINVAL;
		}

		mca_modify(cl, REG_SYNCGEN_MCLK_SEL, SYNCGEN_MCLK_SEL, BIT(port));
		mca_modify(cl, REG_SYNCGEN_STATUS, SYNCGEN_STATUS_EN,
			   SYNCGEN_STATUS_EN);
	}
	cl->syncgen_in_use |= 1 << substream->stream;

	return 0;
}

static int mca_fe_hw_free(struct snd_pcm_substream *substream,
			  struct snd_soc_dai *dai)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	struct mca_data *mca = cl->host;

	if (mca->variant->staged_enables &&
	    substream->stream == SNDRV_PCM_STREAM_CAPTURE) {
		void __iomem *reg = mca->switch_base + mca->variant->adapter_stride * cl->no +
				    REG_T8132_SWITCH_UNK_04;

		cl->rx_req = false;
		writel_relaxed(readl_relaxed(reg) & ~T8132_SWITCH_RX_EN, reg);
	}

	if (cl->clk_provider)
		return 0;

	cl->syncgen_in_use &= ~(1 << substream->stream);
	if (cl->syncgen_in_use)
		return 0;

	mca_modify(cl, REG_SYNCGEN_STATUS, SYNCGEN_STATUS_EN, 0);
	if (cl->pd_link) {
		device_link_del(cl->pd_link);
		cl->pd_link = NULL;
	}

	return 0;
}

static unsigned int mca_crop_mask(unsigned int mask, int nchans)
{
	while (hweight32(mask) > nchans)
		mask &= ~(1 << __fls(mask));

	return mask;
}

static int mca_configure_serdes(struct mca_cluster *cl, int serdes_unit,
				unsigned int mask, int slots, int nchans,
				int slot_width, bool is_tx, int portmask)
{
	__iomem void *serdes_base = mca_reg(cl, serdes_unit);
	u32 serdes_conf, serdes_conf_mask;

	serdes_conf_mask = SERDES_CONF_WIDTH_MASK | SERDES_CONF_NCHANS;
	serdes_conf = FIELD_PREP(SERDES_CONF_NCHANS, max(slots, 1) - 1);
	switch (slot_width) {
	case 16:
		serdes_conf |= SERDES_CONF_WIDTH_16BIT;
		break;
	case 20:
		serdes_conf |= SERDES_CONF_WIDTH_20BIT;
		break;
	case 24:
		serdes_conf |= SERDES_CONF_WIDTH_24BIT;
		break;
	case 32:
		serdes_conf |= SERDES_CONF_WIDTH_32BIT;
		break;
	default:
		goto err;
	}

	serdes_conf_mask |= SERDES_CONF_SYNC_SEL;
	serdes_conf |= FIELD_PREP(SERDES_CONF_SYNC_SEL, cl->no + 1);

	if (is_tx) {
		serdes_conf_mask |= SERDES_CONF_UNK1 | SERDES_CONF_UNK2 |
				    SERDES_CONF_UNK3;
		serdes_conf |= SERDES_CONF_UNK1 | SERDES_CONF_UNK2 |
			       SERDES_CONF_UNK3;
	} else {
		serdes_conf_mask |= SERDES_CONF_UNK1 | SERDES_CONF_UNK2 |
				    SERDES_CONF_UNK3 |
				    SERDES_CONF_NO_DATA_FEEDBACK;
		serdes_conf |= SERDES_CONF_UNK1 | SERDES_CONF_UNK2 |
			       SERDES_CONF_NO_DATA_FEEDBACK;
	}

	mca_modify(cl,
		   serdes_unit +
			   (is_tx ? REG_TX_SERDES_CONF : cl->host->variant->rx_conf),
		   serdes_conf_mask, serdes_conf);

	if (is_tx) {
		writel_relaxed(0xffffffff,
			       serdes_base + REG_TX_SERDES_SLOTMASK);
		writel_relaxed(~((u32)mca_crop_mask(mask, nchans)),
			       serdes_base + REG_TX_SERDES_SLOTMASK + 0x4);
		writel_relaxed(0xffffffff,
			       serdes_base + REG_TX_SERDES_SLOTMASK + 0x8);
		writel_relaxed(~((u32)mask),
			       serdes_base + REG_TX_SERDES_SLOTMASK + 0xc);
	} else {
		const struct mca_variant *v = cl->host->variant;

		writel_relaxed(0xffffffff, serdes_base + v->rx_slotmask);
		writel_relaxed(~((u32)mca_crop_mask(mask, nchans)),
			       serdes_base + v->rx_slotmask + 0x4);
		writel_relaxed(portmask, serdes_base + v->rx_port);
	}

	return 0;

err:
	dev_err(cl->host->dev,
		"unsupported SERDES configuration requested (mask=0x%x slots=%d slot_width=%d)\n",
		mask, slots, slot_width);
	return -EINVAL;
}

static int mca_fe_startup(struct snd_pcm_substream *substream,
			  struct snd_soc_dai *dai)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	unsigned int nchannels;

	if (cl->tdm_slots[substream->stream])
		nchannels = hweight32(cl->tdm_mask[substream->stream]);
	else
		nchannels = 2;

	return snd_pcm_hw_constraint_minmax(substream->runtime,
					    SNDRV_PCM_HW_PARAM_CHANNELS,
					    1, nchannels);
}

/*
 * A direction whose mask is zero keeps its earlier configuration, so a
 * capture-only link can describe its own slots on a frontend that another
 * link uses for playback.
 */
static int mca_fe_set_tdm_slot(struct snd_soc_dai *dai, unsigned int tx_mask,
			       unsigned int rx_mask, int slots, int slot_width)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	unsigned int masks[] = {
		[SNDRV_PCM_STREAM_PLAYBACK] = tx_mask,
		[SNDRV_PCM_STREAM_CAPTURE] = rx_mask,
	};
	int stream;

	for_each_pcm_streams(stream) {
		if (!masks[stream])
			continue;
		cl->tdm_slots[stream] = slots;
		cl->tdm_slot_width[stream] = slot_width;
		cl->tdm_mask[stream] = masks[stream];
	}

	return 0;
}

static int mca_fe_set_fmt(struct snd_soc_dai *dai, unsigned int fmt)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	struct mca_data *mca = cl->host;
	bool fpol_inv = false;
	u32 serdes_conf = 0;
	u32 bitstart;

	switch (fmt & SND_SOC_DAIFMT_CLOCK_PROVIDER_MASK) {
	case SND_SOC_DAIFMT_BP_FP:
		cl->clk_provider = true;
		break;

	case SND_SOC_DAIFMT_BC_FC:
		if (mca->variant->clk_consumer)
			cl->clk_provider = false;
		else if (mca->variant->capture_follower)
			cl->capture_follows = true;
		else
			goto err;
		break;

	default:
		goto err;
	}

	switch (fmt & SND_SOC_DAIFMT_FORMAT_MASK) {
	case SND_SOC_DAIFMT_I2S:
		fpol_inv = 0;
		bitstart = 1;
		break;
	case SND_SOC_DAIFMT_LEFT_J:
		fpol_inv = 1;
		bitstart = 0;
		break;
	default:
		goto err;
	}

	switch (fmt & SND_SOC_DAIFMT_INV_MASK) {
	case SND_SOC_DAIFMT_NB_IF:
	case SND_SOC_DAIFMT_IB_IF:
		fpol_inv ^= 1;
		break;
	}

	switch (fmt & SND_SOC_DAIFMT_INV_MASK) {
	case SND_SOC_DAIFMT_NB_NF:
	case SND_SOC_DAIFMT_NB_IF:
		serdes_conf |= SERDES_CONF_BCLK_POL;
		break;
	}

	if (!fpol_inv)
		goto err;

	/* The banked sync generator must follow the serializer's clock edge. */
	cl->mclk_sel_flags = mca->variant->mclk_sel_flags;
	if (mca->variant->staged_enables && !(serdes_conf & SERDES_CONF_BCLK_POL))
		cl->mclk_sel_flags &= ~BIT(9);

	mca_modify(cl, CLUSTER_TX_OFF + REG_TX_SERDES_CONF,
		   SERDES_CONF_BCLK_POL, serdes_conf);
	/*
	 * Receive follows the format like transmit, as on T8103. macOS leaves
	 * BCLK_POL clear for the J713 sense receive (0x1b047); in Linux
	 * captures both edges sample port 0 cleanly, and the transmit edge
	 * leaves more margin for the later-arriving port-1 data.
	 */
	if (mca->variant->has_rx)
		mca_modify(cl, CLUSTER_RX_OFF + mca->variant->rx_conf,
			   SERDES_CONF_BCLK_POL, serdes_conf);
	writel_relaxed(bitstart,
		       mca_reg(cl, CLUSTER_TX_OFF + REG_TX_SERDES_BITSTART));
	if (mca->variant->has_rx)
		writel_relaxed(bitstart,
			       mca_reg(cl, CLUSTER_RX_OFF + mca->variant->rx_bitstart));

	return 0;

err:
	dev_err(mca->dev, "unsupported DAI format (0x%x) requested\n", fmt);
	return -EINVAL;
}

static int mca_set_bclk_ratio(struct snd_soc_dai *dai, unsigned int ratio)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);

	cl->bclk_ratio = ratio;

	return 0;
}

/*
 * T8132 divides a fixed parent clock in the cluster instead of programming
 * the parent's rate, and the divider can only change while the clock is idle.
 */
static int mca_fe_set_clocks_divider(struct mca_cluster *cl, unsigned long bclk_ratio,
				     unsigned int samp_rate)
{
	struct mca_data *mca = cl->host;
	unsigned long parent_rate = clk_get_rate(cl->clk_parent);
	unsigned long bit_rate = bclk_ratio * samp_rate;
	u32 divisor;

	if (!bit_rate || parent_rate % bit_rate)
		return -EINVAL;
	if (mca_fe_clocks_in_use(cl))
		return cl->configured_bclk == bit_rate ? 0 : -EBUSY;
	divisor = parent_rate / bit_rate;
	if (!divisor || divisor > FIELD_MAX(MCLK_CONF_DIV))
		return -EINVAL;
	writel_relaxed(FIELD_PREP(MCLK_CONF_DIV, divisor),
		       mca_reg(cl, REG_MCLK_CONF));
	writel_relaxed(0, mca_reg(cl, REG_SYNCGEN_HI_PERIOD));
	writel_relaxed(bclk_ratio - 2, mca_reg(cl, REG_SYNCGEN_LO_PERIOD));
	/* Required for output on this generation; their meaning is not known. */
	writel_relaxed(0x10, mca->switch_base + cl->no * mca->variant->adapter_stride +
		       REG_T8132_SWITCH_UNK_08);
	writel_relaxed(1 | (cl->rx_req ? T8132_SWITCH_RX_EN : 0),
		       mca->switch_base + cl->no * mca->variant->adapter_stride +
		       REG_T8132_SWITCH_UNK_04);
	writel_relaxed(cl->no + 1, mca->base + REG_T8132_OUTPUT_CLOCK_SEL(cl->no));
	cl->configured_bclk = bit_rate;
	return 0;
}

static int mca_fe_hw_params(struct snd_pcm_substream *substream,
			    struct snd_pcm_hw_params *params,
			    struct snd_soc_dai *dai)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	struct mca_data *mca = cl->host;
	struct device *dev = mca->dev;
	unsigned int samp_rate = params_rate(params);
	bool is_tx = substream->stream == SNDRV_PCM_STREAM_PLAYBACK;
	bool refine_tdm = false;
	unsigned long bclk_ratio;
	unsigned int tdm_slots, tdm_slot_width, tdm_mask;
	u32 regval, pad;
	int ret, portmask, nchans_ceiled;

	if (!cl->tdm_slot_width[substream->stream]) {
		/*
		 * We were not given TDM settings from above, set initial
		 * guesses which will later be refined.
		 */
		tdm_slot_width = params_width(params);
		tdm_slots = params_channels(params);
		refine_tdm = true;
	} else {
		tdm_slot_width = cl->tdm_slot_width[substream->stream];
		tdm_slots = cl->tdm_slots[substream->stream];
		tdm_mask = cl->tdm_mask[substream->stream];
	}

	if (cl->bclk_ratio)
		bclk_ratio = cl->bclk_ratio;
	else
		bclk_ratio = tdm_slot_width * tdm_slots;

	if (refine_tdm) {
		int nchannels = params_channels(params);

		if (nchannels > 2) {
			dev_err(dev, "missing TDM for stream with two or more channels\n");
			return -EINVAL;
		}

		if ((bclk_ratio % nchannels) != 0) {
			dev_err(dev, "BCLK ratio (%ld) not divisible by no. of channels (%d)\n",
				bclk_ratio, nchannels);
			return -EINVAL;
		}

		tdm_slot_width = bclk_ratio / nchannels;

		if (tdm_slot_width > 32 && nchannels == 1)
			tdm_slot_width = 32;

		if (tdm_slot_width < params_width(params)) {
			dev_err(dev, "TDM slots too narrow (tdm=%u params=%d)\n",
				tdm_slot_width, params_width(params));
			return -EINVAL;
		}

		tdm_mask = (1 << tdm_slots) - 1;
	}

	portmask = mca_fe_get_portmask(substream);
	if (!portmask)
		return -EINVAL;

	ret = mca_configure_serdes(cl, is_tx ? CLUSTER_TX_OFF : CLUSTER_RX_OFF,
				   tdm_mask, tdm_slots, params_channels(params),
				   tdm_slot_width, is_tx, portmask);
	if (ret)
		return ret;

	pad = 32 - params_width(params);

	/*
	 * TODO: Here the register semantics aren't clear.
	 */
	nchans_ceiled = mca->variant->dma_adapter_nchans ?:
			min_t(int, params_channels(params), 4);
	regval = FIELD_PREP(DMA_ADAPTER_NCHANS, nchans_ceiled) |
		 FIELD_PREP(DMA_ADAPTER_TX_LSB_PAD, pad) |
		 mca->variant->dma_adapter_flags;
	if (mca->variant->has_rx)
		regval |= FIELD_PREP(DMA_ADAPTER_RX_MSB_PAD, pad);

	/*
	 * T8132 playback and capture of one cluster share the adapter word
	 * (macOS speakers: 24-bit out, 16-bit sense in, 0x20101008). Capture
	 * owns the receive fields and playback everything else, so neither
	 * direction clobbers the other's pad.
	 */
	if (mca->variant->staged_enables) {
		u32 rx_mask = DMA_ADAPTER_RX_MSB_PAD | DMA_ADAPTER_RX_NCHANS;
		u32 mask = is_tx ? ~rx_mask : rx_mask;
		void __iomem *adapter = mca->switch_base +
					mca->variant->adapter_stride * cl->no;

		if (is_tx)
			regval &= ~rx_mask;
		else
			regval = FIELD_PREP(DMA_ADAPTER_RX_MSB_PAD, pad);
		writel_relaxed((readl_relaxed(adapter) & ~mask) | (regval & mask),
			       adapter);
		/* without this the receive FIFO fills and the ADMAC never sees data */
		if (!is_tx) {
			cl->rx_req = true;
			writel_relaxed(readl_relaxed(adapter + REG_T8132_SWITCH_UNK_04) |
				       T8132_SWITCH_RX_EN, adapter + REG_T8132_SWITCH_UNK_04);
		}
		goto adapter_done;
	}

#ifndef USE_RXB_FOR_CAPTURE
	writel_relaxed(regval, mca->switch_base + mca->variant->adapter_stride * cl->no);
#else
	if (is_tx)
		writel_relaxed(regval,
			       mca->switch_base + mca->variant->adapter_stride * cl->no);
	else
		writel_relaxed(regval,
			       mca->switch_base + REG_DMA_ADAPTER_B(cl->no));
#endif
adapter_done:

	if (mca->variant->cluster_divider)
		return mca_fe_set_clocks_divider(cl, bclk_ratio, samp_rate);

	if (!mca_fe_clocks_in_use(cl)) {
		/*
		 * Set up FSYNC duty cycle as even as possible.
		 */
		writel_relaxed((bclk_ratio / 2) - 1,
			       mca_reg(cl, REG_SYNCGEN_HI_PERIOD));
		writel_relaxed(((bclk_ratio + 1) / 2) - 1,
			       mca_reg(cl, REG_SYNCGEN_LO_PERIOD));
		writel_relaxed(FIELD_PREP(MCLK_CONF_DIV, 0x1),
			       mca_reg(cl, REG_MCLK_CONF));

		ret = clk_set_rate(cl->clk_parent, bclk_ratio * samp_rate);
		if (ret) {
			dev_err(mca->dev, "cluster %d: unable to set clock parent: %d\n",
				cl->no, ret);
			return ret;
		}
	}

	return 0;
}

static const u64 mca_fe_selectable_formats[] =
{
	/* pattern 1 */
	SND_SOC_POSSIBLE_DAIFMT_I2S	|
	SND_SOC_POSSIBLE_DAIFMT_NB_IF	|
	SND_SOC_POSSIBLE_DAIFMT_IB_IF,

	/* pattern 2 */
	SND_SOC_POSSIBLE_DAIFMT_LEFT_J	|
	SND_SOC_POSSIBLE_DAIFMT_NB_NF	|
	SND_SOC_POSSIBLE_DAIFMT_IB_NF
};

static const struct snd_soc_dai_ops mca_fe_ops = {
	.startup = mca_fe_startup,
	.set_fmt = mca_fe_set_fmt,
	.set_bclk_ratio = mca_set_bclk_ratio,
	.set_tdm_slot = mca_fe_set_tdm_slot,
	.hw_params = mca_fe_hw_params,
	.trigger = mca_fe_trigger,
	.prepare = mca_fe_prepare,
	.hw_free = mca_fe_hw_free,
	.auto_selectable_formats = mca_fe_selectable_formats,
	.num_auto_selectable_formats = ARRAY_SIZE(mca_fe_selectable_formats),
};

/*
 * Is there a FE attached which will be feeding this port's clocks?
 */
static bool mca_be_clk_started(struct mca_cluster *cl)
{
	int stream;

	for_each_pcm_streams(stream)
		if (cl->port_clk_started[stream])
			return true;
	return false;
}

static struct snd_soc_pcm_runtime *mca_be_get_fe(struct snd_soc_pcm_runtime *be,
						 int stream)
{
	struct snd_soc_pcm_runtime *fe = NULL;
	struct snd_soc_dpcm *dpcm;

	for_each_dpcm_fe(be, stream, dpcm) {
		if (fe && dpcm->fe != fe) {
			dev_err(be->dev, "many FE per one BE unsupported\n");
			return NULL;
		}

		fe = dpcm->fe;
	}

	return fe;
}

/*
 * T8132 clusters cannot take their clocks from a port. A capture-only link
 * that asks for consumer clocking (the speaker V/I sense) instead follows the
 * clocks of the same cluster's playback: it neither starts nor holds the port
 * clocks, so it can stay open without keeping the bit clock running, and like
 * a consumer cluster on earlier SoCs it returns no data while playback is
 * stopped.
 */
static bool mca_capture_follows(struct mca_cluster *fe_cl, int stream)
{
	return stream == SNDRV_PCM_STREAM_CAPTURE && fe_cl->capture_follows;
}

static int mca_be_prepare(struct snd_pcm_substream *substream,
			  struct snd_soc_dai *dai)
{
	struct snd_soc_pcm_runtime *be = snd_soc_substream_to_rtd(substream);
	struct snd_soc_pcm_runtime *fe = mca_be_get_fe(be, substream->stream);
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	struct mca_data *mca = cl->host;
	struct mca_cluster *fe_cl, *fe_clk_cl;
	int ret;

	fe_cl = mca_dai_to_cluster(snd_soc_rtd_to_cpu(fe, 0));

	if (!fe_cl->clk_provider || mca_capture_follows(fe_cl, substream->stream))
		return 0;

	if (cl->port_clk_driver < 0)
		return 0;

	fe_clk_cl = &mca->clusters[cl->port_clk_driver];

	/*
	 * Typically the CODECs we are paired with will require clocks
	 * to be present at time of unmute with the 'mute_stream' op
	 * or at time of DAPM widget power-up. We need to enable clocks
	 * here at the latest (frontend prepare would be too late).
	 */
	if (!mca_fe_clocks_in_use(fe_clk_cl)) {
		ret = mca_fe_enable_clocks(fe_clk_cl);
		if (ret < 0)
			return ret;
	}

	cl->clocks_in_use[substream->stream] = true;

	return 0;
}

/*
 * Port data source: the FE cluster's TX serializer. T8132 encodes it as one bit
 * per cluster; earlier SoCs use a TXA/TXB bit pair per cluster.
 */
static u32 mca_port_data_sel(struct mca_data *mca, struct mca_cluster *fe_cl)
{
	return mca->variant->staged_enables ? BIT(fe_cl->no) :
	       PORT_DATA_SEL_TXA(fe_cl->no);
}

static int mca_be_startup(struct snd_pcm_substream *substream,
			  struct snd_soc_dai *dai)
{
	struct snd_soc_pcm_runtime *be = snd_soc_substream_to_rtd(substream);
	struct snd_soc_pcm_runtime *fe = mca_be_get_fe(be, substream->stream);
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	struct mca_cluster *fe_cl;
	struct mca_data *mca = cl->host;

	if (!fe)
		return -EINVAL;
	fe_cl = mca_dai_to_cluster(snd_soc_rtd_to_cpu(fe, 0));

	if (mca_capture_follows(fe_cl, substream->stream))
		return 0;

	if (mca->variant->port_pd && cl != fe_cl &&
	    !cl->port_pd_link[substream->stream]) {
		cl->port_pd_link[substream->stream] =
			device_link_add(mca->dev, cl->pd_dev,
					DL_FLAG_STATELESS | DL_FLAG_PM_RUNTIME |
					DL_FLAG_RPM_ACTIVE);
		if (!cl->port_pd_link[substream->stream]) {
			dev_err(mca->dev, "port %d: unable to prop-up power domain\n",
				cl->no);
			return -EINVAL;
		}
	}

	if (substream->stream == SNDRV_PCM_STREAM_PLAYBACK) {
		writel_relaxed(mca_port_data_sel(mca, fe_cl),
			       mca_reg(cl, REG_PORT_DATA_SEL));
		mca_modify(cl, REG_PORT_ENABLES, PORT_ENABLES_TX_DATA,
			   PORT_ENABLES_TX_DATA);
	}

	if (!fe_cl->clk_provider)
		return 0;

	if (mca_be_clk_started(cl)) {
		/*
		 * Port is already started in the other direction.
		 * Make sure there isn't a conflict with another cluster
		 * driving the port clocks.
		 */
		if (cl->port_clk_driver != fe_cl->no) {
			if (cl->port_pd_link[substream->stream]) {
				device_link_del(cl->port_pd_link[substream->stream]);
				cl->port_pd_link[substream->stream] = NULL;
			}
			return -EINVAL;
		}

		cl->port_clk_started[substream->stream] = true;
		return 0;
	}

	writel_relaxed(FIELD_PREP(PORT_CLOCK_SEL, fe_cl->no + 1),
		       mca_reg(cl, REG_PORT_CLOCK_SEL));

	writel_relaxed(mca_port_data_sel(mca, fe_cl),
		       mca_reg(cl, REG_PORT_DATA_SEL));

	mca_modify(cl, REG_PORT_ENABLES, PORT_ENABLES_CLOCKS,
		   PORT_ENABLES_CLOCKS);

	scoped_guard(mutex, &mca->port_mutex)
		cl->port_clk_driver = fe_cl->no;
	cl->port_clk_started[substream->stream] = true;

	return 0;
}

static void __mca_be_shutdown(struct snd_pcm_substream *substream,
			      struct snd_soc_dai *dai)
{
	struct snd_soc_pcm_runtime *be = snd_soc_substream_to_rtd(substream);
	struct snd_soc_pcm_runtime *fe = mca_be_get_fe(be, substream->stream);
	struct mca_cluster *cl = mca_dai_to_cluster(dai);
	struct mca_cluster *fe_cl;
	struct mca_data *mca = cl->host;

	if (cl->clocks_in_use[substream->stream] &&
	    !WARN_ON(cl->port_clk_driver < 0)) {
		struct mca_cluster *fe_clk_cl = &mca->clusters[cl->port_clk_driver];

		/*
		 * Typically the CODECs we are paired with will require clocks
		 * to be present at time of mute with the 'mute_stream' op.
		 * We need to disable the clocks here at the earliest (hw_free
		 * would be too early).
		 *
		 * We are operating on a foreign cluster here, but since we
		 * belong to the same PCM, accesses should have been
		 * synchronized at ASoC level.
		 */
		cl->clocks_in_use[substream->stream] = false;

		if (!mca_fe_clocks_in_use(fe_clk_cl))
			mca_fe_disable_clocks(fe_clk_cl);
	}

	if (!fe)
		return;
	fe_cl = mca_dai_to_cluster(snd_soc_rtd_to_cpu(fe, 0));

	if (mca_capture_follows(fe_cl, substream->stream))
		return;

	if (substream->stream == SNDRV_PCM_STREAM_PLAYBACK) {
		mca_modify(cl, REG_PORT_ENABLES, PORT_ENABLES_TX_DATA, 0);
		writel_relaxed(0, mca_reg(cl, REG_PORT_DATA_SEL));
	}

	if (!fe_cl->clk_provider)
		return;

	cl->port_clk_started[substream->stream] = false;
	if (!mca_be_clk_started(cl)) {
		/*
		 * Were we the last direction to shutdown?
		 * Turn off the lights (clocks).
		 */
		mca_modify(cl, REG_PORT_ENABLES, PORT_ENABLES_CLOCKS, 0);
		writel_relaxed(0, mca_reg(cl, REG_PORT_CLOCK_SEL));
		scoped_guard(mutex, &mca->port_mutex)
			cl->port_clk_driver = -1;
	}
}

static void mca_be_shutdown(struct snd_pcm_substream *substream,
			    struct snd_soc_dai *dai)
{
	struct mca_cluster *cl = mca_dai_to_cluster(dai);

	__mca_be_shutdown(substream, dai);

	/* after the last access to this port's registers */
	if (cl->port_pd_link[substream->stream]) {
		device_link_del(cl->port_pd_link[substream->stream]);
		cl->port_pd_link[substream->stream] = NULL;
	}
}

static const struct snd_soc_dai_ops mca_be_ops = {
	.prepare = mca_be_prepare,
	.startup = mca_be_startup,
	.shutdown = mca_be_shutdown,
};

static int mca_set_runtime_hwparams(struct snd_soc_component *component,
				    struct snd_pcm_substream *substream,
				    struct dma_chan *chan)
{
	struct device *dma_dev = chan->device->dev;
	struct snd_dmaengine_dai_dma_data dma_data = {};
	int ret;

	struct snd_pcm_hardware hw;

	memset(&hw, 0, sizeof(hw));

	hw.info = SNDRV_PCM_INFO_MMAP | SNDRV_PCM_INFO_MMAP_VALID |
		  SNDRV_PCM_INFO_INTERLEAVED;
	hw.periods_min = 2;
	hw.periods_max = UINT_MAX;
	hw.period_bytes_min = 256;
	hw.period_bytes_max = dma_get_max_seg_size(dma_dev);
	hw.buffer_bytes_max = SIZE_MAX;
	hw.fifo_size = 16;

	ret = snd_dmaengine_pcm_refine_runtime_hwparams(substream, &dma_data,
							&hw, chan);

	if (ret)
		return ret;

	return snd_soc_set_runtime_hwparams(substream, &hw);
}

void apple_mca_set_stream_constrained(struct snd_soc_dai *dai, int stream,
				      bool constrained)
{
	struct mca_cluster *cl;

	if (!dai || stream < 0 || stream > SNDRV_PCM_STREAM_LAST)
		return;
	cl = mca_dai_to_cluster(dai);
	if (!cl)
		return;
	WRITE_ONCE(cl->lease_constrained[stream], constrained);
}
EXPORT_SYMBOL_GPL(apple_mca_set_stream_constrained);

void apple_mca_mute_atomic(struct snd_soc_dai *dai, int stream)
{
	struct mca_cluster *cl;
	struct dma_chan *chan;

	if (!dai || stream != SNDRV_PCM_STREAM_PLAYBACK)
		return;

	cl = mca_dai_to_cluster(dai);
	if (!cl || !READ_ONCE(cl->lease_constrained[stream]))
		return;

	if (cl->host->variant->staged_enables) {
		void __iomem *base = cl->host->base;
		u32 bit = BIT(cl->no);

		writel_relaxed(bit, base + REG_T8132_TX_CLR);
		writel_relaxed(1, base + REG_T8132_LATCH);
		WRITE_ONCE(cl->tx_running, false);
	} else {
		mca_modify(cl, CLUSTER_TX_OFF + REG_SERDES_STATUS,
			   SERDES_STATUS_EN, 0);
	}

	chan = READ_ONCE(cl->dma_chans[stream]);
	if (chan)
		dmaengine_terminate_async(chan);
}
EXPORT_SYMBOL_GPL(apple_mca_mute_atomic);

static int mca_pcm_open(struct snd_soc_component *component,
			struct snd_pcm_substream *substream)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct mca_cluster *cl = mca_dai_to_cluster(snd_soc_rtd_to_cpu(rtd, 0));
	struct dma_chan *chan = cl->dma_chans[substream->stream];
	int ret;

	if (rtd->dai_link->no_pcm)
		return 0;

	WRITE_ONCE(cl->lease_constrained[substream->stream], false);

	ret = mca_set_runtime_hwparams(component, substream, chan);
	if (ret)
		return ret;

	return snd_dmaengine_pcm_open(substream, chan);
}

static int mca_hw_params(struct snd_soc_component *component,
			 struct snd_pcm_substream *substream,
			 struct snd_pcm_hw_params *params)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct dma_chan *chan = snd_dmaengine_pcm_get_chan(substream);
	struct dma_slave_config slave_config;
	int ret;

	if (rtd->dai_link->no_pcm)
		return 0;

	memset(&slave_config, 0, sizeof(slave_config));
	ret = snd_hwparams_to_dma_slave_config(substream, params,
					       &slave_config);
	if (ret < 0)
		return ret;

	if (substream->stream == SNDRV_PCM_STREAM_PLAYBACK)
		slave_config.dst_port_window_size =
			min_t(u32, params_channels(params), 4);
	else
		slave_config.src_port_window_size =
			min_t(u32, params_channels(params), 4);

	return dmaengine_slave_config(chan, &slave_config);
}

static int mca_close(struct snd_soc_component *component,
		     struct snd_pcm_substream *substream)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);

	if (rtd->dai_link->no_pcm)
		return 0;

	return snd_dmaengine_pcm_close(substream);
}

static int mca_trigger(struct snd_soc_component *component,
		       struct snd_pcm_substream *substream, int cmd)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);

	if (rtd->dai_link->no_pcm)
		return 0;

	/*
	 * Before we do the PCM trigger proper, insert an opportunity
	 * to reset the frontend's SERDES.
	 */
	mca_fe_early_trigger(substream, cmd, snd_soc_rtd_to_cpu(rtd, 0));

	return snd_dmaengine_pcm_trigger(substream, cmd);
}

static snd_pcm_uframes_t mca_pointer(struct snd_soc_component *component,
				     struct snd_pcm_substream *substream)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct mca_cluster *cl;

	if (rtd->dai_link->no_pcm)
		return -ENOTSUPP;

	cl = mca_dai_to_cluster(snd_soc_rtd_to_cpu(rtd, 0));
	if (cl && READ_ONCE(cl->lease_constrained[substream->stream]))
		apple_speaker_safety_enforce_sw_params(substream->runtime);

	return snd_dmaengine_pcm_pointer(substream);
}

static struct dma_chan *mca_request_dma_channel(struct mca_cluster *cl, unsigned int stream)
{
	bool is_tx = (stream == SNDRV_PCM_STREAM_PLAYBACK);
#ifndef USE_RXB_FOR_CAPTURE
	char *name = devm_kasprintf(cl->host->dev, GFP_KERNEL,
				    is_tx ? "tx%da" : "rx%da", cl->no);
#else
	char *name = devm_kasprintf(cl->host->dev, GFP_KERNEL,
				    is_tx ? "tx%da" : "rx%db", cl->no);
#endif
	return of_dma_request_slave_channel(cl->host->dev->of_node, name);

}

static void mca_pcm_free(struct snd_soc_component *component,
			 struct snd_pcm *pcm)
{
	struct snd_soc_pcm_runtime *rtd = snd_pcm_chip(pcm);
	struct mca_cluster *cl = mca_dai_to_cluster(snd_soc_rtd_to_cpu(rtd, 0));
	unsigned int i;

	if (rtd->dai_link->no_pcm)
		return;

	for_each_pcm_streams(i) {
		struct snd_pcm_substream *substream =
			rtd->pcm->streams[i].substream;

		if (!substream || !cl->dma_chans[i])
			continue;

		dma_release_channel(cl->dma_chans[i]);
		cl->dma_chans[i] = NULL;
	}
}


static int mca_pcm_new(struct snd_soc_component *component,
		       struct snd_soc_pcm_runtime *rtd)
{
	struct mca_cluster *cl = mca_dai_to_cluster(snd_soc_rtd_to_cpu(rtd, 0));
	unsigned int i;

	if (rtd->dai_link->no_pcm)
		return 0;

	for_each_pcm_streams(i) {
		struct snd_pcm_substream *substream =
			rtd->pcm->streams[i].substream;
		struct dma_chan *chan;

		if (!substream)
			continue;

		chan = mca_request_dma_channel(cl, i);

		if (IS_ERR_OR_NULL(chan)) {
			mca_pcm_free(component, rtd->pcm);

			if (chan && PTR_ERR(chan) == -EPROBE_DEFER)
				return PTR_ERR(chan);

			dev_err(component->dev, "unable to obtain DMA channel (stream %d cluster %d): %pe\n",
				i, cl->no, chan);

			if (!chan)
				return -EINVAL;
			return PTR_ERR(chan);
		}

		cl->dma_chans[i] = chan;
		snd_pcm_set_managed_buffer(substream, SNDRV_DMA_TYPE_DEV_IRAM,
					   chan->device->dev, 512 * 1024 * 6,
					   SIZE_MAX);
	}

	return 0;
}

static const struct snd_soc_component_driver mca_component = {
	.name = "apple-mca",
	.open = mca_pcm_open,
	.close = mca_close,
	.hw_params = mca_hw_params,
	.trigger = mca_trigger,
	.pointer = mca_pointer,
	.pcm_new = mca_pcm_new,
	.pcm_free = mca_pcm_free,
};

static void apple_mca_release(struct mca_data *mca)
{
	int i;

	for (i = 0; i < mca->nclusters; i++) {
		struct mca_cluster *cl = &mca->clusters[i];

		cancel_work_sync(&cl->follower_work);
		if (!IS_ERR_OR_NULL(cl->clk_parent))
			clk_put(cl->clk_parent);

		if (!IS_ERR_OR_NULL(cl->pd_dev))
			dev_pm_domain_detach(cl->pd_dev, true);
	}

	if (mca->pd_link) {
		device_link_del(mca->pd_link);
		mca->pd_link = NULL;
	}

	if (!IS_ERR_OR_NULL(mca->pd_dev))
		dev_pm_domain_detach(mca->pd_dev, true);

	reset_control_rearm(mca->rstc);
}

static int apple_mca_probe(struct platform_device *pdev)
{
	struct mca_data *mca;
	struct mca_cluster *clusters;
	struct snd_soc_dai_driver *dai_drivers;
	struct resource *res;
	void __iomem *base;
	int nclusters;
	const struct mca_variant *variant = device_get_match_data(&pdev->dev);
	int ret, i;

	if (!variant)
		return -ENODEV;

	base = devm_platform_get_and_ioremap_resource(pdev, 0, &res);
	if (IS_ERR(base))
		return PTR_ERR(base);

	if (resource_size(res) < (variant->aperture_size ?: variant->cluster_stride))
		return -EINVAL;
	nclusters = variant->aperture_size ? of_count_phandle_with_args(pdev->dev.of_node,
						"clocks", "#clock-cells") :
		resource_size(res) / variant->cluster_stride;
	if (nclusters < 1 || nclusters > MAX_NCLUSTERS)
		return -EINVAL;

	mca = devm_kzalloc(&pdev->dev, struct_size(mca, clusters, nclusters),
			   GFP_KERNEL);
	if (!mca)
		return -ENOMEM;
	mca->dev = &pdev->dev;
	mca->base = base;
	mca->variant = variant;
	mca->nclusters = nclusters;
	mutex_init(&mca->port_mutex);
	platform_set_drvdata(pdev, mca);
	clusters = mca->clusters;
	/* before any error path: apple_mca_release() cancels these */
	for (i = 0; i < nclusters; i++)
		INIT_WORK(&clusters[i].follower_work, mca_follower_work);

	mca->switch_base = variant->switch_in_cluster ? base + variant->switch_off :
		devm_platform_ioremap_resource(pdev, 1);
	if (IS_ERR(mca->switch_base))
		return PTR_ERR(mca->switch_base);

	mca->rstc = devm_reset_control_get_optional_shared(&pdev->dev, NULL);
	if (IS_ERR(mca->rstc))
		return PTR_ERR(mca->rstc);

	dai_drivers = devm_kzalloc(
		&pdev->dev, sizeof(*dai_drivers) * 2 * nclusters, GFP_KERNEL);
	if (!dai_drivers)
		return -ENOMEM;

	mca->pd_dev = dev_pm_domain_attach_by_id(&pdev->dev, 0);
	if (IS_ERR(mca->pd_dev))
		return -EINVAL;

	mca->pd_link = device_link_add(&pdev->dev, mca->pd_dev,
				       DL_FLAG_STATELESS | DL_FLAG_PM_RUNTIME |
					       DL_FLAG_RPM_ACTIVE);
	if (!mca->pd_link) {
		ret = -EINVAL;
		/* Prevent an unbalanced reset rearm */
		mca->rstc = NULL;
		goto err_release;
	}

	reset_control_reset(mca->rstc);

	for (i = 0; i < nclusters; i++) {
		struct mca_cluster *cl = &clusters[i];
		struct snd_soc_dai_driver *fe =
			&dai_drivers[mca->nclusters + i];
		struct snd_soc_dai_driver *be = &dai_drivers[i];

		cl->host = mca;
		cl->no = i;
		cl->base = base + variant->cluster_stride * i;
		cl->port_clk_driver = -1;
		cl->clk_parent = of_clk_get(pdev->dev.of_node, i);
		if (IS_ERR(cl->clk_parent)) {
			dev_err(&pdev->dev, "unable to obtain clock %d: %ld\n",
				i, PTR_ERR(cl->clk_parent));
			ret = PTR_ERR(cl->clk_parent);
			goto err_release;
		}
		cl->pd_dev = dev_pm_domain_attach_by_id(&pdev->dev, i + 1);
		if (IS_ERR(cl->pd_dev)) {
			dev_err(&pdev->dev,
				"unable to obtain cluster %d PD: %ld\n", i,
				PTR_ERR(cl->pd_dev));
			ret = PTR_ERR(cl->pd_dev);
			goto err_release;
		}

		fe->id = i;
		fe->name =
			devm_kasprintf(&pdev->dev, GFP_KERNEL, "mca-pcm-%d", i);
		if (!fe->name) {
			ret = -ENOMEM;
			goto err_release;
		}
		fe->ops = &mca_fe_ops;
		fe->playback.channels_min = 1;
		fe->playback.channels_max = 32;
		fe->playback.rates = SNDRV_PCM_RATE_8000_192000;
		fe->playback.formats = APPLE_MCA_FMTBITS;
		fe->capture.channels_min = 1;
		fe->capture.channels_max = 32;
		fe->capture.rates = SNDRV_PCM_RATE_8000_192000;
		fe->capture.formats = APPLE_MCA_FMTBITS;
		if (!variant->has_rx)
			memset(&fe->capture, 0, sizeof(fe->capture));
		fe->symmetric_rate = 1;

		fe->playback.stream_name =
			devm_kasprintf(&pdev->dev, GFP_KERNEL, "PCM%d TX", i);
		fe->capture.stream_name =
			devm_kasprintf(&pdev->dev, GFP_KERNEL, "PCM%d RX", i);

		if (!fe->playback.stream_name || !fe->capture.stream_name) {
			ret = -ENOMEM;
			goto err_release;
		}

		be->id = i + nclusters;
		be->name = devm_kasprintf(&pdev->dev, GFP_KERNEL, "mca-i2s-%d", i);
		if (!be->name) {
			ret = -ENOMEM;
			goto err_release;
		}
		be->ops = &mca_be_ops;
		be->playback.channels_min = 1;
		be->playback.channels_max = 32;
		be->playback.rates = SNDRV_PCM_RATE_8000_192000;
		be->playback.formats = APPLE_MCA_FMTBITS;
		be->capture.channels_min = 1;
		be->capture.channels_max = 32;
		be->capture.rates = SNDRV_PCM_RATE_8000_192000;
		be->capture.formats = APPLE_MCA_FMTBITS;
		if (!variant->has_rx)
			memset(&be->capture, 0, sizeof(be->capture));

		be->playback.stream_name =
			devm_kasprintf(&pdev->dev, GFP_KERNEL, "I2S%d TX", i);
		be->capture.stream_name =
			devm_kasprintf(&pdev->dev, GFP_KERNEL, "I2S%d RX", i);
		if (!be->playback.stream_name || !be->capture.stream_name) {
			ret = -ENOMEM;
			goto err_release;
		}
	}

	/*
	 * The PCMs only request their DMA channels when a sound card binds.
	 * ASoC turns -EPROBE_DEFER at that point into a parked card that is
	 * retried only when another ASoC component registers, and "dmas" is an
	 * optional fw_devlink supplier, so nothing orders this probe after the
	 * DMA controller. If the controller comes up a little later, the card
	 * never appears. Wait for it here instead, before the component exists.
	 */
	if (of_property_present(pdev->dev.of_node, "dmas")) {
		struct dma_chan *chan = dma_request_chan(&pdev->dev, "tx0a");

		if (IS_ERR(chan)) {
			ret = PTR_ERR(chan);
			if (ret == -EPROBE_DEFER)
				goto err_release;
		} else {
			dma_release_channel(chan);
		}
	}

	ret = snd_soc_register_component(&pdev->dev, &mca_component,
					 dai_drivers, nclusters * 2);
	if (ret) {
		dev_err(&pdev->dev, "unable to register ASoC component: %d\n",
			ret);
		goto err_release;
	}

	return 0;

err_release:
	apple_mca_release(mca);
	return ret;
}

static void apple_mca_remove(struct platform_device *pdev)
{
	struct mca_data *mca = platform_get_drvdata(pdev);

	snd_soc_unregister_component(&pdev->dev);
	apple_mca_release(mca);
}

static const struct of_device_id apple_mca_of_match[] = {
	{ .compatible = "apple,t8132-mca", .data = &mca_t8132_variant },
	{ .compatible = "apple,t8103-mca", .data = &mca_t8103_variant },
	{ .compatible = "apple,mca", .data = &mca_t8103_variant },
	{}
};
MODULE_DEVICE_TABLE(of, apple_mca_of_match);

static struct platform_driver apple_mca_driver = {
	.driver = {
		.name = "apple-mca",
		.of_match_table = apple_mca_of_match,
	},
	.probe = apple_mca_probe,
	.remove = apple_mca_remove,
};
module_platform_driver(apple_mca_driver);

MODULE_AUTHOR("Martin Povišer <povik+lin@cutebit.org>");
MODULE_DESCRIPTION("ASoC Apple MCA driver");
MODULE_LICENSE("GPL");
