// SPDX-License-Identifier: GPL-2.0-only OR MIT
/*
 * Unified Apple AOP audio CPU DAI & PCM platform driver.
 *
 * Unified AOP speaker CPU DAI and raw LEAP capture driver for T6041
 * (M4 Max), T8140 (MacBook Neo), and T8142 (M5) Apple Silicon Macs.
 *
 * Speaker hardware protection (hardware mute, SDZ GPIO cutoff, codec DVC
 * control, watchdog lease, and mixer locking) is owned centrally by the single
 * macaudio machine driver + the ALSA speaker safety watchdog. This driver provides:
 *   1. A standard ASoC CPU DAI ("aop-speaker-tx") + PCM transport supporting
 *      both apple-admac DMAengine (S24_LSB32, T6041/T8142) and raw LEAP TX0
 *      MMIO (IEEE-754 float32 via integer-only Q1.31 conversion, T8140 Neo).
 *   2. Atomic DMA/LEAP TX cutoff and lease-state TOCTOU re-verification.
 *   3. DMA stall / AOP crash detection wired to apple_speaker_safety_fault().
 *   4. Optional raw LEAP RX0 microphone capture PCM (T8140/T8142).
 *   5. Optional T8142 #power-domain-cells speaker-DMA genpd.
 */

#include <linux/bitfield.h>
#include <linux/delay.h>
#include <linux/dma-mapping.h>
#include <linux/dmaengine.h>
#include <linux/hrtimer.h>
#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/ktime.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/of.h>
#include <linux/of_address.h>
#include <linux/of_platform.h>
#include <linux/of_irq.h>
#include <linux/platform_device.h>
#include <linux/pm_domain.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/uio.h>
#include <linux/workqueue.h>
#include <sound/core.h>
#include <sound/dmaengine_pcm.h>
#include <sound/pcm.h>
#include <sound/pcm_params.h>
#include <sound/soc.h>

#include "aop_dai.h"
#include "speaker_safety.h"

#define AOP_SPKR_MAX_CHANNELS	6U
#define AOP_DMA_STALL_NS	50000000ULL /* 50 ms stall fault threshold */

/* LEAP ADMAC raw register offsets (T8140 TX0 and T8140/T8142 RX0) */
#define LEAP_TX_CH		0x8000
#define LEAP_RX_CH		0xc000
#define LEAP_RING_EMPTY		BIT(8)
#define LEAP_RING_FULL		BIT(9)
#define LEAP_RING_ERR		BIT(10)
#define LEAP_CH_BUS_WIDTH	0x40
#define LEAP_CH_SRAM_CARVEOUT	0x50
#define LEAP_SRAM_SIZE		GENMASK(31, 16)
#define LEAP_SRAM_BASE		GENMASK(15, 0)
#define LEAP_CH_FIFO_CONTROL	0x54
#define LEAP_FIFO_LIMIT		GENMASK(31, 16)
#define LEAP_FIFO_THRESHOLD	GENMASK(15, 0)
#define LEAP_TX_SRAM_BYTES	384U

/* Integer-only full-scale Q1.31 -> little-endian IEEE-754 float32 conversion. */
static inline u32 aop_q31_to_f32_bits(s32 sample)
{
	u32 sign = 0, mag, leading, exp;

	if (sample == 0)
		return 0;
	if (sample < 0) {
		sign = 0x80000000U;
		/* Clamp INT32_MIN (-2^31) to -1.0f cleanly. */
		if (sample == S32_MIN)
			return 0xbf800000U;
		mag = (u32)(-sample);
	} else {
		mag = (u32)sample;
	}
	leading = 31U - __builtin_clz(mag);
	exp = 127U + leading - 31U;
	mag = (leading > 23U) ? (mag >> (leading - 23U))
			      : (mag << (23U - leading));
	return sign | (exp << 23) | (mag & 0x7fffffU);
}

static inline u32 aop_s32_to_s24_lsb32(s32 sample)
{
	return ((u32)(sample >> 8)) & 0x00ffffffU;
}

struct aop_raw_mic {
	struct device *dev;
	const void *context;
	struct snd_card *card;
	void __iomem *regs;
	void __iomem *proxy;
	spinlock_t lock;
	struct snd_pcm_substream *stream;
	dma_addr_t addr;
	size_t size, period, submitted, completed;
	bool running, powered, irq_enabled;
	int irq;
	u32 descriptor_id;
	u32 channels;
};

struct aop_dai_priv {
	struct device *dev;
	const void *context;
	u32 flags;

	/* Unified speaker lease (bound by macaudio.c) */
	struct apple_speaker_safety *safety;
	bool safety_muted;
	bool mute_prop_unavailable;

	/* Optional T8142 speaker-DMA genpd */
	struct mutex pwr_lock;
	struct generic_pm_domain speaker_domain;
	struct generic_pm_domain *domains[1];
	struct genpd_onecell_data domain_data;
	bool speaker_warm_held;
	bool has_genpd;

	/* Speaker transport: either DMAengine (chan != NULL) or raw LEAP TX0 */
	struct mutex lock;
	spinlock_t dma_lock;
	bool use_dmaengine;
	struct dma_chan *dma;
	struct device *dma_dev;
	dma_cookie_t cookie;
	bool dma_queued;
	void __iomem *tx_regs;
	u32 tx_sram_base;
	u32 channels;
	u32 frame_bytes;

	/* Active speaker playback state */
	struct snd_pcm_substream *stream;
	struct hrtimer poll_timer;
	struct delayed_work notify_work;
	unsigned int pwr_users;
	u32 active_dmask;
	bool powered;
	bool spkr_pwrd;
	bool running;
	bool active;
	bool notify_pending;
	bool fault_pending;
	u32 descriptor;
	u32 rptr;
	u32 active_bytes;
	u32 period_bytes;
	u32 buf_bytes;
	u32 desc_bytes[4];
	u64 submitted;
	u64 completed;
	u64 hwbytes;
	u64 notified;
	u64 last_appl;
	u64 progress_ns;

	/* Optional V/I sense capture transport ("speaker-rx" -> aop-speaker-rx) */
	bool has_sense_rx;
	bool rx_armed;
	bool rx_xrun_pending;
	struct dma_chan *rx_dma;
	struct snd_pcm_substream *rx_stream;

	/* Optional raw LEAP RX0 mic capture (T8140/T8142) */
	struct aop_raw_mic *raw_mic;
};

static int aop_spkr_power_locked(struct aop_dai_priv *d, u32 state, u32 active)
{
	int ret;

	mutex_lock(&d->pwr_lock);
	if (state == APPLE_AOP_PWR_IDLE && d->speaker_warm_held) {
		state = APPLE_AOP_PWR_PW0;
		active = 0;
	}
	ret = apple_aop_audio_power(d->context, APPLE_AOP_DEV_SPKR, state, active);
	mutex_unlock(&d->pwr_lock);
	return ret;
}

static int aop_spkr_set_prop700(struct aop_dai_priv *d, bool muted)
{
	int ret;

	if (!(d->flags & APPLE_AOP_DAI_F_PROP700_MUTE) || d->mute_prop_unavailable)
		return 0;

	ret = apple_aop_audio_set_mute_prop700(d->context, muted);
	if (ret == -ENOENT || ret == -EOPNOTSUPP) {
		d->mute_prop_unavailable = true;
		return 0;
	}
	return ret;
}

/* d->lock held. */
static int aop_spkr_stop_pwrd_locked(struct aop_dai_priv *d)
{
	int ret, pwr_ret;

	if (!d->powered || !d->spkr_pwrd)
		return 0;
	ret = aop_spkr_set_prop700(d, true);
	pwr_ret = aop_spkr_power_locked(d, APPLE_AOP_PWR_PW0,
					d->active_dmask ?: 2U);
	d->spkr_pwrd = false;
	d->active_dmask = 0;
	return ret ?: pwr_ret;
}

/* d->lock held. */
static int aop_spkr_pwr_get_locked(struct aop_dai_priv *d)
{
	int ret;

	if (d->pwr_users > 0) {
		d->pwr_users++;
		return 0;
	}

	ret = aop_spkr_power_locked(d, APPLE_AOP_PWR_PW0, 0);
	if (ret)
		return ret;
	d->powered = true;

	if (d->flags & APPLE_AOP_DAI_F_PROP701) {
		ret = apple_aop_audio_configure_prop701(d->context, d->channels,
							d->has_sense_rx);
		if (ret) {
			aop_spkr_power_locked(d, APPLE_AOP_PWR_IDLE, 0);
			d->powered = false;
			return ret;
		}
	}

	d->pwr_users = 1;
	return 0;
}

/* d->lock held. */
static int aop_spkr_pwr_put_locked(struct aop_dai_priv *d)
{
	int ret = 0, off_ret;

	if (!d->pwr_users || --d->pwr_users > 0)
		return 0;

	if (d->powered) {
		ret = aop_spkr_stop_pwrd_locked(d);
		off_ret = aop_spkr_power_locked(d, APPLE_AOP_PWR_IDLE, 0);
		if (!ret)
			ret = off_ret;
		d->powered = false;
	}
	return ret;
}

/* dma_lock held (or atomic panic/hrtimer context). */
static void aop_spkr_dma_stop_atomic(struct aop_dai_priv *d)
{
	d->running = false;
	if (d->rx_armed) {
		d->rx_armed = false;
		if (d->rx_dma)
			dmaengine_terminate_async(d->rx_dma);
		if (d->rx_stream) {
			d->rx_xrun_pending = true;
			mod_delayed_work(system_highpri_wq, &d->notify_work, 0);
		}
	}
	if (!d->powered)
		return;
	if (d->dma) {
		if (d->dma_queued) {
			dmaengine_terminate_async(d->dma);
			d->dma_queued = false;
		}
		return;
	}
	if (d->tx_regs) {
		writel(0, d->tx_regs + LEAP_TX_CH + 0x20);
		writel(1, d->tx_regs + 4);
		writel(0, d->tx_regs + LEAP_TX_CH + 0xa0);
		readl(d->tx_regs + 0); /* flush posted stop */
	}
}

static void aop_leap_tx_setup(struct aop_dai_priv *d)
{
	int i;

	writel(0x18080001, d->tx_regs + 0x10);
	writel(0x30001, d->tx_regs + LEAP_TX_CH);
	writel(0x30000, d->tx_regs + LEAP_TX_CH);
	writel(0x500, d->tx_regs + LEAP_TX_CH + 0x70);
	writel(0x500, d->tx_regs + LEAP_TX_CH + 0x74);
	for (i = 0; i < 4; i++)
		writel(~0U, d->tx_regs + LEAP_TX_CH + 0x10 + 4 * i);
	writel(~0U, d->tx_regs + LEAP_TX_CH + 0x34);
	writel(0, d->tx_regs + LEAP_TX_CH + 0x88);
	writel(1, d->tx_regs + 4);
	writel(readl(d->tx_regs + LEAP_TX_CH) | BIT(0), d->tx_regs + LEAP_TX_CH);
	writel(readl(d->tx_regs + LEAP_TX_CH) & ~BIT(0), d->tx_regs + LEAP_TX_CH);
	writel(2, d->tx_regs + LEAP_TX_CH + LEAP_CH_BUS_WIDTH); /* 32-bit words */
	writel(FIELD_PREP(LEAP_SRAM_SIZE, LEAP_TX_SRAM_BYTES) |
	       FIELD_PREP(LEAP_SRAM_BASE, d->tx_sram_base),
	       d->tx_regs + LEAP_TX_CH + LEAP_CH_SRAM_CARVEOUT);
	writel(FIELD_PREP(LEAP_FIFO_LIMIT, LEAP_TX_SRAM_BYTES) |
	       FIELD_PREP(LEAP_FIFO_THRESHOLD, LEAP_TX_SRAM_BYTES / 2),
	       d->tx_regs + LEAP_TX_CH + LEAP_CH_FIFO_CONTROL);
	writel(1, d->tx_regs + 0x104);
	writel(~0U, d->tx_regs + 0x30);
	writel(0x29b0000, d->tx_regs + LEAP_TX_CH + 4);
	writel(3, d->tx_regs + LEAP_TX_CH + 0xa0);
	writel(0x302, d->tx_regs + LEAP_TX_CH + 0x30);
	writel(0, d->tx_regs + LEAP_TX_CH + 0xa4);
}

/* dma_lock held. */
static void aop_leap_tx_queue(struct aop_dai_priv *d)
{
	struct snd_pcm_runtime *rt = d->stream->runtime;
	u64 appl = READ_ONCE(rt->control->appl_ptr);
	u64 sent = (d->submitted / d->frame_bytes) % rt->boundary;
	u64 ready = (appl + rt->boundary - sent) % rt->boundary;
	unsigned int count = 0;

	ready = min_t(u64, ready, d->buf_bytes / d->frame_bytes);
	while (count++ < 4 && ready &&
	       (ready >= d->period_bytes / d->frame_bytes ||
		READ_ONCE(rt->state) == SNDRV_PCM_STATE_DRAINING) &&
	       !(readl(d->tx_regs + LEAP_TX_CH + 0x70) & LEAP_RING_FULL)) {
		u32 off = d->submitted % d->buf_bytes;
		u32 bytes = min_t(u64, ready * d->frame_bytes, d->period_bytes);
		bytes = min_t(u32, bytes, d->buf_bytes - off);
		u32 slot = readl(d->tx_regs + LEAP_TX_CH + 0x70) & 3;
		dma_addr_t addr = rt->dma_addr + (d->submitted % d->buf_bytes);

		dma_wmb();
		writel(lower_32_bits(addr), d->tx_regs + 0x10000);
		writel(upper_32_bits(addr), d->tx_regs + 0x10000);
		writel(bytes, d->tx_regs + 0x10000);
		d->desc_bytes[slot] = bytes;
		writel(0xc0000 | (++d->descriptor & 0xffff), d->tx_regs + 0x10000);
		d->submitted += bytes;
		ready -= bytes / d->frame_bytes;
	}
}

static void aop_dma_period_cb(void *cookie)
{
	struct aop_dai_priv *d = cookie;
	unsigned long flags;
	bool notify = false;

	spin_lock_irqsave(&d->dma_lock, flags);
	if (d->running && d->stream && !READ_ONCE(d->safety_muted)) {
		d->completed += d->period_bytes;
		d->hwbytes = max(d->hwbytes, d->completed);
		d->progress_ns = ktime_get_ns();
		d->notify_pending = true;
		notify = true;
	}
	spin_unlock_irqrestore(&d->dma_lock, flags);

	if (notify)
		mod_delayed_work(system_highpri_wq, &d->notify_work, 0);
}

static void aop_spkr_notify_work(struct work_struct *work)
{
	struct aop_dai_priv *d =
		container_of(to_delayed_work(work), struct aop_dai_priv, notify_work);
	struct snd_pcm_substream *stream = READ_ONCE(d->stream);
	struct snd_pcm_substream *rx = READ_ONCE(d->rx_stream);
	unsigned long flags;
	bool fault, notify, rx_xrun;

	if (stream) {
		if (!mutex_trylock(&stream->self_group.mutex)) {
			mod_delayed_work(system_highpri_wq, &d->notify_work, msecs_to_jiffies(1));
			return;
		}
		spin_lock_irqsave(&d->dma_lock, flags);
		fault = d->fault_pending;
		notify = d->notify_pending;
		d->fault_pending = false;
		d->notify_pending = false;
		spin_unlock_irqrestore(&d->dma_lock, flags);

		if (stream->runtime) {
			if (fault && snd_pcm_running(stream))
				snd_pcm_stop(stream, SNDRV_PCM_STATE_XRUN);
			else if (notify)
				snd_pcm_period_elapsed_under_stream_lock(stream);
		}
		mutex_unlock(&stream->self_group.mutex);
	}

	if (rx && READ_ONCE(d->rx_xrun_pending)) {
		if (!mutex_trylock(&rx->self_group.mutex)) {
			mod_delayed_work(system_highpri_wq, &d->notify_work, msecs_to_jiffies(1));
			return;
		}
		spin_lock_irqsave(&d->dma_lock, flags);
		rx_xrun = d->rx_xrun_pending && d->rx_stream == rx;
		d->rx_xrun_pending = false;
		spin_unlock_irqrestore(&d->dma_lock, flags);

		if (rx_xrun && rx->runtime && snd_pcm_running(rx))
			snd_pcm_stop(rx, SNDRV_PCM_STATE_XRUN);
		mutex_unlock(&rx->self_group.mutex);
	}
}

/* dma_lock held. Returns true on fatal/starved stop. */
static bool aop_dma_poll_locked(struct aop_dai_priv *d,
				struct snd_pcm_substream *stream,
				u64 now, bool *notify, bool *fatal_out)
{
	struct snd_pcm_runtime *rt = stream->runtime;
	struct dma_tx_state state = {};
	enum dma_status status;
	u64 appl = READ_ONCE(rt->control->appl_ptr);
	u64 advance = (appl + rt->boundary - d->last_appl) % rt->boundary;
	u64 old = d->hwbytes, pos;
	bool fatal, starved;

	status = dmaengine_tx_status(d->dma, d->cookie, &state);
	fatal = advance > d->buf_bytes / d->frame_bytes ||
		state.residue > d->buf_bytes ||
		status == DMA_ERROR ||
		!apple_aop_audio_is_healthy(d->context);

	if (!fatal) {
		d->submitted += advance * d->frame_bytes;
		d->last_appl = appl;
		pos = d->completed - (d->completed % d->buf_bytes) +
		      ((d->buf_bytes - state.residue) % d->buf_bytes);
		if (pos < d->completed)
			pos += d->buf_bytes;
		if (pos < old)
			fatal = true;
		else
			d->hwbytes = pos;
	}

	if (d->hwbytes != old)
		d->progress_ns = now;
	if (now - d->progress_ns > AOP_DMA_STALL_NS)
		fatal = true;

	starved = d->hwbytes >= d->submitted;
	if (fatal || starved) {
		aop_spkr_dma_stop_atomic(d);
		*fatal_out = fatal;
		if (!fatal && READ_ONCE(rt->state) == SNDRV_PCM_STATE_DRAINING) {
			d->hwbytes = d->submitted;
			*notify = true;
			return false;
		}
		return true;
	}
	return false;
}

/* dma_lock held. Returns true on fatal/starved stop. */
static bool aop_leap_poll_locked(struct aop_dai_priv *d,
				 struct snd_pcm_substream *stream,
				 u64 now, bool *notify, bool *fatal_out)
{
	struct snd_pcm_runtime *rt = stream->runtime;
	u32 ring, ring2, rptr, residue, delta, slot;
	u64 old = d->hwbytes, pos, queued;
	unsigned int tries = 0;
	bool advanced, fatal = false, starved = false;

	do {
		ring = readl(d->tx_regs + LEAP_TX_CH + 0x70);
		residue = readl(d->tx_regs + LEAP_TX_CH + 0x64);
		ring2 = readl(d->tx_regs + LEAP_TX_CH + 0x70);
	} while (ring != ring2 && ++tries < 4);
	if ((ring & LEAP_RING_EMPTY) && !residue) {
		udelay(2);
		ring = readl(d->tx_regs + LEAP_TX_CH + 0x70);
		residue = readl(d->tx_regs + LEAP_TX_CH + 0x64);
	}
	rptr = (ring >> 4) & 3;

	delta = (rptr - d->rptr) & 3;
	advanced = delta != 0;
	slot = d->rptr;
	d->rptr = rptr;
	while (delta--) {
		if (d->active)
			d->completed += d->active_bytes;
		d->active_bytes = d->desc_bytes[slot];
		d->desc_bytes[slot] = 0;
		slot = (slot + 1) & 3;
		d->active = true;
	}
	if ((ring & LEAP_RING_EMPTY) && !residue) {
		d->completed = d->submitted;
		d->active = false;
		d->active_bytes = 0;
	}
	pos = d->completed;
	if (d->active) {
		/*
		 * Guard against LEAP TX hardware skew between rptr (0x70) and
		 * byte residue (0x64) at descriptor boundaries:
		 * - If rptr advanced before 0x64 reloaded (residue still 0
		 *   while ring is non-empty), treat the new descriptor as just
		 *   starting rather than jumping a full period ahead.
		 * - If 0x64 reloaded for the next descriptor before rptr
		 *   advanced, clamp pos to old below so d->hwbytes never steps
		 *   backwards and trips a false ALSA buffer-wrap XRUN.
		 */
		if (advanced && !residue && !(ring & LEAP_RING_EMPTY))
			residue = d->active_bytes;
		pos += d->active_bytes - min(residue, d->active_bytes);
	}
	if (pos < old)
		pos = old;
	d->hwbytes = pos;
	if (d->hwbytes != old)
		d->progress_ns = now;
	starved = (ring & LEAP_RING_EMPTY) && !residue;
	queued = d->submitted;
	if (!(ring & LEAP_RING_ERR) && apple_aop_audio_is_healthy(d->context))
		aop_leap_tx_queue(d);
	if (starved && d->submitted != queued) {
		starved = false;
		d->progress_ns = now;
	}
	fatal = !apple_aop_audio_is_healthy(d->context) ||
		(ring & LEAP_RING_ERR) ||
		d->hwbytes > d->submitted ||
		(!starved && now - d->progress_ns > AOP_DMA_STALL_NS);

	if (fatal || starved) {
		aop_spkr_dma_stop_atomic(d);
		*fatal_out = fatal;
		if (!fatal && READ_ONCE(rt->state) == SNDRV_PCM_STATE_DRAINING) {
			d->hwbytes = d->submitted;
			*notify = true;
			return false;
		}
		return true;
	}

	if (d->hwbytes - d->notified >= d->period_bytes) {
		d->notified = d->hwbytes - (d->hwbytes % d->period_bytes);
		*notify = true;
	}
	return false;
}

static enum hrtimer_restart aop_spkr_poll_timer(struct hrtimer *timer)
{
	struct aop_dai_priv *d = container_of(timer, struct aop_dai_priv, poll_timer);
	struct snd_pcm_substream *stream;
	unsigned long flags;
	u64 now;
	bool stop = false, notify = false, fatal = false, keep_running = false;
	struct apple_speaker_safety *safety = NULL;

	spin_lock_irqsave(&d->dma_lock, flags);
	stream = d->stream;
	if (!d->running || !d->powered || !stream) {
		spin_unlock_irqrestore(&d->dma_lock, flags);
		return HRTIMER_NORESTART;
	}

	/* If lease muted us concurrently, halt immediately and notify XRUN. */
	if (READ_ONCE(d->safety_muted) ||
	    (d->safety && !apple_speaker_safety_is_active(d->safety))) {
		aop_spkr_dma_stop_atomic(d);
		d->fault_pending = true;
		spin_unlock_irqrestore(&d->dma_lock, flags);
		mod_delayed_work(system_highpri_wq, &d->notify_work, 0);
		return HRTIMER_NORESTART;
	}

	now = ktime_get_ns();
	if (d->dma)
		stop = aop_dma_poll_locked(d, stream, now, &notify, &fatal);
	else
		stop = aop_leap_poll_locked(d, stream, now, &notify, &fatal);

	if (stop) {
		d->fault_pending = true;
		if (fatal)
			safety = d->safety;
	} else {
		if (notify)
			d->notify_pending = true;
		keep_running = d->running;
	}
	spin_unlock_irqrestore(&d->dma_lock, flags);

	if (fatal && safety) {
		dev_err_ratelimited(d->dev, "AOP speaker DMA stall/error; latching lease fault\n");
		apple_speaker_safety_fault(safety, APPLE_SPKR_FAULT_DMA_STALL);
	}
	if (stop || notify)
		mod_delayed_work(system_highpri_wq, &d->notify_work, 0);

	if (keep_running) {
		hrtimer_forward_now(timer, ms_to_ktime(2));
		return HRTIMER_RESTART;
	}
	return HRTIMER_NORESTART;
}

static struct aop_dai_priv *aop_dai_from_comp(struct snd_soc_component *comp)
{
	return snd_soc_component_get_drvdata(comp);
}

static int aop_spkr_rx_open(struct aop_dai_priv *d,
			    struct snd_pcm_substream *substream)
{
	struct snd_pcm_hardware hw = {
		.info = SNDRV_PCM_INFO_INTERLEAVED | SNDRV_PCM_INFO_BLOCK_TRANSFER,
		.formats = SNDRV_PCM_FMTBIT_S16_LE,
		.rates = SNDRV_PCM_RATE_48000,
		.rate_min = 48000,
		.rate_max = 48000,
		.channels_min = d->channels * 2,
		.channels_max = d->channels * 2,
		.buffer_bytes_max = 131040,
		.period_bytes_min = 384,
		.period_bytes_max = 16384,
		.periods_min = 2,
		.periods_max = 32,
	};
	struct dma_chan *chan;
	unsigned long flags;
	int ret;

	mutex_lock(&d->lock);
	if (!d->has_sense_rx || d->rx_stream ||
	    !d->safety || !apple_speaker_safety_check_owner(d->safety)) {
		ret = !d->has_sense_rx ? -ENODEV : d->rx_stream ? -EBUSY : -EPERM;
		mutex_unlock(&d->lock);
		return ret;
	}
	if (!apple_aop_audio_is_healthy(d->context)) {
		mutex_unlock(&d->lock);
		return -EIO;
	}

	ret = aop_spkr_pwr_get_locked(d);
	if (ret) {
		mutex_unlock(&d->lock);
		return ret;
	}

	chan = dma_request_chan(d->dev, "speaker-rx");
	if (IS_ERR(chan)) {
		ret = PTR_ERR(chan);
		goto err_pwr_put;
	}
	if (substream->dma_buffer.dev.type == SNDRV_DMA_TYPE_UNKNOWN) {
		ret = snd_pcm_set_managed_buffer(substream, SNDRV_DMA_TYPE_DEV,
						 dmaengine_get_dma_device(chan),
						 64 * 1024, 131040);
		if (ret < 0)
			goto err_release_dma;
	}
	substream->runtime->hw = hw;
	/* Sense capture waits until playback starts; never time out while idle. */
	substream->wait_time = MAX_SCHEDULE_TIMEOUT;
	ret = snd_dmaengine_pcm_open(substream, chan);
	if (ret)
		goto err_release_dma;

	spin_lock_irqsave(&d->dma_lock, flags);
	d->rx_dma = chan;
	d->rx_xrun_pending = false;
	d->rx_stream = substream;
	spin_unlock_irqrestore(&d->dma_lock, flags);
	mutex_unlock(&d->lock);
	return 0;

err_release_dma:
	dma_release_channel(chan);
err_pwr_put:
	aop_spkr_pwr_put_locked(d);
	mutex_unlock(&d->lock);
	return ret;
}

static int aop_spkr_rx_trigger(struct aop_dai_priv *d,
			       struct snd_pcm_substream *substream, int cmd)
{
	unsigned long flags;
	int ret;

	switch (cmd) {
	case SNDRV_PCM_TRIGGER_START:
		mutex_lock(&d->lock);
		ret = snd_dmaengine_pcm_trigger(substream, cmd);
		if (!ret) {
			spin_lock_irqsave(&d->dma_lock, flags);
			d->rx_armed = true;
			spin_unlock_irqrestore(&d->dma_lock, flags);
			if (d->running && d->spkr_pwrd && d->active_dmask == 2U) {
				ret = aop_spkr_power_locked(d, APPLE_AOP_PWR_PWRD, 1);
				if (!ret)
					d->active_dmask = 3U;
			}
		}
		mutex_unlock(&d->lock);
		return ret;
	case SNDRV_PCM_TRIGGER_STOP:
	case SNDRV_PCM_TRIGGER_SUSPEND:
		spin_lock_irqsave(&d->dma_lock, flags);
		d->rx_armed = false;
		spin_unlock_irqrestore(&d->dma_lock, flags);
		return snd_dmaengine_pcm_trigger(substream, cmd);
	default:
		return -EINVAL;
	}
}

static int aop_spkr_pcm_open(struct snd_soc_component *comp,
			     struct snd_pcm_substream *substream)
{
	struct aop_dai_priv *d = aop_dai_from_comp(comp);
	struct snd_pcm_hardware hw = {
		.info = SNDRV_PCM_INFO_INTERLEAVED | SNDRV_PCM_INFO_BLOCK_TRANSFER,
		.formats = SNDRV_PCM_FMTBIT_S32_LE,
		.rates = SNDRV_PCM_RATE_48000,
		.rate_min = 48000,
		.rate_max = 48000,
		.channels_min = d->channels,
		.channels_max = d->channels,
		.buffer_bytes_max = 131040,
		.period_bytes_min = 384,
		.period_bytes_max = 16384,
		.periods_min = 2,
		.periods_max = 32,
	};
	int ret;

	if (substream->stream == SNDRV_PCM_STREAM_CAPTURE)
		return aop_spkr_rx_open(d, substream);

	mutex_lock(&d->lock);
	if (!apple_aop_audio_is_healthy(d->context)) {
		mutex_unlock(&d->lock);
		return -EIO;
	}
	if (d->stream) {
		mutex_unlock(&d->lock);
		return -EBUSY;
	}
	if (!d->safety || !apple_speaker_safety_check_owner(d->safety)) {
		mutex_unlock(&d->lock);
		return -EPERM;
	}

	substream->runtime->hw = hw;
	ret = snd_pcm_hw_constraint_integer(substream->runtime,
					    SNDRV_PCM_HW_PARAM_PERIODS);
	if (ret < 0) {
		mutex_unlock(&d->lock);
		return ret;
	}
	if (d->safety) {
		ret = apple_speaker_safety_constrain_pcm(d->safety, substream->runtime);
		if (ret < 0) {
			mutex_unlock(&d->lock);
			return ret;
		}
	}

	ret = aop_spkr_pwr_get_locked(d);
	if (ret) {
		mutex_unlock(&d->lock);
		return ret;
	}

	if (d->use_dmaengine) {
		struct dma_chan *chan = dma_request_chan(d->dev, "speaker-tx");

		if (IS_ERR(chan)) {
			ret = PTR_ERR(chan);
			goto err_power_off;
		}
		d->dma = chan;
		d->dma_dev = dmaengine_get_dma_device(chan);
		if (substream->dma_buffer.dev.type == SNDRV_DMA_TYPE_UNKNOWN) {
			ret = snd_pcm_set_managed_buffer(substream, SNDRV_DMA_TYPE_DEV,
							 d->dma_dev, 64 * 1024, 131040);
			if (ret < 0)
				goto err_release_dma;
		}
	}

	WRITE_ONCE(d->stream, substream);
	mutex_unlock(&d->lock);
	return 0;

err_release_dma:
	dma_release_channel(d->dma);
	d->dma = NULL;
err_power_off:
	aop_spkr_pwr_put_locked(d);
	mutex_unlock(&d->lock);
	return ret;
}

static int aop_spkr_pcm_hw_params(struct snd_soc_component *comp,
				  struct snd_pcm_substream *substream,
				  struct snd_pcm_hw_params *params)
{
	struct aop_dai_priv *d = aop_dai_from_comp(comp);
	unsigned int bytes = params_buffer_bytes(params);
	unsigned int period = params_period_bytes(params);

	if (!bytes || !period || (bytes % period))
		return -EINVAL;
	if (!d->safety || !apple_speaker_safety_check_owner(d->safety))
		return -EPERM;
	if (substream->stream == SNDRV_PCM_STREAM_CAPTURE) {
		struct dma_slave_config cfg = {};
		int ret = snd_hwparams_to_dma_slave_config(substream, params, &cfg);

		if (ret)
			return ret;
		cfg.src_port_window_size = 1;
		return dmaengine_slave_config(snd_dmaengine_pcm_get_chan(substream), &cfg);
	}
	return 0;
}

static int aop_spkr_pcm_prepare(struct snd_soc_component *comp,
				struct snd_pcm_substream *substream)
{
	struct aop_dai_priv *d = aop_dai_from_comp(comp);
	struct snd_pcm_runtime *rt = substream->runtime;
	unsigned long flags;
	int ret = 0;

	if (substream->stream == SNDRV_PCM_STREAM_CAPTURE) {
		dmaengine_terminate_sync(snd_dmaengine_pcm_get_chan(substream));
		spin_lock_irqsave(&d->dma_lock, flags);
		d->rx_armed = false;
		d->rx_xrun_pending = false;
		spin_unlock_irqrestore(&d->dma_lock, flags);
		if (rt->dma_area && rt->dma_bytes)
			memset(rt->dma_area, 0, rt->dma_bytes);
		return 0;
	}

	if (READ_ONCE(d->safety_muted) ||
	    (d->safety && !apple_speaker_safety_is_active(d->safety)))
		return -EPIPE;
	if (d->safety)
		apple_speaker_safety_enforce_sw_params(rt);

	/*
	 * Stop DMA and cancel poll_timer / notify_work BEFORE acquiring d->lock
	 * to avoid ABBA deadlock with notify_work -> self_group.mutex -> trigger -> d->lock.
	 */
	spin_lock_irqsave(&d->dma_lock, flags);
	aop_spkr_dma_stop_atomic(d);
	spin_unlock_irqrestore(&d->dma_lock, flags);
	hrtimer_cancel(&d->poll_timer);
	cancel_delayed_work_sync(&d->notify_work);

	mutex_lock(&d->lock);
	spin_lock_irqsave(&d->dma_lock, flags);
	aop_spkr_dma_stop_atomic(d);
	d->buf_bytes = snd_pcm_lib_buffer_bytes(substream);
	d->period_bytes = snd_pcm_lib_period_bytes(substream);
	d->submitted = 0;
	d->completed = 0;
	d->hwbytes = 0;
	d->notified = 0;
	d->rptr = 0;
	d->active = false;
	d->active_bytes = 0;
	d->descriptor = 0;
	d->last_appl = 0;
	memset(d->desc_bytes, 0, sizeof(d->desc_bytes));
	spin_unlock_irqrestore(&d->dma_lock, flags);

	if (d->dma) {
		struct dma_slave_config cfg = {
			.direction = DMA_MEM_TO_DEV,
			.dst_addr_width = DMA_SLAVE_BUSWIDTH_4_BYTES,
			.dst_port_window_size = 1,
		};
		struct dma_async_tx_descriptor *desc;

		ret = dmaengine_terminate_sync(d->dma);
		if (!ret)
			ret = dmaengine_slave_config(d->dma, &cfg);
		if (!ret) {
			desc = dmaengine_prep_dma_cyclic(d->dma, rt->dma_addr,
							 d->buf_bytes, d->period_bytes,
							 DMA_MEM_TO_DEV,
							 DMA_PREP_INTERRUPT | DMA_CTRL_ACK);
			if (!desc) {
				ret = -ENOMEM;
			} else {
				desc->callback = aop_dma_period_cb;
				desc->callback_param = d;
				d->cookie = dmaengine_submit(desc);
				ret = dma_submit_error(d->cookie);
				if (!ret)
					d->dma_queued = true;
			}
		}
	} else if (d->tx_regs) {
		aop_leap_tx_setup(d);
		writel(0, d->tx_regs + LEAP_TX_CH + 0x20);
		spin_lock_irqsave(&d->dma_lock, flags);
		d->rptr = (readl(d->tx_regs + LEAP_TX_CH + 0x70) >> 4) & 3;
		spin_unlock_irqrestore(&d->dma_lock, flags);
	} else {
		ret = -ENODEV;
	}

	if (!ret && rt->dma_area && rt->dma_bytes)
		memset(rt->dma_area, 0, rt->dma_bytes);

	mutex_unlock(&d->lock);
	return ret;
}

static int aop_spkr_pcm_trigger(struct snd_soc_component *comp,
				struct snd_pcm_substream *substream, int cmd)
{
	struct aop_dai_priv *d = aop_dai_from_comp(comp);
	unsigned long flags;
	int ret = 0;

	if (substream->stream == SNDRV_PCM_STREAM_CAPTURE)
		return aop_spkr_rx_trigger(d, substream, cmd);

	mutex_lock(&d->lock);
	switch (cmd) {
	case SNDRV_PCM_TRIGGER_START:
		if (READ_ONCE(d->safety_muted) ||
		    (d->safety && !apple_speaker_safety_is_active(d->safety))) {
			ret = -EPIPE;
			break;
		}
		if (!apple_aop_audio_is_healthy(d->context)) {
			ret = -EIO;
			break;
		}

		if (d->safety)
			apple_speaker_safety_enforce_sw_params(substream->runtime);

		if (d->dma) {
			u32 pwrd_arg;

			/*
			 * Arm ADMAC TX before AOP fires ALIGNED_ENABLE_TRIGGER
			 * (PWRD); RX DMA is already armed if rx_armed is set.
			 */
			spin_lock_irqsave(&d->dma_lock, flags);
			if (READ_ONCE(d->safety_muted) ||
			    (d->safety && !apple_speaker_safety_is_active(d->safety))) {
				spin_unlock_irqrestore(&d->dma_lock, flags);
				ret = -EPIPE;
				break;
			}
			pwrd_arg = d->rx_armed ? 3U : 2U;
			d->last_appl = READ_ONCE(substream->runtime->control->appl_ptr);
			d->submitted = d->last_appl * d->frame_bytes;
			d->progress_ns = ktime_get_ns();
			d->running = true;
			dma_async_issue_pending(d->dma);
			spin_unlock_irqrestore(&d->dma_lock, flags);

			ret = aop_spkr_power_locked(d, APPLE_AOP_PWR_PWRD, pwrd_arg);
			if (ret) {
				spin_lock_irqsave(&d->dma_lock, flags);
				aop_spkr_dma_stop_atomic(d);
				spin_unlock_irqrestore(&d->dma_lock, flags);
				break;
			}
			d->spkr_pwrd = true;
			d->active_dmask = pwrd_arg;
			ret = aop_spkr_set_prop700(d, false);
			if (ret) {
				spin_lock_irqsave(&d->dma_lock, flags);
				aop_spkr_dma_stop_atomic(d);
				spin_unlock_irqrestore(&d->dma_lock, flags);
				aop_spkr_stop_pwrd_locked(d);
				break;
			}

			/* Re-check safety_muted AFTER sleeping AOP RPCs (TOCTOU guard). */
			spin_lock_irqsave(&d->dma_lock, flags);
			if (READ_ONCE(d->safety_muted) ||
			    (d->safety && !apple_speaker_safety_is_active(d->safety))) {
				aop_spkr_dma_stop_atomic(d);
				spin_unlock_irqrestore(&d->dma_lock, flags);
				aop_spkr_stop_pwrd_locked(d);
				ret = -EPIPE;
				break;
			}
			spin_unlock_irqrestore(&d->dma_lock, flags);
		} else if (d->tx_regs) {
			/* Raw LEAP TX0 (T8140 Neo) */
			spin_lock_irqsave(&d->dma_lock, flags);
			aop_leap_tx_queue(d);
			if (!d->submitted)
				ret = -EPIPE;
			else if (d->flags & APPLE_AOP_DAI_F_START_BEFORE_PWRD)
				writel(1, d->tx_regs);
			spin_unlock_irqrestore(&d->dma_lock, flags);
			if (ret)
				break;

			ret = aop_spkr_power_locked(d, APPLE_AOP_PWR_PWRD, 2);
			if (ret) {
				spin_lock_irqsave(&d->dma_lock, flags);
				aop_spkr_dma_stop_atomic(d);
				spin_unlock_irqrestore(&d->dma_lock, flags);
				break;
			}
			d->spkr_pwrd = true;
			d->active_dmask = 2;
			ret = aop_spkr_set_prop700(d, false);
			if (ret) {
				spin_lock_irqsave(&d->dma_lock, flags);
				aop_spkr_dma_stop_atomic(d);
				spin_unlock_irqrestore(&d->dma_lock, flags);
				aop_spkr_stop_pwrd_locked(d);
				break;
			}

			spin_lock_irqsave(&d->dma_lock, flags);
			if (READ_ONCE(d->safety_muted) ||
			    (d->safety && !apple_speaker_safety_is_active(d->safety))) {
				aop_spkr_dma_stop_atomic(d);
				spin_unlock_irqrestore(&d->dma_lock, flags);
				aop_spkr_stop_pwrd_locked(d);
				ret = -EPIPE;
				break;
			}
			writel(0, d->tx_regs + LEAP_TX_CH + 0x20);
			d->progress_ns = ktime_get_ns();
			d->running = true;
			if (!(d->flags & APPLE_AOP_DAI_F_START_BEFORE_PWRD))
				writel(1, d->tx_regs);
			spin_unlock_irqrestore(&d->dma_lock, flags);
		} else {
			ret = -ENODEV;
			break;
		}

		hrtimer_start(&d->poll_timer, ms_to_ktime(2), HRTIMER_MODE_REL);
		break;

	case SNDRV_PCM_TRIGGER_STOP:
	case SNDRV_PCM_TRIGGER_SUSPEND:
		spin_lock_irqsave(&d->dma_lock, flags);
		aop_spkr_dma_stop_atomic(d);
		spin_unlock_irqrestore(&d->dma_lock, flags);
		hrtimer_try_to_cancel(&d->poll_timer);
		aop_spkr_stop_pwrd_locked(d);
		break;

	default:
		ret = -EINVAL;
		break;
	}
	mutex_unlock(&d->lock);
	return ret;
}

static int aop_spkr_pcm_sync_stop(struct snd_soc_component *comp,
				  struct snd_pcm_substream *substream)
{
	struct aop_dai_priv *d = aop_dai_from_comp(comp);

	if (substream->stream == SNDRV_PCM_STREAM_CAPTURE)
		return snd_dmaengine_pcm_sync_stop(substream);

	hrtimer_cancel(&d->poll_timer);
	cancel_delayed_work_sync(&d->notify_work);
	if (d->dma)
		dmaengine_synchronize(d->dma);
	return 0;
}

static int aop_spkr_pcm_close(struct snd_soc_component *comp,
			      struct snd_pcm_substream *substream)
{
	struct aop_dai_priv *d = aop_dai_from_comp(comp);
	unsigned long flags;
	int ret = 0, put_ret;

	if (substream->stream == SNDRV_PCM_STREAM_CAPTURE) {
		mutex_lock(&substream->self_group.mutex);
		spin_lock_irqsave(&d->dma_lock, flags);
		d->rx_armed = false;
		d->rx_xrun_pending = false;
		d->rx_dma = NULL;
		d->rx_stream = NULL;
		spin_unlock_irqrestore(&d->dma_lock, flags);
		mutex_unlock(&substream->self_group.mutex);

		snd_dmaengine_pcm_close_release_chan(substream);
		mutex_lock(&d->lock);
		ret = aop_spkr_pwr_put_locked(d);
		mutex_unlock(&d->lock);
		return ret;
	}

	mutex_lock(&d->lock);
	spin_lock_irqsave(&d->dma_lock, flags);
	aop_spkr_dma_stop_atomic(d);
	spin_unlock_irqrestore(&d->dma_lock, flags);
	mutex_unlock(&d->lock);

	hrtimer_cancel(&d->poll_timer);
	cancel_delayed_work_sync(&d->notify_work);
	if (d->dma)
		dmaengine_terminate_sync(d->dma);

	mutex_lock(&d->lock);
	if (d->use_dmaengine && d->dma) {
		struct dma_chan *chan;

		spin_lock_irqsave(&d->dma_lock, flags);
		chan = d->dma;
		d->dma = NULL;
		spin_unlock_irqrestore(&d->dma_lock, flags);
		dma_release_channel(chan);
	}
	ret = aop_spkr_stop_pwrd_locked(d);
	put_ret = aop_spkr_pwr_put_locked(d);
	if (!ret)
		ret = put_ret;
	WRITE_ONCE(d->stream, NULL);
	mutex_unlock(&d->lock);
	return ret;
}

static snd_pcm_uframes_t aop_spkr_pcm_pointer(struct snd_soc_component *comp,
					      struct snd_pcm_substream *substream)
{
	struct aop_dai_priv *d = aop_dai_from_comp(comp);
	unsigned long flags;
	u64 hw;

	if (substream->stream == SNDRV_PCM_STREAM_CAPTURE)
		return snd_dmaengine_pcm_pointer(substream);

	if (d->safety)
		apple_speaker_safety_enforce_sw_params(substream->runtime);

	spin_lock_irqsave(&d->dma_lock, flags);
	hw = d->hwbytes;
	spin_unlock_irqrestore(&d->dma_lock, flags);
	return bytes_to_frames(substream->runtime, hw % d->buf_bytes);
}

static int aop_spkr_pcm_copy(struct snd_soc_component *comp,
			     struct snd_pcm_substream *substream, int channel,
			     unsigned long pos, struct iov_iter *src,
			     unsigned long bytes)
{
	struct aop_dai_priv *d = aop_dai_from_comp(comp);
	struct snd_pcm_runtime *rt = substream->runtime;
	u32 *buf;
	unsigned int i, nwords;
	int ret = 0;

	if (substream->stream == SNDRV_PCM_STREAM_CAPTURE) {
		dma_rmb();
		return copy_to_iter(rt->dma_area + pos, bytes, src) == bytes ? 0 : -EFAULT;
	}

	if (channel != 0 || (pos % d->frame_bytes) || (bytes % d->frame_bytes) ||
	    pos > rt->dma_bytes || bytes > rt->dma_bytes - pos)
		return -EINVAL;
	if (!bytes)
		return 0;

	if (READ_ONCE(d->safety_muted) ||
	    (d->safety && !apple_speaker_safety_is_active(d->safety)))
		return -EPIPE;

	buf = kvmalloc(bytes, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;

	if (copy_from_iter(buf, bytes, src) != bytes) {
		ret = -EFAULT;
		goto out_free;
	}

	nwords = bytes / sizeof(u32);
	if (d->flags & APPLE_AOP_DAI_F_FLOAT_DMA) {
		for (i = 0; i < nwords; i++)
			buf[i] = cpu_to_le32(aop_q31_to_f32_bits((s32)le32_to_cpu(buf[i])));
	} else {
		for (i = 0; i < nwords; i++)
			buf[i] = cpu_to_le32(aop_s32_to_s24_lsb32((s32)le32_to_cpu(buf[i])));
	}

	mutex_lock(&d->lock);
	if (READ_ONCE(d->safety_muted) ||
	    (d->safety && !apple_speaker_safety_is_active(d->safety))) {
		memset(rt->dma_area + pos, 0, bytes);
		dma_wmb();
		ret = -EPIPE;
	} else {
		memcpy(rt->dma_area + pos, buf, bytes);
		dma_wmb();
	}
	mutex_unlock(&d->lock);

out_free:
	kvfree(buf);
	return ret;
}

static int aop_spkr_pcm_mmap(struct snd_soc_component *comp,
			     struct snd_pcm_substream *substream,
			     struct vm_area_struct *vma)
{
	/* Samples must pass through .copy() for S24_LSB32 / float32 conversion. */
	return -ENXIO;
}

static int aop_spkr_pcm_new(struct snd_soc_component *comp,
			    struct snd_soc_pcm_runtime *rtd)
{
	struct aop_dai_priv *d = aop_dai_from_comp(comp);
	struct snd_pcm_substream *s =
		rtd->pcm->streams[SNDRV_PCM_STREAM_PLAYBACK].substream;

	if (!s || d->use_dmaengine)
		return 0;
	return snd_pcm_set_managed_buffer(s, SNDRV_DMA_TYPE_DEV, d->dma_dev,
					  64 * 1024, 131040);
}

static const struct snd_soc_component_driver aop_spkr_component = {
	.name		= "apple-aop-speaker",
	.open		= aop_spkr_pcm_open,
	.close		= aop_spkr_pcm_close,
	.hw_params	= aop_spkr_pcm_hw_params,
	.prepare	= aop_spkr_pcm_prepare,
	.trigger	= aop_spkr_pcm_trigger,
	.sync_stop	= aop_spkr_pcm_sync_stop,
	.pointer	= aop_spkr_pcm_pointer,
	.copy		= aop_spkr_pcm_copy,
	.mmap		= aop_spkr_pcm_mmap,
	.pcm_new	= aop_spkr_pcm_new,
};

static int aop_spkr_dai_set_fmt(struct snd_soc_dai *dai, unsigned int fmt)
{
	return 0;
}

static const struct snd_soc_dai_ops aop_spkr_dai_ops = {
	.set_fmt = aop_spkr_dai_set_fmt,
};

static struct snd_soc_dai_driver aop_spkr_dai_drivers[] = {
	{
		.name = "aop-speaker-tx",
		.ops = &aop_spkr_dai_ops,
		.playback = {
			.stream_name = "AOP Speaker TX",
			.channels_min = 1,
			.channels_max = AOP_SPKR_MAX_CHANNELS,
			.rates = SNDRV_PCM_RATE_48000,
			.formats = SNDRV_PCM_FMTBIT_S32_LE,
		},
	},
	{
		.name = "aop-speaker-rx",
		.ops = &aop_spkr_dai_ops,
		.capture = {
			.stream_name = "AOP Speaker Sense RX",
			.channels_min = 2,
			.channels_max = AOP_SPKR_MAX_CHANNELS * 2,
			.rates = SNDRV_PCM_RATE_48000,
			.formats = SNDRV_PCM_FMTBIT_S16_LE,
		},
	},
};

/* Exported hooks for macaudio.c's single unified speaker_safety */
void apple_aop_dai_bind_safety(struct snd_soc_dai *cpu_dai,
			      struct apple_speaker_safety *safety)
{
	struct aop_dai_priv *d;

	if (!cpu_dai || !cpu_dai->component)
		return;
	d = snd_soc_component_get_drvdata(cpu_dai->component);
	if (!d)
		return;
	WRITE_ONCE(d->safety, safety);
	WRITE_ONCE(d->safety_muted, true);
}
EXPORT_SYMBOL_GPL(apple_aop_dai_bind_safety);

void apple_aop_dai_mute_atomic(struct snd_soc_dai *cpu_dai)
{
	struct aop_dai_priv *d;
	unsigned long flags;

	if (!cpu_dai || !cpu_dai->component)
		return;
	d = snd_soc_component_get_drvdata(cpu_dai->component);
	if (!d)
		return;

	WRITE_ONCE(d->safety_muted, true);
	if (spin_trylock_irqsave(&d->dma_lock, flags)) {
		aop_spkr_dma_stop_atomic(d);
		spin_unlock_irqrestore(&d->dma_lock, flags);
	} else if (d->tx_regs && d->powered) {
		/* Panic/contention fallback: post raw LEAP TX stop directly. */
		writel(0, d->tx_regs + LEAP_TX_CH + 0x20);
		writel(1, d->tx_regs + 4);
		writel(0, d->tx_regs + LEAP_TX_CH + 0xa0);
		readl(d->tx_regs + 0);
	}
}
EXPORT_SYMBOL_GPL(apple_aop_dai_mute_atomic);

int apple_aop_dai_set_muted(struct snd_soc_dai *cpu_dai, bool muted)
{
	struct aop_dai_priv *d;
	struct snd_pcm_substream *stream = NULL;
	unsigned long flags;
	int ret = 0;

	if (!cpu_dai || !cpu_dai->component)
		return 0;
	d = snd_soc_component_get_drvdata(cpu_dai->component);
	if (!d)
		return 0;

	WRITE_ONCE(d->safety_muted, muted);
	if (!muted)
		return 0;

	mutex_lock(&d->lock);
	spin_lock_irqsave(&d->dma_lock, flags);
	aop_spkr_dma_stop_atomic(d);
	stream = d->stream;
	spin_unlock_irqrestore(&d->dma_lock, flags);
	hrtimer_cancel(&d->poll_timer);
	ret = aop_spkr_stop_pwrd_locked(d);
	mutex_unlock(&d->lock);

	if (stream)
		snd_pcm_stop_xrun(stream);
	return ret;
}
EXPORT_SYMBOL_GPL(apple_aop_dai_set_muted);

/* =========================================================================
 * Optional raw LEAP RX0 microphone capture (T8140 Neo / T8142 M5)
 * ========================================================================= */

static const struct snd_pcm_hardware aop_raw_mic_hw = {
	.info = SNDRV_PCM_INFO_INTERLEAVED | SNDRV_PCM_INFO_BLOCK_TRANSFER,
	.formats = SNDRV_PCM_FMTBIT_FLOAT_LE,
	.rates = SNDRV_PCM_RATE_48000,
	.rate_min = 48000,
	.rate_max = 48000,
	.channels_min = 2,
	.channels_max = 2,
	.buffer_bytes_max = 256 * 1024,
	.period_bytes_min = 3840,
	.period_bytes_max = 32768,
	.periods_min = 4,
	.periods_max = 32,
};

static void aop_raw_mic_queue(struct aop_raw_mic *m)
{
	unsigned int count;

	for (count = 0; count < 4; count++) {
		dma_addr_t addr = m->addr + m->submitted;

		if (readl(m->regs + LEAP_RX_CH + 0x70) & LEAP_RING_FULL)
			break;
		dma_wmb();
		writel(lower_32_bits(addr), m->proxy + 0x14000);
		writel(upper_32_bits(addr), m->proxy + 0x14000);
		writel(m->period, m->proxy + 0x14000);
		writel(0x110000 | (++m->descriptor_id & 0xffff), m->proxy + 0x14000);
		m->submitted = (m->submitted + m->period) % m->size;
	}
}

static void aop_raw_mic_stop(struct aop_raw_mic *m)
{
	if (m->irq_enabled) {
		disable_irq_nosync(m->irq);
		m->irq_enabled = false;
	}
	if (!m->powered)
		return;
	writel(0, m->regs + LEAP_RX_CH + 0x20);
	writel(1, m->regs + 0xc);
	writel(0, m->regs + LEAP_RX_CH + 0xa0);
	m->running = false;
}

static irqreturn_t aop_raw_mic_irq(int irq, void *cookie)
{
	struct aop_raw_mic *m = cookie;
	struct snd_pcm_substream *stream;
	unsigned long flags;
	u32 status, global, ring;
	unsigned int count, periods = 0;
	bool err = false;

	spin_lock_irqsave(&m->lock, flags);
	status = readl(m->regs + LEAP_RX_CH + 0x10);
	global = readl(m->regs + 0x50);
	if (!(readl(m->regs + 0x40) & 1) && !global) {
		spin_unlock_irqrestore(&m->lock, flags);
		return IRQ_NONE;
	}
	writel(~0U, m->regs + LEAP_RX_CH + 0x10);
	writel(~0U, m->regs + 0x50);
	stream = m->stream;
	if (m->running) {
		for (count = 0; count < 4; count++) {
			ring = readl(m->regs + LEAP_RX_CH + 0x74);
			if (ring & LEAP_RING_ERR) {
				err = true;
				break;
			}
			if (ring & LEAP_RING_EMPTY)
				break;
			readl(m->regs + 0x14100);
			readl(m->regs + 0x14100);
			readl(m->regs + 0x14100);
			readl(m->regs + 0x14100);
			m->completed = (m->completed + m->period) % m->size;
			periods++;
		}
		dma_rmb();
		if (readl(m->regs + LEAP_RX_CH + 0x70) & LEAP_RING_ERR)
			err = true;
		if (err)
			aop_raw_mic_stop(m);
		else
			aop_raw_mic_queue(m);
	}
	spin_unlock_irqrestore(&m->lock, flags);

	if (err) {
		dev_err_ratelimited(m->dev, "LEAP RX0 ring error status=%08x\n", status);
		if (stream)
			snd_pcm_stop_xrun(stream);
	} else {
		while (periods-- && stream)
			snd_pcm_period_elapsed(stream);
	}
	return IRQ_HANDLED;
}

static int aop_raw_mic_open(struct snd_pcm_substream *stream)
{
	struct aop_raw_mic *m = snd_pcm_substream_chip(stream);

	stream->runtime->hw = aop_raw_mic_hw;
	stream->runtime->hw.channels_min = m->channels;
	stream->runtime->hw.channels_max = m->channels;
	WRITE_ONCE(m->stream, stream);
	return snd_pcm_hw_constraint_integer(stream->runtime, SNDRV_PCM_HW_PARAM_PERIODS);
}

static int aop_raw_mic_poweroff(struct aop_raw_mic *m)
{
	int err = 0, second;

	if (m->powered) {
		synchronize_irq(m->irq);
		err = apple_aop_audio_power(m->context, APPLE_AOP_DEV_HPAI,
					    APPLE_AOP_PWR_PW0, 1);
		second = apple_aop_audio_power(m->context, APPLE_AOP_DEV_HPAI,
					       APPLE_AOP_PWR_IDLE, 0);
		if (!err)
			err = second;
		m->powered = false;
	}
	return err;
}

static int aop_raw_mic_close(struct snd_pcm_substream *stream)
{
	struct aop_raw_mic *m = snd_pcm_substream_chip(stream);
	unsigned long flags;

	spin_lock_irqsave(&m->lock, flags);
	aop_raw_mic_stop(m);
	m->stream = NULL;
	spin_unlock_irqrestore(&m->lock, flags);
	return aop_raw_mic_poweroff(m);
}

static int aop_raw_mic_hw_free(struct snd_pcm_substream *stream)
{
	return aop_raw_mic_poweroff(snd_pcm_substream_chip(stream));
}

static int aop_raw_mic_prepare(struct snd_pcm_substream *stream)
{
	struct aop_raw_mic *m = snd_pcm_substream_chip(stream);
	struct snd_pcm_runtime *rt = stream->runtime;
	unsigned long flags;
	int i, err;

	if (!m->powered) {
		err = apple_aop_audio_power(m->context, APPLE_AOP_DEV_HPAI,
					    APPLE_AOP_PWR_PW0, 0);
		if (err)
			return err;
		m->powered = true;
	}
	spin_lock_irqsave(&m->lock, flags);
	aop_raw_mic_stop(m);
	spin_unlock_irqrestore(&m->lock, flags);
	m->addr = rt->dma_addr;
	m->size = snd_pcm_lib_buffer_bytes(stream);
	m->period = snd_pcm_lib_period_bytes(stream);
	m->submitted = 0;
	m->completed = 0;
	m->descriptor_id = 0;
	if (!m->size || !m->period || (m->size % m->period))
		return -EINVAL;
	memset(rt->dma_area, 0, m->size);

	writel(readl(m->regs + 0x10) & ~BIT(6), m->regs + 0x10);
	writel(0x30001, m->regs + LEAP_RX_CH);
	writel(0x30000, m->regs + LEAP_RX_CH);
	writel(0x500, m->regs + LEAP_RX_CH + 0x70);
	writel(0x500, m->regs + LEAP_RX_CH + 0x74);
	for (i = 0; i < 4; i++)
		writel(~0U, m->regs + LEAP_RX_CH + 0x10 + 4 * i);
	writel(~0U, m->regs + LEAP_RX_CH + 0x34);
	writel(0, m->proxy + LEAP_RX_CH + 0x88);
	writel(1, m->proxy + 0xc);
	writel(1, m->proxy + LEAP_RX_CH);
	writel(0, m->proxy + LEAP_RX_CH);
	writel(0xf02, m->regs + LEAP_RX_CH + 0x40);
	writel(0xc0, m->regs + LEAP_RX_CH + 0x54);
	writel(1, m->regs + 0x104);
	for (i = 0; i < 4; i++)
		writel(~0U, m->regs + 0x50 + 4 * i);
	writel(~0U, m->regs + 0x60);
	writel(0x29b0000, m->regs + LEAP_RX_CH + 4);
	writel(3, m->regs + LEAP_RX_CH + 0xa0);
	writel(0x302, m->regs + LEAP_RX_CH + 0x30);
	writel(0, m->regs + LEAP_RX_CH + 0xa4);
	aop_raw_mic_queue(m);

	err = apple_aop_audio_power(m->context, APPLE_AOP_DEV_HPAI,
				    APPLE_AOP_PWR_PWRD, 1);
	if (err) {
		aop_raw_mic_poweroff(m);
		return err;
	}
	return 0;
}

static int aop_raw_mic_trigger(struct snd_pcm_substream *stream, int cmd)
{
	struct aop_raw_mic *m = snd_pcm_substream_chip(stream);
	unsigned long flags;
	int err = 0;

	spin_lock_irqsave(&m->lock, flags);
	switch (cmd) {
	case SNDRV_PCM_TRIGGER_START:
		m->running = true;
		if (!m->irq_enabled) {
			enable_irq(m->irq);
			m->irq_enabled = true;
		}
		writel(~0U, m->regs + LEAP_RX_CH + 0x10);
		writel(0x10463, m->regs + LEAP_RX_CH + 0x20);
		writel(3, m->regs + LEAP_RX_CH + 0xa0);
		writel(1, m->regs + 8);
		break;
	case SNDRV_PCM_TRIGGER_STOP:
		aop_raw_mic_stop(m);
		break;
	default:
		err = -EINVAL;
		break;
	}
	spin_unlock_irqrestore(&m->lock, flags);
	return err;
}

static snd_pcm_uframes_t aop_raw_mic_pointer(struct snd_pcm_substream *stream)
{
	struct aop_raw_mic *m = snd_pcm_substream_chip(stream);

	return bytes_to_frames(stream->runtime, READ_ONCE(m->completed));
}

static const struct snd_pcm_ops aop_raw_mic_ops = {
	.open		= aop_raw_mic_open,
	.close		= aop_raw_mic_close,
	.ioctl		= snd_pcm_lib_ioctl,
	.hw_free	= aop_raw_mic_hw_free,
	.prepare	= aop_raw_mic_prepare,
	.trigger	= aop_raw_mic_trigger,
	.pointer	= aop_raw_mic_pointer,
};

static void aop_dai_of_pdev_destroy(void *data)
{
	struct platform_device *pdev = data;

	of_platform_device_destroy(&pdev->dev, NULL);
}

static void aop_dai_of_pdev_put(void *data)
{
	put_device(&((struct platform_device *)data)->dev);
}

static struct device *aop_dai_get_dma_dev(struct device *parent,
					  struct device_node *parent_np,
					  const char *child_name)
{
	struct device_node *child_np;
	struct platform_device *pdev;
	int ret;

	child_np = of_get_child_by_name(parent_np, child_name);
	if (!child_np)
		return parent;

	pdev = of_find_device_by_node(child_np);
	if (pdev) {
		of_node_put(child_np);
		ret = devm_add_action_or_reset(parent, aop_dai_of_pdev_put, pdev);
		if (ret)
			return ERR_PTR(ret);
	} else {
		pdev = of_platform_device_create(child_np, NULL, parent);
		of_node_put(child_np);
		if (!pdev)
			return ERR_PTR(-ENODEV);

		ret = devm_add_action_or_reset(parent, aop_dai_of_pdev_destroy, pdev);
		if (ret)
			return ERR_PTR(ret);
	}

	ret = dma_set_mask_and_coherent(&pdev->dev, DMA_BIT_MASK(42));
	if (ret)
		return ERR_PTR(ret);

	return &pdev->dev;
}

static int aop_raw_mic_register(struct aop_dai_priv *d, struct device_node *np)
{
	struct aop_raw_mic *m;
	struct snd_card *card;
	struct snd_pcm *pcm;
	int rx_idx, proxy_idx, irq, err;

	rx_idx = of_property_match_string(np, "reg-names", "rx");
	proxy_idx = of_property_match_string(np, "reg-names", "rx-proxy");
	if (rx_idx < 0 || proxy_idx < 0)
		return 0;

	err = snd_devm_card_new(d->dev, -1, "AppleAOPMic", THIS_MODULE,
				sizeof(*m), &card);
	if (err)
		return err;

	m = card->private_data;
	m->dev = d->dev;
	m->context = d->context;
	m->card = card;
	m->channels = 2;
	of_property_read_u32(np, "apple,mic-channels", &m->channels);
	if (!m->channels || m->channels > 8)
		return -EINVAL;
	spin_lock_init(&m->lock);

	m->regs = devm_of_iomap(d->dev, np, rx_idx, NULL);
	if (IS_ERR(m->regs))
		return PTR_ERR(m->regs);
	m->proxy = devm_of_iomap(d->dev, np, proxy_idx, NULL);
	if (IS_ERR(m->proxy))
		return PTR_ERR(m->proxy);

	irq = of_irq_get_byname(np, "rx");
	if (irq < 0)
		return irq;
	m->irq = irq;
	err = devm_request_irq(d->dev, irq, aop_raw_mic_irq, IRQF_NO_AUTOEN,
			       "apple-aop-rx0", m);
	if (err)
		return err;

	err = snd_pcm_new(card, "AOP Microphone", 0, 0, 1, &pcm);
	if (err)
		return err;
	pcm->private_data = m;
	strscpy(pcm->name, "AOP Built-in Microphone", sizeof(pcm->name));
	snd_pcm_set_ops(pcm, SNDRV_PCM_STREAM_CAPTURE, &aop_raw_mic_ops);
	{
		struct device *rx_dma_dev = aop_dai_get_dma_dev(d->dev, np, "mic-dma");

		if (IS_ERR(rx_dma_dev))
			return PTR_ERR(rx_dma_dev);
		err = snd_pcm_set_managed_buffer_all(pcm, SNDRV_DMA_TYPE_DEV, rx_dma_dev,
						     128 * 1024, 256 * 1024);
	}
	if (err)
		return err;

	strscpy(card->driver, "aop_audio", sizeof(card->driver));
	strscpy(card->shortname, "Apple AOP Microphone", sizeof(card->shortname));
	strscpy(card->longname, "Apple AOP LEAP RX0 Microphone", sizeof(card->longname));
	d->raw_mic = m;
	return snd_card_register(card);
}

/* =========================================================================
 * Optional T8142 #power-domain-cells speaker-DMA genpd
 * ========================================================================= */

static int aop_spkr_genpd_on(struct generic_pm_domain *domain)
{
	struct aop_dai_priv *d = container_of(domain, struct aop_dai_priv, speaker_domain);
	int ret;

	mutex_lock(&d->pwr_lock);
	ret = apple_aop_audio_power(d->context, APPLE_AOP_DEV_SPKR,
				    APPLE_AOP_PWR_PW0, 0);
	if (!ret)
		d->speaker_warm_held = true;
	mutex_unlock(&d->pwr_lock);
	return ret;
}

static int aop_spkr_genpd_off(struct generic_pm_domain *domain)
{
	struct aop_dai_priv *d = container_of(domain, struct aop_dai_priv, speaker_domain);
	int ret;

	mutex_lock(&d->pwr_lock);
	ret = apple_aop_audio_power(d->context, APPLE_AOP_DEV_SPKR,
				    APPLE_AOP_PWR_IDLE, 0);
	if (!ret)
		d->speaker_warm_held = false;
	mutex_unlock(&d->pwr_lock);
	return ret;
}

static int aop_spkr_register_genpd(struct aop_dai_priv *d, struct device_node *np)
{
	u32 cells;
	int ret;

	if (!of_property_present(np, "#power-domain-cells"))
		return 0;
	ret = of_property_read_u32(np, "#power-domain-cells", &cells);
	if (ret || cells != 1)
		return -EINVAL;

	d->speaker_domain.name = devm_kasprintf(d->dev, GFP_KERNEL, "%s-speaker-dma",
						dev_name(d->dev));
	if (!d->speaker_domain.name)
		return -ENOMEM;
	d->speaker_domain.power_on = aop_spkr_genpd_on;
	d->speaker_domain.power_off = aop_spkr_genpd_off;
	d->speaker_domain.flags = GENPD_FLAG_ALWAYS_ON;

	ret = aop_spkr_genpd_on(&d->speaker_domain);
	if (ret)
		return ret;
	ret = pm_genpd_init(&d->speaker_domain, NULL, false);
	if (ret) {
		aop_spkr_genpd_off(&d->speaker_domain);
		return ret;
	}
	d->domains[0] = &d->speaker_domain;
	d->domain_data.domains = d->domains;
	d->domain_data.num_domains = ARRAY_SIZE(d->domains);
	ret = of_genpd_add_provider_onecell(np, &d->domain_data);
	if (ret) {
		pm_genpd_remove(&d->speaker_domain);
		aop_spkr_genpd_off(&d->speaker_domain);
		return ret;
	}
	d->has_genpd = true;
	return 0;
}

/* =========================================================================
 * Child platform device lifecycle (separate drvdata from Rust aop_audio)
 * ========================================================================= */

static int aop_dai_child_probe(struct platform_device *pdev)
{
	return 0;
}

static int aop_dai_child_suspend(struct device *dev)
{
	struct aop_dai_priv *d = dev_get_drvdata(dev);
	unsigned long flags;

	if (!d)
		return 0;

	spin_lock_irqsave(&d->dma_lock, flags);
	aop_spkr_dma_stop_atomic(d);
	spin_unlock_irqrestore(&d->dma_lock, flags);
	hrtimer_cancel(&d->poll_timer);
	cancel_delayed_work_sync(&d->notify_work);
	if (d->dma)
		dmaengine_terminate_sync(d->dma);

	mutex_lock(&d->lock);
	if (d->spkr_pwrd)
		aop_spkr_stop_pwrd_locked(d);
	if (d->raw_mic) {
		d->raw_mic->running = false;
		d->raw_mic->powered = false;
	}
	mutex_unlock(&d->lock);
	return 0;
}

static int aop_dai_child_resume(struct device *dev)
{
	struct aop_dai_priv *d = dev_get_drvdata(dev);
	int ret = 0;

	if (!d)
		return 0;

	mutex_lock(&d->lock);
	if (d->speaker_warm_held || d->pwr_users > 0 || d->powered) {
		ret = aop_spkr_power_locked(d, APPLE_AOP_PWR_PW0, 0);
		if (!ret && (d->flags & APPLE_AOP_DAI_F_PROP701))
			ret = apple_aop_audio_configure_prop701(d->context,
								d->channels,
								d->has_sense_rx);
		if (ret)
			dev_warn(dev, "failed to restore AOP speaker PW0 on resume: %d\n",
				 ret);
	}
	mutex_unlock(&d->lock);
	return 0;
}

static DEFINE_SIMPLE_DEV_PM_OPS(aop_dai_child_pm_ops,
				aop_dai_child_suspend, aop_dai_child_resume);

static struct platform_driver aop_dai_child_driver = {
	.probe = aop_dai_child_probe,
	.driver = {
		.name = "apple-aop-dai",
		.pm = pm_sleep_ptr(&aop_dai_child_pm_ops),
	},
};
static DEFINE_MUTEX(aop_dai_driver_lock);
static unsigned int aop_dai_driver_users;

static void aop_dai_driver_put(void *unused)
{
	mutex_lock(&aop_dai_driver_lock);
	if (!--aop_dai_driver_users)
		platform_driver_unregister(&aop_dai_child_driver);
	mutex_unlock(&aop_dai_driver_lock);
}

static int aop_dai_driver_get(struct device *parent)
{
	int ret = 0;

	mutex_lock(&aop_dai_driver_lock);
	if (!aop_dai_driver_users)
		ret = platform_driver_register(&aop_dai_child_driver);
	if (!ret)
		aop_dai_driver_users++;
	mutex_unlock(&aop_dai_driver_lock);
	if (ret)
		return ret;
	return devm_add_action_or_reset(parent, aop_dai_driver_put, NULL);
}

static void aop_dai_child_unregister(void *data)
{
	platform_device_unregister(data);
}

static void aop_dai_cleanup(void *data)
{
	struct aop_dai_priv *d = data;
	unsigned long flags;

	WRITE_ONCE(d->safety_muted, true);
	spin_lock_irqsave(&d->dma_lock, flags);
	aop_spkr_dma_stop_atomic(d);
	spin_unlock_irqrestore(&d->dma_lock, flags);
	hrtimer_cancel(&d->poll_timer);
	cancel_delayed_work_sync(&d->notify_work);

	if (d->dma) {
		dmaengine_terminate_sync(d->dma);
		dma_release_channel(d->dma);
	}
	if (d->has_genpd) {
		of_genpd_del_provider(dev_of_node(d->dev));
		if (!pm_genpd_remove(&d->speaker_domain) && d->speaker_warm_held)
			aop_spkr_genpd_off(&d->speaker_domain);
	}
	apple_aop_audio_context_put(d->context);
}

int apple_aop_dai_register(struct device *parent, const void *context, u32 flags)
{
	struct device_node *np = dev_of_node(parent);
	struct platform_device_info info = {
		.parent = parent,
		.name = "apple-aop-dai",
		.id = PLATFORM_DEVID_AUTO,
		.fwnode = dev_fwnode(parent),
		.of_node_reused = true,
	};
	struct platform_device *child;
	struct aop_dai_priv *d;
	int tx_idx, ret;

	ret = aop_dai_driver_get(parent);
	if (ret)
		goto err_put_ctx;

	child = platform_device_register_full(&info);
	if (IS_ERR(child)) {
		ret = PTR_ERR(child);
		goto err_put_ctx;
	}
	ret = devm_add_action_or_reset(parent, aop_dai_child_unregister, child);
	if (ret)
		goto err_put_ctx;

	d = devm_kzalloc(&child->dev, sizeof(*d), GFP_KERNEL);
	if (!d) {
		ret = -ENOMEM;
		goto err_put_ctx;
	}
	d->dev = &child->dev;
	d->context = context;
	d->flags = flags;
	d->safety_muted = true;
	mutex_init(&d->lock);
	mutex_init(&d->pwr_lock);
	spin_lock_init(&d->dma_lock);
	INIT_DELAYED_WORK(&d->notify_work, aop_spkr_notify_work);
	hrtimer_setup(&d->poll_timer, aop_spkr_poll_timer, CLOCK_MONOTONIC,
		      HRTIMER_MODE_REL);

	ret = devm_add_action_or_reset(&child->dev, aop_dai_cleanup, d);
	if (ret)
		return ret; /* action already ran or context released on reset */

	d->channels = (flags & APPLE_AOP_DAI_F_PROP701) ? 6U : 2U;
	of_property_read_u32(np, "apple,speaker-channels", &d->channels);
	if (d->channels < 1 || d->channels > AOP_SPKR_MAX_CHANNELS)
		return -EINVAL;
	d->frame_bytes = d->channels * sizeof(u32);

	of_property_read_u32(np, "apple,tx-sram-base", &d->tx_sram_base);
	if (d->tx_sram_base > U16_MAX - LEAP_TX_SRAM_BYTES)
		return -EINVAL;

	ret = dma_set_mask_and_coherent(d->dev, DMA_BIT_MASK(42));
	if (ret)
		return ret;

	ret = aop_spkr_register_genpd(d, np);
	if (ret)
		return ret;

	/* Optional raw LEAP RX0 mic capture (T8140/T8142) */
	if (flags & APPLE_AOP_DAI_F_RAW_MIC_RX) {
		ret = aop_raw_mic_register(d, np);
		if (ret)
			return ret;
	}

	/*
	 * Speaker transport: DMAengine ("speaker-tx") or raw LEAP TX0 MMIO ("tx").
	 * On AOP-owned ADMAC banks (T6041/T8142), speaker-tx registers are gated
	 * until AOP powers the speaker interface to PW0, so acquire the DMAengine
	 * channel lazily in aop_spkr_pcm_open() instead of during probe.
	 */
	d->dma_dev = d->dev;
	if (of_property_match_string(np, "dma-names", "speaker-tx") >= 0) {
		d->use_dmaengine = true;
		if (of_property_match_string(np, "dma-names", "speaker-rx") >= 0)
			d->has_sense_rx = true;
	} else {
		tx_idx = of_property_match_string(np, "reg-names", "tx");
		if (tx_idx >= 0) {
			struct device *tx_dma_dev = aop_dai_get_dma_dev(d->dev, np, "speaker-dma");

			if (IS_ERR(tx_dma_dev))
				return PTR_ERR(tx_dma_dev);
			d->dma_dev = tx_dma_dev;
			d->tx_regs = devm_of_iomap(d->dev, np, tx_idx, NULL);
			if (IS_ERR(d->tx_regs))
				return PTR_ERR(d->tx_regs);
		}
	}

	if (d->use_dmaengine || d->tx_regs) {
		platform_set_drvdata(child, d);
		ret = devm_snd_soc_register_component(d->dev, &aop_spkr_component,
						      aop_spkr_dai_drivers,
						      d->has_sense_rx ? 2 : 1);
		if (ret)
			return ret;
	}

	return 0;

err_put_ctx:
	apple_aop_audio_context_put(context);
	return ret;
}
