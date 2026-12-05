// SPDX-License-Identifier: GPL-2.0-only
/*
 * ASoC machine driver for Apple Silicon Macs
 *
 * Copyright (C) The Asahi Linux Contributors
 *
 * Based on sound/soc/qcom/{sc7180.c|common.c}
 * Copyright (c) 2018, Linaro Limited.
 * Copyright (c) 2020, The Linux Foundation. All rights reserved.
 *
 *
 * The platform driver has independent frontend and backend DAIs with the
 * option of routing backends to any of the frontends. The platform
 * driver configures the routing based on DPCM couplings in ASoC runtime
 * structures, which in turn are determined from DAPM paths by ASoC. But the
 * platform driver doesn't supply relevant DAPM paths and leaves that up for
 * the machine driver to fill in. The filled-in virtual topology can be
 * anything as long as any backend isn't connected to more than one frontend
 * at any given time. (The limitation is due to the unsupported case of
 * reparenting of live BEs.)
 */

/* #define DEBUG */

#include <linux/delay.h>
#include <linux/gpio/consumer.h>
#include <linux/io.h>
#include <linux/capability.h>
#include <linux/module.h>
#include <linux/of_address.h>
#include <linux/of_device.h>
#include <linux/of_platform.h>
#include <linux/platform_device.h>
#include <linux/regmap.h>
#include <sound/core.h>
#include <sound/jack.h>
#include <sound/pcm.h>
#include <sound/simple_card_utils.h>
#include <sound/soc.h>
#include <sound/soc-jack.h>
#include <uapi/linux/input-event-codes.h>

#include "../codecs/tas2764.h"
#include "../codecs/tas2770.h"
#include "mca.h"
#include "speaker_safety.h"
#if IS_REACHABLE(CONFIG_SND_SOC_APPLE_AOP_AUDIO)
#include "aop_dai.h"
#else
static inline void apple_aop_dai_bind_safety(struct snd_soc_dai *cpu_dai,
					     struct apple_speaker_safety *safety)
{
}

static inline void apple_aop_dai_mute_atomic(struct snd_soc_dai *cpu_dai)
{
}

static inline int apple_aop_dai_set_muted(struct snd_soc_dai *cpu_dai, bool muted)
{
	return 0;
}
#endif

/* Analog Devices SSM3515 direct mute registers (sound/soc/codecs/ssm3515.c) */
#define SSM3515_REG_DAC		0x02
#define SSM3515_REG_DAC_MUTE	BIT(6)
#define SSM3515_REG_DAC_VOL	0x03
#define SSM3515_REG_DAC_VOL_0DB	0x40
#define SSM3515_REG_DAC_VOL_MUTE 0xff

#define DRIVER_NAME "snd-soc-macaudio"

/*
 * CPU side is bit and frame clock provider
 * I2S has both clocks inverted
 */
#define MACAUDIO_DAI_FMT	(SND_SOC_DAIFMT_I2S | \
				 SND_SOC_DAIFMT_CBC_CFC | \
				 SND_SOC_DAIFMT_GATED | \
				 SND_SOC_DAIFMT_IB_IF)
#define MACAUDIO_JACK_MASK	(SND_JACK_HEADSET | SND_JACK_HEADPHONE)
#define MACAUDIO_SLOTWIDTH	32
/*
 * Maximum BCLK frequency
 *
 * Codec maximums:
 *  CS42L42  26.0 MHz
 *  TAS2770  27.1 MHz
 *  TAS2764  24.576 MHz
 */
#define MACAUDIO_MAX_BCLK_FREQ	24576000

#define SPEAKER_MAGIC_VALUE	(s32)0xdec1be15
#define SPEAKER_MAGIC_STRICT	(s32)0xdec1be16
/* milliseconds (legacy speakersafetyd mode) */
#define SPEAKER_LOCK_TIMEOUT 250

enum macaudio_amp_type {
	AMP_NONE,
	AMP_TAS5770,
	AMP_SN012776,
	AMP_SSM3515,
};

enum macaudio_spkr_config {
	SPKR_NONE,	/* No speakers */
	SPKR_1W,	/* 1 woofer / ch */
	SPKR_2W,	/* 2 woofers / ch */
	SPKR_1W1T,	/* 1 woofer + 1 tweeter / ch */
	SPKR_2W1T,	/* 2 woofers + 1 tweeter / ch */
};

enum macaudio_safety_mode {
	SAFETY_LEGACY = 0,
	SAFETY_LEASE,
};

struct macaudio_mca_layout;

struct macaudio_platform_cfg {
	bool enable_speakers;
	enum macaudio_amp_type amp;
	enum macaudio_spkr_config speakers;
	bool stereo;
	int amp_gain;
	int safe_vol;
	bool lease_only;
	bool is_aop;
	const struct macaudio_mca_layout *mca_layout;
};

static const char *volume_control_names[] = {
	[AMP_TAS5770] = "* Speaker Playback Volume",
	[AMP_SN012776] = "* Speaker Volume",
	[AMP_SSM3515] = "* DAC Playback Volume",
};

#define SN012776_0DB 201
#define SN012776_DB(x) (SN012776_0DB + 2 * (x))
/* Same as SN012776 */
#define TAS5770_0DB SN012776_0DB
#define TAS5770_DB(x) SN012776_DB(x)

#define SSM3515_0DB (255 - 64) /* +24dB max, steps of 3/8 dB */
#define SSM3515_DB(x) (SSM3515_0DB + (8 * (x) / 3))

/*
 * Frontend layout for MCA controllers whose clusters divide a fixed 24 MHz
 * reference (T8132). Only 250 fs at 48 kHz divides it evenly, so every
 * frontend uses that frame. As on macOS, the speakers and their V/I sense
 * share cluster 0 (the sense capture follows the speaker clocks) and the
 * headphone jack uses cluster 2.
 */
struct macaudio_fe_layout {
	const char *cpu;		/* frontend DAI */
	unsigned int slots;		/* TDM slots */
	unsigned int slot_width;
	bool speakers;			/* takes the speaker clock inversion */
};

struct macaudio_mca_layout {
	struct macaudio_fe_layout fe[3];	/* Primary, Secondary, Speaker Sense */
	unsigned int bclk_ratio;
	unsigned int rate;
	u64 formats;			/* playback sample formats */
	unsigned int speaker_inv;	/* clock inversion of the speaker links */
	bool headset_capture;
	bool codec_rx_tdm;		/* the jack codec takes its slots as rx_mask */
	const struct snd_soc_dapm_route *routes;
	unsigned int num_routes;
};

struct ma_codec_idle {
	int idle_mode;
	u32 idle_mask;
};

struct macaudio_snd_data {
	struct snd_soc_card card;
	struct snd_soc_jack jack;
	int jack_plugin_state;

	const struct macaudio_platform_cfg *cfg;
	const struct macaudio_mca_layout *mca;
	bool is_aop;
	bool has_speakers;
	bool has_headphones;
	bool has_sense;
	bool has_safety;
	unsigned int max_channels;

	/* Internal hard-IRQ speaker safety watchdog (zero UAPI changes) */
	struct apple_speaker_safety *lease;
	struct snd_kcontrol *speaker_fault_kctl;
	enum macaudio_safety_mode safety_mode;
	bool lease_muted;
	bool kctls_locked;
	struct snd_soc_dai *aop_cpu_dai;

	/* Optional shared atomic SDZ/enable cutoff GPIO (AOP boards) */
	struct gpio_desc *enable_gpio;
	void __iomem *sdz_pin;
	bool sdz_cut;
	bool tas_regcache_dirty;

	struct macaudio_link_props {
		/* frontend props */
		unsigned int bclk_ratio;
		pid_t fe_owner_tgid;
		bool fe_constrained;
		unsigned int tdm_slots, tdm_slot_width;	/* 0: from bclk_ratio */
		bool is_sense;

		/* backend props */
		bool is_speakers;
		bool is_headphones;
		unsigned int tdm_mask;
		struct ma_codec_idle *codecs;
	} *link_props;

	int speaker_sample_rate;
	struct snd_kcontrol *speaker_sample_rate_kctl;

	struct mutex volume_lock_mutex;
	bool speaker_volume_unlocked;
	bool speaker_volume_was_locked;
	struct snd_kcontrol *speaker_lock_kctl;
	struct snd_ctl_file *speaker_lock_owner;
	u64 bes_active;
	bool speaker_lock_timeout_enabled;
	ktime_t speaker_lock_timeout;
	ktime_t speaker_lock_remain;
	struct delayed_work lock_timeout_work;
	struct work_struct lock_update_work;

	const char *speaker_slot_names[8];
	char speaker_chmap[256];
};

static int please_blow_up_my_speakers;
module_param(please_blow_up_my_speakers, int, 0444);
MODULE_PARM_DESC(please_blow_up_my_speakers, "Allow unsafe or untested operating configurations");

SND_SOC_DAILINK_DEFS(primary,
	DAILINK_COMP_ARRAY(COMP_CPU("mca-pcm-0")), // CPU
	DAILINK_COMP_ARRAY(COMP_DUMMY()), // CODEC
	DAILINK_COMP_ARRAY(COMP_EMPTY())); // platform (filled at runtime)

SND_SOC_DAILINK_DEFS(secondary,
	DAILINK_COMP_ARRAY(COMP_CPU("mca-pcm-1")), // CPU
	DAILINK_COMP_ARRAY(COMP_DUMMY()), // CODEC
	DAILINK_COMP_ARRAY(COMP_EMPTY()));

SND_SOC_DAILINK_DEFS(sense,
	DAILINK_COMP_ARRAY(COMP_CPU("mca-pcm-2")), // CPU
	DAILINK_COMP_ARRAY(COMP_DUMMY()), // CODEC
	DAILINK_COMP_ARRAY(COMP_EMPTY()));

static struct snd_soc_dai_link macaudio_fe_links[] = {
	{
		.name = "Primary",
		.stream_name = "Primary",
		.dynamic = 1,
		.dpcm_merged_rate = 1,
		.dpcm_merged_chan = 1,
		.dpcm_merged_format = 1,
		.dai_fmt = MACAUDIO_DAI_FMT,
		SND_SOC_DAILINK_REG(primary),
	},
	{
		.name = "Secondary",
		.stream_name = "Secondary",
		.dynamic = 1,
		.dpcm_merged_rate = 1,
		.dpcm_merged_chan = 1,
		.dpcm_merged_format = 1,
		.dai_fmt = MACAUDIO_DAI_FMT,
		.playback_only = 1,
		SND_SOC_DAILINK_REG(secondary),
	},
	{
		.name = "Speaker Sense",
		.stream_name = "Speaker Sense",
		.capture_only = 1,
		.dynamic = 1,
		.dai_fmt = (SND_SOC_DAIFMT_I2S | \
					SND_SOC_DAIFMT_CBP_CFP | \
					SND_SOC_DAIFMT_GATED | \
					SND_SOC_DAIFMT_IB_IF),
		SND_SOC_DAILINK_REG(sense),
	},
};

static struct macaudio_link_props macaudio_fe_link_props[] = {
	{
		/*
		 * Primary FE
		 *
		 * The bclk ratio at 64 for the primary frontend is important
		 * to ensure that the headphones codec's idea of left and right
		 * in a stereo stream over I2S fits in nicely with everyone else's.
		 * (This is until the headphones codec's driver supports
		 * set_tdm_slot.)
		 *
		 * The low bclk ratio precludes transmitting more than two
		 * channels over I2S, but that's okay since there is the secondary
		 * FE for speaker arrays anyway.
		 */
		.bclk_ratio = 64,
	},
	{
		/*
		 * Secondary FE
		 *
		 * Here we want frames plenty long to be able to drive all
		 * those fancy speaker arrays.
		 */
		.bclk_ratio = 256,
	},
	{
		.is_sense = 1,
	}
};

static void macaudio_vlimit_unlock(struct macaudio_snd_data *ma, bool unlock)
{
	int ret, max;
	const char *name = volume_control_names[ma->cfg->amp];

	if (!name) {
		WARN_ON_ONCE(1);
		return;
	}

	switch (ma->cfg->amp) {
	case AMP_NONE:
		WARN_ON_ONCE(1);
		return;
	case AMP_TAS5770:
		if (unlock)
			max = TAS5770_0DB;
		else
			max = 1; //TAS5770_DB(ma->cfg->safe_vol);
		break;
	case AMP_SN012776:
		if (unlock)
			max = SN012776_0DB;
		else
			max = 1; //SN012776_DB(ma->cfg->safe_vol);
		break;
	case AMP_SSM3515:
		if (unlock)
			max = SSM3515_0DB;
		else
			max = SSM3515_DB(ma->cfg->safe_vol);
		break;
	}

	ret = snd_soc_limit_volume(&ma->card, name, max);
	if (ret < 0)
		dev_err(ma->card.dev, "Failed to %slock volume %s: %d\n",
			unlock ? "un" : "", name, ret);
}

static void macaudio_vlimit_update(struct macaudio_snd_data *ma)
{
	int i;
	bool unlock = true;
	struct snd_kcontrol *kctl;
	const char *reason;

	/* Do nothing if there is no safety configured */
	if (!ma->has_safety)
		return;

	/* Check that someone is holding the main lock */
	if (!ma->speaker_lock_owner) {
		reason = "Main control not locked";
		unlock = false;
	}

	/* Check that the control has been pinged within the timeout */
	if (ma->speaker_lock_remain <= 0) {
		reason = "Lock timeout";
		unlock = false;
	}

	/* Check that *every* limited control is locked by the same owner */
	list_for_each_entry(kctl, &ma->card.snd_card->controls, list) {
		if(!snd_soc_control_matches(kctl, volume_control_names[ma->cfg->amp]))
			continue;

		for (i = 0; i < kctl->count; i++) {
			if (kctl->vd[i].owner != ma->speaker_lock_owner) {
				reason = "Not all child controls locked by the same process";
				unlock = false;
			}
		}
	}


	if (unlock != ma->speaker_volume_unlocked) {
		if (unlock) {
			dev_info(ma->card.dev, "Speaker volumes unlocked\n");
		} else  {
			dev_info(ma->card.dev, "Speaker volumes locked: %s\n", reason);
			ma->speaker_volume_was_locked = true;
		}

		macaudio_vlimit_unlock(ma, unlock);
		ma->speaker_volume_unlocked = unlock;
		snd_ctl_notify(ma->card.snd_card, SNDRV_CTL_EVENT_MASK_VALUE,
			       &ma->speaker_lock_kctl->id);
	}
}

static void macaudio_vlimit_enable_timeout(struct macaudio_snd_data *ma)
{
	mutex_lock(&ma->volume_lock_mutex);

	if (ma->speaker_lock_timeout_enabled) {
		mutex_unlock(&ma->volume_lock_mutex);
		return;
	}

	if (ma->speaker_lock_remain > 0) {
		ma->speaker_lock_timeout = ktime_add(ktime_get(), ma->speaker_lock_remain);
		schedule_delayed_work(&ma->lock_timeout_work, usecs_to_jiffies(ktime_to_us(ma->speaker_lock_remain)));
		dev_dbg(ma->card.dev, "Enabling volume limit timeout: %ld us left\n",
			(long)ktime_to_us(ma->speaker_lock_remain));
	}

	macaudio_vlimit_update(ma);

	ma->speaker_lock_timeout_enabled = true;
	mutex_unlock(&ma->volume_lock_mutex);
}

static void macaudio_vlimit_disable_timeout(struct macaudio_snd_data *ma)
{
	ktime_t now;

	mutex_lock(&ma->volume_lock_mutex);

	if (!ma->speaker_lock_timeout_enabled) {
		mutex_unlock(&ma->volume_lock_mutex);
		return;
	}

	now = ktime_get();

	cancel_delayed_work(&ma->lock_timeout_work);

	if (ktime_after(now, ma->speaker_lock_timeout))
		ma->speaker_lock_remain = 0;
	else if (ma->speaker_lock_remain > 0)
		ma->speaker_lock_remain = ktime_sub(ma->speaker_lock_timeout, now);

	dev_dbg(ma->card.dev, "Disabling volume limit timeout: %ld us left\n",
		(long)ktime_to_us(ma->speaker_lock_remain));

	macaudio_vlimit_update(ma);

	ma->speaker_lock_timeout_enabled = false;

	mutex_unlock(&ma->volume_lock_mutex);
}

static void macaudio_vlimit_timeout_work(struct work_struct *wrk)
{
        struct macaudio_snd_data *ma = container_of(to_delayed_work(wrk),
						    struct macaudio_snd_data, lock_timeout_work);

	mutex_lock(&ma->volume_lock_mutex);

	ma->speaker_lock_remain = 0;
	macaudio_vlimit_update(ma);

	mutex_unlock(&ma->volume_lock_mutex);
}

static void macaudio_vlimit_update_work(struct work_struct *wrk)
{
        struct macaudio_snd_data *ma = container_of(wrk,
						    struct macaudio_snd_data, lock_update_work);

	if (READ_ONCE(ma->safety_mode) == SAFETY_LEASE)
		return;

	if (ma->bes_active)
		macaudio_vlimit_enable_timeout(ma);
	else
		macaudio_vlimit_disable_timeout(ma);
}

static void macaudio_sdz_cut_atomic(struct macaudio_snd_data *ma)
{
	if (ma->sdz_pin) {
		/*
		 * Force the physical pin low even if AOP mutated the cached
		 * pinctrl output register (e.g. T6041 J616).
		 */
		writel((readl(ma->sdz_pin) & ~0x6f) | 2, ma->sdz_pin);
		readl(ma->sdz_pin);
		WRITE_ONCE(ma->sdz_cut, true);
		WRITE_ONCE(ma->tas_regcache_dirty, true);
	} else if (ma->enable_gpio) {
		gpiod_set_value(ma->enable_gpio, 0);
		WRITE_ONCE(ma->sdz_cut, true);
		WRITE_ONCE(ma->tas_regcache_dirty, true);
	}
}

static void macaudio_sdz_enable(struct macaudio_snd_data *ma)
{
	if (ma->sdz_pin) {
		writel((readl(ma->sdz_pin) & ~0x6f) | 3, ma->sdz_pin);
		readl(ma->sdz_pin);
		WRITE_ONCE(ma->sdz_cut, false);
	} else if (ma->enable_gpio) {
		gpiod_set_value(ma->enable_gpio, 1);
		WRITE_ONCE(ma->sdz_cut, false);
	}
}

static bool macaudio_kctl_is_speaker_protected(struct macaudio_snd_data *ma,
					       struct snd_kcontrol *kctl)
{
	const char *name = kctl->id.name;

	if (!strcmp(name, "Speaker Switch") ||
	    !strcmp(name, "Speaker Playback Switch") ||
	    !strcmp(name, "Speaker Playback Mux"))
		return true;

	if (ma->cfg->amp != AMP_NONE && volume_control_names[ma->cfg->amp] &&
	    snd_soc_control_matches(kctl, volume_control_names[ma->cfg->amp]))
		return true;

	if (snd_soc_control_matches(kctl, "* Amp Gain Volume") ||
	    snd_soc_control_matches(kctl, "Amp Gain Volume") ||
	    snd_soc_control_matches(kctl, "* DAC Analog Gain Select") ||
	    snd_soc_control_matches(kctl, "DAC Analog Gain Select") ||
	    snd_soc_control_matches(kctl, "* ISENSE Switch") ||
	    snd_soc_control_matches(kctl, "ISENSE Switch") ||
	    snd_soc_control_matches(kctl, "* VSENSE Switch") ||
	    snd_soc_control_matches(kctl, "VSENSE Switch") ||
	    snd_soc_control_matches(kctl, "* HPF Switch") ||
	    snd_soc_control_matches(kctl, "HPF Switch"))
		return true;

	return false;
}

static void macaudio_lock_speaker_kctls(struct macaudio_snd_data *ma, bool lock)
{
	struct snd_card *snd_card = ma->card.snd_card;
	struct snd_kcontrol *kctl;
	unsigned int i;

	if (!snd_card || ma->kctls_locked == lock)
		return;

	list_for_each_entry(kctl, &snd_card->controls, list) {
		if (!macaudio_kctl_is_speaker_protected(ma, kctl))
			continue;
		for (i = 0; i < kctl->count; i++) {
			if (lock)
				kctl->vd[i].access &= ~SNDRV_CTL_ELEM_ACCESS_WRITE;
			else
				kctl->vd[i].access |= SNDRV_CTL_ELEM_ACCESS_WRITE;
		}
		snd_ctl_notify(snd_card, SNDRV_CTL_EVENT_MASK_INFO, &kctl->id);
	}
	ma->kctls_locked = lock;
}

static void macaudio_reset_all_tas2764(struct macaudio_snd_data *ma,
				       bool cache_mute_dvc)
{
#if IS_REACHABLE(CONFIG_SND_SOC_TAS2764)
	struct snd_soc_pcm_runtime *rtd;
	struct snd_soc_dai *dai;
	int i;

	if (ma->cfg->amp != AMP_SN012776)
		return;

	for_each_card_rtds(&ma->card, rtd) {
		if (!ma->link_props[rtd->dai_link->id].is_speakers)
			continue;
		for_each_rtd_codec_dais(rtd, i, dai) {
			tas2764_external_reset(dai->component);
			if (cache_mute_dvc)
				snd_soc_component_write(dai->component,
							TAS2764_DVC,
							TAS2764_DVC_MAX);
		}
	}
#endif
}

static int macaudio_codec_set_mute(struct macaudio_snd_data *ma,
				   struct snd_soc_component *comp,
				   bool muted)
{
	unsigned int pwr;
	int ret;

	switch (ma->cfg->amp) {
	case AMP_NONE:
		return 0;

	case AMP_SN012776:
		if (muted) {
			ret = snd_soc_component_write(comp, TAS2764_DVC,
						      TAS2764_DVC_MAX);
			if (ret < 0)
				return ret;
			pwr = snd_soc_component_read(comp, TAS2764_PWR_CTRL);
			if ((pwr & TAS2764_PWR_CTRL_MASK) == TAS2764_PWR_CTRL_ACTIVE)
				ret = snd_soc_component_update_bits(
					comp, TAS2764_PWR_CTRL,
					TAS2764_PWR_CTRL_MASK,
					TAS2764_PWR_CTRL_MUTE);
			return ret < 0 ? ret : 0;
		}
		ret = snd_soc_component_write(comp, TAS2764_DVC, 0);
		if (ret < 0)
			return ret;
		pwr = snd_soc_component_read(comp, TAS2764_PWR_CTRL);
		if ((pwr & TAS2764_PWR_CTRL_MASK) == TAS2764_PWR_CTRL_MUTE)
			ret = snd_soc_component_update_bits(
				comp, TAS2764_PWR_CTRL,
				TAS2764_PWR_CTRL_MASK,
				TAS2764_PWR_CTRL_ACTIVE);
		return ret < 0 ? ret : 0;

	case AMP_TAS5770:
		if (muted) {
			ret = snd_soc_component_write(comp, TAS2770_PLAY_CFG_REG2,
						      TAS2770_PLAY_CFG_REG2_VMAX);
			if (ret < 0)
				return ret;
			pwr = snd_soc_component_read(comp, TAS2770_PWR_CTRL);
			if ((pwr & TAS2770_PWR_CTRL_MASK) == TAS2770_PWR_CTRL_ACTIVE)
				ret = snd_soc_component_update_bits(
					comp, TAS2770_PWR_CTRL,
					TAS2770_PWR_CTRL_MASK,
					TAS2770_PWR_CTRL_MUTE);
			return ret < 0 ? ret : 0;
		}
		ret = snd_soc_component_write(comp, TAS2770_PLAY_CFG_REG2, 0);
		if (ret < 0)
			return ret;
		pwr = snd_soc_component_read(comp, TAS2770_PWR_CTRL);
		if ((pwr & TAS2770_PWR_CTRL_MASK) == TAS2770_PWR_CTRL_MUTE)
			ret = snd_soc_component_update_bits(
				comp, TAS2770_PWR_CTRL,
				TAS2770_PWR_CTRL_MASK,
				TAS2770_PWR_CTRL_ACTIVE);
		return ret < 0 ? ret : 0;

	case AMP_SSM3515:
		if (muted) {
			ret = snd_soc_component_write(comp, SSM3515_REG_DAC_VOL,
						      SSM3515_REG_DAC_VOL_MUTE);
			if (ret < 0)
				return ret;
			ret = snd_soc_component_update_bits(comp, SSM3515_REG_DAC,
							    SSM3515_REG_DAC_MUTE,
							    SSM3515_REG_DAC_MUTE);
			return ret < 0 ? ret : 0;
		}
		ret = snd_soc_component_write(comp, SSM3515_REG_DAC_VOL,
					      SSM3515_REG_DAC_VOL_0DB);
		if (ret < 0)
			return ret;
		ret = snd_soc_component_update_bits(comp, SSM3515_REG_DAC,
						    SSM3515_REG_DAC_MUTE, 0);
		return ret < 0 ? ret : 0;
	}
	return 0;
}

static void macaudio_safety_notify(void *priv)
{
	struct macaudio_snd_data *ma = priv;

	if (!ma->card.snd_card)
		return;
	if (ma->speaker_lock_kctl)
		snd_ctl_notify(ma->card.snd_card, SNDRV_CTL_EVENT_MASK_VALUE,
			       &ma->speaker_lock_kctl->id);
	if (ma->speaker_fault_kctl)
		snd_ctl_notify(ma->card.snd_card, SNDRV_CTL_EVENT_MASK_VALUE,
			       &ma->speaker_fault_kctl->id);
}

/*
 * Safely XRUN-stop all non-sense frontend playback PCMs that can feed speakers.
 * Iterates immutable card RTDs and lets snd_pcm_stop_xrun() lock the substream
 * and verify runtime/running safely (avoids unlocked dpcm->fe_clients walk and
 * NULL runtime dereference).
 */
static void macaudio_stop_speaker_fes(struct macaudio_snd_data *ma)
{
	struct snd_soc_pcm_runtime *rtd;

	if (!ma->card.instantiated)
		return;

	for_each_card_rtds(&ma->card, rtd) {
		struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
		struct snd_pcm_substream *fe_sub;

		if (rtd->dai_link->no_pcm || props->is_sense || !rtd->pcm)
			continue;
		fe_sub = rtd->pcm->streams[SNDRV_PCM_STREAM_PLAYBACK].substream;
		if (fe_sub)
			snd_pcm_stop_xrun(fe_sub);
	}
}

static void macaudio_lease_mute_atomic(void *priv)
{
	struct macaudio_snd_data *ma = priv;
	struct snd_soc_dai *aop_dai = READ_ONCE(ma->aop_cpu_dai);

	WRITE_ONCE(ma->lease_muted, true);
	macaudio_sdz_cut_atomic(ma);
	if (aop_dai) {
		apple_aop_dai_mute_atomic(aop_dai);
	} else if (!ma->is_aop && ma->card.instantiated) {
		struct snd_soc_pcm_runtime *rtd;

		for_each_card_rtds(&ma->card, rtd) {
			struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];

			if (rtd->dai_link->no_pcm || props->is_sense)
				continue;
			apple_mca_mute_atomic(snd_soc_rtd_to_cpu(rtd, 0),
					      SNDRV_PCM_STREAM_PLAYBACK);
		}
	}
}

static int macaudio_lease_set_mute(void *priv, bool muted)
{
	struct macaudio_snd_data *ma = priv;
	struct snd_soc_dai *aop_dai = READ_ONCE(ma->aop_cpu_dai);
	struct snd_soc_pcm_runtime *rtd;
	struct snd_soc_dai *dai;
	int i, ret = 0, err = 0;

	if (muted) {
		WRITE_ONCE(ma->lease_muted, true);

		if (aop_dai) {
			err = apple_aop_dai_set_muted(aop_dai, true);
			if (err && !ret)
				ret = err;
		} else if (!ma->is_aop) {
			macaudio_stop_speaker_fes(ma);
		}

		/*
		 * If the board owns a shared SDZ cutoff line, softly ramp down
		 * active TAS2764 amps (DVC=MAX + MUTE -> 6-7 ms -> SHUTDOWN ->
		 * 2-3 ms) on graceful mute before pulling SDZ low to avoid
		 * class-D pop. ALWAYS ensure regcache is reset to cache-only
		 * DVC=MAX even if mute_atomic() already asserted SDZ low (H2),
		 * and skip live I2C accesses while SDZ is cut.
		 */
		if (ma->sdz_pin || ma->enable_gpio) {
			if (!READ_ONCE(ma->sdz_cut) && ma->cfg->amp == AMP_SN012776) {
				bool need_ramp = false;

				for_each_card_rtds(&ma->card, rtd) {
					if (!ma->link_props[rtd->dai_link->id].is_speakers)
						continue;
					for_each_rtd_codec_dais(rtd, i, dai) {
						unsigned int pwr;

						pwr = snd_soc_component_read(dai->component,
									     TAS2764_PWR_CTRL);
						if ((pwr & TAS2764_PWR_CTRL_MASK) !=
						    TAS2764_PWR_CTRL_SHUTDOWN)
							need_ramp = true;
						macaudio_codec_set_mute(ma, dai->component, true);
					}
				}
				if (need_ramp) {
					usleep_range(6000, 7000);
					if (!READ_ONCE(ma->sdz_cut)) {
						for_each_card_rtds(&ma->card, rtd) {
							if (!ma->link_props[rtd->dai_link->id].is_speakers)
								continue;
							for_each_rtd_codec_dais(rtd, i, dai)
								snd_soc_component_update_bits(
									dai->component,
									TAS2764_PWR_CTRL,
									TAS2764_PWR_CTRL_MASK,
									TAS2764_PWR_CTRL_SHUTDOWN);
						}
						usleep_range(2000, 3000);
					}
				}
			}
			if (!READ_ONCE(ma->sdz_cut) || READ_ONCE(ma->tas_regcache_dirty)) {
				macaudio_reset_all_tas2764(ma, true);
				WRITE_ONCE(ma->tas_regcache_dirty, false);
			}
			if (!READ_ONCE(ma->sdz_cut)) {
				macaudio_sdz_cut_atomic(ma);
				WRITE_ONCE(ma->tas_regcache_dirty, false);
			}
			return ret;
		}

		for_each_card_rtds(&ma->card, rtd) {
			if (!ma->link_props[rtd->dai_link->id].is_speakers)
				continue;
			for_each_rtd_codec_dais(rtd, i, dai) {
				err = macaudio_codec_set_mute(ma, dai->component, true);
				if (err && !ret)
					ret = err;
			}
		}
		return ret;
	}

	/*
	 * Unmute path: if SDZ was cut, restore TAS2764 chips safely (reset ->
	 * cache DVC=MAX -> SDZ high -> 1-2 ms settle -> external_restore)
	 * BEFORE lifting mute so chips can never wake at 0 dB with stale regs.
	 */
	if ((ma->sdz_pin || ma->enable_gpio) && READ_ONCE(ma->sdz_cut)) {
		macaudio_reset_all_tas2764(ma, true);
		WRITE_ONCE(ma->tas_regcache_dirty, false);
		macaudio_sdz_enable(ma);
		usleep_range(1000, 2000);

		if (ma->cfg->amp == AMP_SN012776) {
#if IS_REACHABLE(CONFIG_SND_SOC_TAS2764)
			for_each_card_rtds(&ma->card, rtd) {
				if (!ma->link_props[rtd->dai_link->id].is_speakers)
					continue;
				for_each_rtd_codec_dais(rtd, i, dai) {
					ret = tas2764_external_restore(dai->component);
					if (ret < 0) {
						macaudio_reset_all_tas2764(ma, true);
						macaudio_sdz_cut_atomic(ma);
						WRITE_ONCE(ma->tas_regcache_dirty, false);
						apple_speaker_safety_fault(ma->lease,
									   APPLE_SPKR_FAULT_AMP_HW);
						return ret;
					}
				}
			}
#endif
		}
	}

	for_each_card_rtds(&ma->card, rtd) {
		if (!ma->link_props[rtd->dai_link->id].is_speakers)
			continue;
		for_each_rtd_codec_dais(rtd, i, dai) {
			ret = macaudio_codec_set_mute(ma, dai->component, false);
			if (ret < 0) {
				apple_speaker_safety_fault(ma->lease,
							   APPLE_SPKR_FAULT_AMP_HW);
				return ret;
			}
		}
	}

	WRITE_ONCE(ma->lease_muted, false);
	if (aop_dai)
		apple_aop_dai_set_muted(aop_dai, false);
	return 0;
}

static const struct apple_speaker_safety_ops macaudio_lease_ops = {
	.mute_atomic	= macaudio_lease_mute_atomic,
	.set_mute	= macaudio_lease_set_mute,
	.notify		= macaudio_safety_notify,
};

static int macaudio_copy_link(struct device *dev, struct snd_soc_dai_link *target,
			       struct snd_soc_dai_link *source)
{
	memcpy(target, source, sizeof(struct snd_soc_dai_link));

	target->cpus = devm_kmemdup(dev, target->cpus,
				sizeof(*target->cpus) * target->num_cpus,
				GFP_KERNEL);
	target->codecs = devm_kmemdup(dev, target->codecs,
				sizeof(*target->codecs) * target->num_codecs,
				GFP_KERNEL);
	target->platforms = devm_kmemdup(dev, target->platforms,
				sizeof(*target->platforms) * target->num_platforms,
				GFP_KERNEL);

	if (!target->cpus || !target->codecs || !target->platforms)
		return -ENOMEM;

	return 0;
}

static int macaudio_parse_of_component(struct device_node *node, int index,
				struct snd_soc_dai_link_component *comp)
{
	struct of_phandle_args args;
	int ret;

	ret = of_parse_phandle_with_args(node, "sound-dai", "#sound-dai-cells",
						index, &args);
	if (ret)
		return ret;
	comp->of_node = args.np;
	return snd_soc_get_dai_name(&args, &comp->dai_name);
}

/*
 * Parse one DPCM backend from the devicetree. This means taking one
 * of the CPU DAIs and combining it with one or more CODEC DAIs.
 */
static int macaudio_parse_of_be_dai_link(struct macaudio_snd_data *ma,
				struct snd_soc_dai_link *link,
				int be_index, int ncodecs_per_be,
				struct device_node *cpu,
				struct device_node *codec)
{
	struct snd_soc_dai_link_component *comp;
	struct device *dev = ma->card.dev;
	int codec_base = be_index * ncodecs_per_be;
	int ret, i;

	link->no_pcm = 1;

	link->dai_fmt = MACAUDIO_DAI_FMT;

	link->num_codecs = ncodecs_per_be;
	link->codecs = devm_kcalloc(dev, ncodecs_per_be,
				    sizeof(*comp), GFP_KERNEL);
	link->num_cpus = 1;
	link->cpus = devm_kzalloc(dev, sizeof(*comp), GFP_KERNEL);

	if (!link->codecs || !link->cpus)
		return -ENOMEM;

	link->num_platforms = 0;

	for_each_link_codecs(link, i, comp) {
		ret = macaudio_parse_of_component(codec, codec_base + i, comp);
		if (ret)
			return dev_err_probe(ma->card.dev, ret, "parsing CODEC DAI of link '%s' at %pOF\n",
					     link->name, codec);
	}

	ret = macaudio_parse_of_component(cpu, be_index, link->cpus);
	if (ret)
		return dev_err_probe(ma->card.dev, ret, "parsing CPU DAI of link '%s' at %pOF\n",
				     link->name, codec);

	link->name = link->cpus[0].dai_name;

	return 0;
}

static int macaudio_get_codec_idle_props(struct device_node *np,
					 struct ma_codec_idle *idle, int i,
					 int be_index, int ncodecs_per_cpu)
{
	char propname[32];
	int ret, sys_codec;

	/*
	 * Depending on the BE index on the DAI, we need to offset our i
	 */
	sys_codec = i + (be_index * ncodecs_per_cpu);

	snprintf(propname, 32, "dai-tdm-idle-mode-%d", sys_codec);
	ret = of_property_match_string(np, propname, "zero");
	if (!ret) {
		idle->idle_mode = SND_SOC_DAI_TDM_IDLE_ZERO;
	} else {
		ret = of_property_match_string(np, propname, "pulldown");
		if (!ret)
			idle->idle_mode = SND_SOC_DAI_TDM_IDLE_PULLDOWN;
		else
			return ret;
	}

	snprintf(propname, 32, "dai-tdm-slot-tx-idle-mask-%d", sys_codec);
	of_property_read_u32(np, propname, &idle->idle_mask);

	return 0;
}

static void macaudio_apply_fe_layout(struct macaudio_snd_data *ma)
{
	const struct macaudio_mca_layout *l = ma->mca;
	int i;

	for (i = 0; i < ARRAY_SIZE(macaudio_fe_links); i++) {
		struct snd_soc_dai_link *link = &ma->card.dai_link[i];
		struct macaudio_link_props *props = &ma->link_props[i];

		link->cpus->dai_name = l->fe[i].cpu;
		props->tdm_slots = l->fe[i].slots;
		props->tdm_slot_width = l->fe[i].slot_width;
		if (!props->is_sense)
			props->bclk_ratio = l->bclk_ratio;
		if (l->fe[i].speakers)
			link->dai_fmt = (link->dai_fmt & ~SND_SOC_DAIFMT_INV_MASK) |
					l->speaker_inv;
		if (!props->is_sense && !link->playback_only && !l->headset_capture)
			link->playback_only = 1;
	}
}

static int macaudio_wait_for_dma(struct device *dev, struct device_node *mca)
{
	struct device_node *np = of_parse_phandle(mca, "dmas", 0);
	struct platform_device *dma;
	bool bound;

	if (!np)
		return 0;
	dma = of_find_device_by_node(np);
	of_node_put(np);
	if (!dma)
		return dev_err_probe(dev, -EPROBE_DEFER, "waiting for audio DMA controller\n");
	bound = device_is_bound(&dma->dev);
	put_device(&dma->dev);
	return bound ? 0 : dev_err_probe(dev, -EPROBE_DEFER, "waiting for audio DMA controller\n");
}

static int macaudio_parse_of_aop(struct macaudio_snd_data *ma)
{
	struct snd_soc_card *card = &ma->card;
	struct device *dev = card->dev;
	struct device_node *np = NULL, *cpu = NULL, *codec = NULL;
	struct snd_soc_dai_link *link;
	struct macaudio_link_props *link_props;
	int num_links = 0, ret, i;

	for_each_available_child_of_node(dev->of_node, np)
		num_links++;
	if (!num_links)
		return -EINVAL;

	card->dai_link = devm_kcalloc(dev, num_links, sizeof(*link), GFP_KERNEL);
	ma->link_props = devm_kcalloc(dev, num_links, sizeof(*link_props), GFP_KERNEL);
	if (!card->dai_link || !ma->link_props)
		return -ENOMEM;

	link = card->dai_link;
	link_props = ma->link_props;
	num_links = 0;

	for_each_available_child_of_node(dev->of_node, np) {
		const char *link_name;
		bool speakers;
		int num_codecs = 0;

		ret = of_property_read_string(np, "link-name", &link_name);
		if (ret) {
			dev_err_probe(dev, ret, "missing link name\n");
			goto err_free;
		}
		speakers = !strcmp(link_name, "Speaker") ||
			   !strcmp(link_name, "Speakers");

		cpu = of_get_child_by_name(np, "cpu");
		codec = of_get_child_by_name(np, "codec");
		if (!cpu) {
			ret = dev_err_probe(dev, -EINVAL, "missing CPU node for '%s'\n", link_name);
			goto err_free;
		}

		link->id = num_links;
		link->name = link_name;
		link->stream_name = link_name;
		link->nonatomic = 1;
		link->ignore_pmdown_time = 1;
		link->playback_only = speakers ? 1 : 0;
		link->dai_fmt = SND_SOC_DAIFMT_I2S | SND_SOC_DAIFMT_NB_IF |
				SND_SOC_DAIFMT_CBC_CFC;

		link->num_cpus = 1;
		link->cpus = devm_kzalloc(dev, sizeof(*link->cpus), GFP_KERNEL);
		link->num_platforms = 1;
		link->platforms = devm_kzalloc(dev, sizeof(*link->platforms), GFP_KERNEL);
		if (!link->cpus || !link->platforms) {
			ret = -ENOMEM;
			goto err_free;
		}

		if (speakers) {
			struct snd_soc_dai_link_component query = {};
			struct snd_soc_dai *cpu_dai;
			struct of_phandle_args args;

			ret = of_parse_phandle_with_args(cpu, "sound-dai",
							 "#sound-dai-cells", 0, &args);
			if (ret) {
				dev_err_probe(dev, ret, "parsing AOP CPU DAI for '%s'\n",
					      link_name);
				goto err_free;
			}
			query.of_node = args.np;
			query.dai_name = "aop-speaker-tx";
			cpu_dai = snd_soc_find_dai_with_mutex(&query);
			of_node_put(args.np);
			if (!cpu_dai) {
				ret = dev_err_probe(dev, -EPROBE_DEFER,
						    "waiting for aop-speaker-tx DAI\n");
				goto err_free;
			}
			link->cpus[0].name = devm_kstrdup(dev, cpu_dai->component->name,
							  GFP_KERNEL);
			if (!link->cpus[0].name) {
				ret = -ENOMEM;
				goto err_free;
			}
			link->cpus[0].dai_name = "aop-speaker-tx";
			link->platforms[0].name = link->cpus[0].name;
		} else {
			ret = macaudio_parse_of_component(cpu, 0, link->cpus);
			if (ret) {
				dev_err_probe(dev, ret, "parsing AOP CPU DAI for '%s'\n",
					      link_name);
				goto err_free;
			}
			link->platforms[0].of_node = link->cpus[0].of_node;
		}

		if (codec) {
			num_codecs = of_count_phandle_with_args(codec, "sound-dai",
								 "#sound-dai-cells");
			if (num_codecs <= 0) {
				ret = dev_err_probe(dev, -EINVAL,
						    "missing codec sound-dai at %pOF\n", codec);
				goto err_free;
			}
			link->num_codecs = num_codecs;
			link->codecs = devm_kcalloc(dev, num_codecs,
						    sizeof(*link->codecs), GFP_KERNEL);
			if (!link->codecs) {
				ret = -ENOMEM;
				goto err_free;
			}
			for (i = 0; i < num_codecs; i++) {
				ret = macaudio_parse_of_component(codec, i, &link->codecs[i]);
				if (ret) {
					dev_err_probe(dev, ret,
						      "parsing codec DAI %d for '%s'\n",
						      i, link_name);
					goto err_free;
				}
			}
			link_props->codecs = devm_kcalloc(dev, num_codecs,
							  sizeof(*link_props->codecs),
							  GFP_KERNEL);
			if (!link_props->codecs) {
				ret = -ENOMEM;
				goto err_free;
			}
		} else {
			/* AOP-internal amp (e.g. T8140 MacBook Neo): dummy ASoC codec. */
			link->num_codecs = 1;
			link->codecs = devm_kzalloc(dev, sizeof(*link->codecs), GFP_KERNEL);
			if (!link->codecs) {
				ret = -ENOMEM;
				goto err_free;
			}
			link->codecs[0].name = "snd-soc-dummy";
			link->codecs[0].dai_name = "snd-soc-dummy-dai";
		}

		link_props->is_speakers = speakers;
		link_props->is_headphones = !speakers;
		if (speakers) {
			ma->has_speakers = true;
			if (num_codecs > 0)
				link_props->tdm_mask = GENMASK(num_codecs - 1, 0);
		} else {
			ma->has_headphones = true;
		}

		of_node_put(codec);
		of_node_put(cpu);
		codec = cpu = NULL;
		link++;
		link_props++;
		num_links++;
	}

	card->num_links = num_links;
	return 0;

err_free:
	of_node_put(codec);
	of_node_put(cpu);
	of_node_put(np);
	return ret;
}

static int macaudio_parse_of(struct macaudio_snd_data *ma)
{
	struct device_node *codec = NULL;
	struct device_node *cpu = NULL;
	struct device_node *np = NULL;
	struct device_node *platform = NULL;
	struct snd_soc_dai_link *link = NULL;
	struct snd_soc_card *card = &ma->card;
	struct device *dev = card->dev;
	struct macaudio_link_props *link_props;
	int ret, num_links, i;

	ret = snd_soc_of_parse_card_name(card, "model");
	if (ret) {
		dev_err_probe(dev, ret, "parsing card name\n");
		return ret;
	}
	/*
	 * Set long_name to prevent snd_soc_set_dmi_name() from setting one from
	 * make believe data u-boot provides in its SMBIOS emulation.
	 */
	card->long_name = card->name;

	if (ma->is_aop)
		return macaudio_parse_of_aop(ma);

	/* Populate links, start with the fixed number of FE links */
	num_links = ARRAY_SIZE(macaudio_fe_links);

	/* Now add together the (dynamic) number of BE links */
	for_each_available_child_of_node(dev->of_node, np) {
		int num_cpus;

		cpu = of_get_child_by_name(np, "cpu");
		if (!cpu) {
			ret = dev_err_probe(dev, -EINVAL,
				"missing CPU DAI node at %pOF\n", np);
			goto err_free;
		}

		num_cpus = of_count_phandle_with_args(cpu, "sound-dai",
						"#sound-dai-cells");

		if (num_cpus <= 0) {
			ret = dev_err_probe(card->dev, -EINVAL,
				"missing sound-dai property at %pOF\n", cpu);
			goto err_free;
		}
		of_node_put(cpu);
		cpu = NULL;

		/* Each CPU specified counts as one BE link */
		num_links += num_cpus;
	}

	/* Allocate the DAI link array */
	card->dai_link = devm_kcalloc(dev, num_links, sizeof(*link), GFP_KERNEL);
	ma->link_props = devm_kcalloc(dev, num_links, sizeof(*ma->link_props), GFP_KERNEL);
	if (!card->dai_link || !ma->link_props)
		return -ENOMEM;

	link = card->dai_link;
	link_props = ma->link_props;

	for (i = 0; i < ARRAY_SIZE(macaudio_fe_links); i++) {
		ret = macaudio_copy_link(dev, link, &macaudio_fe_links[i]);
		if (ret)
			goto err_free;

		memcpy(link_props, &macaudio_fe_link_props[i], sizeof(struct macaudio_link_props));
		link++; link_props++;
	}

	for (i = 0; i < num_links; i++)
		card->dai_link[i].id = i;

	if (ma->mca)
		macaudio_apply_fe_layout(ma);

	/* We might disable the speakers, so count again */
	num_links = ARRAY_SIZE(macaudio_fe_links);

	/* Fill in the BEs */
	for_each_available_child_of_node(dev->of_node, np) {
		const char *link_name;
		bool speakers;
		int be_index, num_codecs, num_bes, ncodecs_per_cpu, nchannels;
		unsigned int left_mask, right_mask;

		ret = of_property_read_string(np, "link-name", &link_name);
		if (ret) {
			dev_err_probe(card->dev, ret, "missing link name\n");
			goto err_free;
		}

		dev_dbg(ma->card.dev, "parsing link '%s'\n", link_name);

		speakers = !strcmp(link_name, "Speaker")
			   || !strcmp(link_name, "Speakers");
		if (speakers) {
			if (!ma->cfg->enable_speakers  && !please_blow_up_my_speakers) {
				dev_err(card->dev, "driver can't assure safety on this model, disabling speakers\n");
				continue;
			}
			ma->has_speakers = 1;
			if (ma->cfg->amp != AMP_SSM3515 && ma->cfg->safe_vol != 0)
				ma->has_sense = 1;
		}

		cpu = of_get_child_by_name(np, "cpu");
		codec = of_get_child_by_name(np, "codec");

		if (!codec || !cpu) {
			ret = dev_err_probe(dev, -EINVAL,
				"missing DAI specifications for '%s'\n", link_name);
			goto err_free;
		}

		num_bes = of_count_phandle_with_args(cpu, "sound-dai",
						     "#sound-dai-cells");
		if (num_bes <= 0) {
			ret = dev_err_probe(card->dev, -EINVAL,
				"missing sound-dai property at %pOF\n", cpu);
			goto err_free;
		}

		num_codecs = of_count_phandle_with_args(codec, "sound-dai",
							"#sound-dai-cells");
		if (num_codecs <= 0) {
			ret = dev_err_probe(card->dev, -EINVAL,
				"missing sound-dai property at %pOF\n", codec);
			goto err_free;
		}

		dev_dbg(ma->card.dev, "link '%s': %d CPUs %d CODECs\n",
			link_name, num_bes, num_codecs);

		if (num_codecs % num_bes != 0) {
			ret = dev_err_probe(card->dev, -EINVAL,
				"bad combination of CODEC (%d) and CPU (%d) number at %pOF\n",
				num_codecs, num_bes, np);
			goto err_free;
		}

		/*
		 * Now parse the cpu/codec lists into a number of DPCM backend links.
		 * In each link there will be one DAI from the cpu list paired with
		 * an evenly distributed number of DAIs from the codec list. (As is
		 * the binding semantics.)
		 */
		ncodecs_per_cpu = num_codecs / num_bes;
		nchannels = num_codecs * (speakers ? 1 : 2);

		/* Save the max number of channels on the platform */
		if (nchannels > ma->max_channels)
			ma->max_channels = nchannels;

		/*
		 * If there is a single speaker, assign two channels to it, because
		 * it can do downmix.
		 */
		if (nchannels < 2)
			nchannels = 2;

		left_mask = 0;
		for (i = 0; i < nchannels; i += 2)
			left_mask = left_mask << 2 | 1;
		right_mask = left_mask << 1;

		for (be_index = 0; be_index < num_bes; be_index++) {
			/*
			 * Set initial link name to be overwritten by a BE-specific
			 * name later so that we can use at least use the provisional
			 * name in error messages.
			 */
			link->name = link_name;

			ret = macaudio_parse_of_be_dai_link(ma, link, be_index,
							    ncodecs_per_cpu, cpu, codec);
			if (ret)
				goto err_free;

			if (speakers && ma->mca)
				link->dai_fmt = (link->dai_fmt & ~SND_SOC_DAIFMT_INV_MASK) |
						ma->mca->speaker_inv;

			link_props->is_speakers = speakers;
			link_props->is_headphones = !speakers;
			if (!speakers)
				ma->has_headphones = true;

			link_props->codecs = devm_kcalloc(dev, ncodecs_per_cpu,
							  sizeof(struct ma_codec_idle), GFP_KERNEL);
			if (!link_props->codecs)
				return -ENOMEM;
			for (i = 0; i < ncodecs_per_cpu; i++) {
				ret = macaudio_get_codec_idle_props(np, &link_props->codecs[i],
								    i, be_index, ncodecs_per_cpu);

				/* Not every codec's bus keeper will be configured */
				if (ret)
					dev_dbg(card->dev, "Codec %d has no idle props\n", i);
			}

			if (num_bes == 2) {
				/* This sound peripheral is split between left and right BE */
				link_props->tdm_mask = be_index ? right_mask : left_mask;
			} else if (speakers && ma->mca && num_codecs == 1) {
				/* Mono T8132 speaker (e.g. Mac mini J773g): single slot 0 */
				link_props->tdm_mask = 1;
				ma->link_props[1].tdm_slots = 1;
			} else {
				/* One BE covers all of the peripheral */
				link_props->tdm_mask = left_mask | right_mask;
			}

			/* Steal platform OF reference for use in FE links later */
			platform = link->cpus->of_node;

			link++; link_props++;
		}

		of_node_put(codec);
		of_node_put(cpu);
		cpu = codec = NULL;

		num_links += num_bes;
	}

	if (platform) {
		ret = macaudio_wait_for_dma(dev, platform);
		if (ret)
			goto err_free;
	}

	for (i = 0; i < ARRAY_SIZE(macaudio_fe_links); i++)
		card->dai_link[i].platforms->of_node = platform;

	/* Skip the speaker sense PCM link if this amp has no sense (or no speakers) */
	if (!ma->has_sense) {
		for (i = 0; i < ARRAY_SIZE(macaudio_fe_links); i++) {
			if (ma->link_props[i].is_sense) {
				memmove(&card->dai_link[i], &card->dai_link[i + 1],
					(num_links - i - 1) * sizeof (struct snd_soc_dai_link));
				num_links--;
				break;
			}
		}
	}

	card->num_links = num_links;

	return 0;

err_free:
	of_node_put(codec);
	of_node_put(cpu);
	of_node_put(np);

	if (!card->dai_link)
		return ret;

	for (i = 0; i < num_links; i++) {
		/*
		 * TODO: If we don't go through this path are the references
		 * freed inside ASoC?
		 */
		snd_soc_of_put_dai_link_codecs(&card->dai_link[i]);
		snd_soc_of_put_dai_link_cpus(&card->dai_link[i]);
	}

	return ret;
}

static int macaudio_get_runtime_bclk_ratio(struct snd_pcm_substream *substream)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct snd_soc_dpcm *dpcm;

	/*
	 * If this is a FE, look it up in link_props directly.
	 * If this is a BE, look it up in the respective FE.
	 */
	if (!rtd->dai_link->no_pcm)
		return ma->link_props[rtd->dai_link->id].bclk_ratio;

	for_each_dpcm_fe(rtd, substream->stream, dpcm) {
		int fe_id = dpcm->fe->dai_link->id;

		return ma->link_props[fe_id].bclk_ratio;
	}

	return 0;
}

/*
 * The sense capture runs at the speaker rate. With a fixed-rate layout it can
 * also be configured before the speakers first play.
 */
static unsigned int macaudio_sense_rate(struct macaudio_snd_data *ma,
					struct snd_soc_dai *cpu_dai)
{
	if (cpu_dai->symmetric_rate || !ma->mca)
		return cpu_dai->symmetric_rate;
	return ma->mca->rate;
}

static bool macaudio_fe_routes_to_speakers(struct snd_soc_pcm_runtime *rtd)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct snd_soc_dpcm *dpcm;

	for_each_dpcm_be(rtd, SNDRV_PCM_STREAM_PLAYBACK, dpcm) {
		if (ma->link_props[dpcm->be->dai_link->id].is_speakers)
			return true;
	}
	return false;
}

static int macaudio_be_startup(struct snd_pcm_substream *substream)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	struct snd_soc_dpcm *dpcm;
	int ret;

	if (!props->is_speakers || substream->stream != SNDRV_PCM_STREAM_PLAYBACK ||
	    READ_ONCE(ma->safety_mode) != SAFETY_LEASE)
		return 0;

	if (!apple_speaker_safety_check_owner(ma->lease))
		return -EPERM;

	for_each_dpcm_fe(rtd, SNDRV_PCM_STREAM_PLAYBACK, dpcm) {
		struct snd_pcm_substream *fe_sub =
			dpcm->fe->pcm ?
			dpcm->fe->pcm->streams[SNDRV_PCM_STREAM_PLAYBACK].substream :
			NULL;

		if (!fe_sub || !fe_sub->runtime)
			continue;
		ret = apple_speaker_safety_constrain_pcm(ma->lease, fe_sub->runtime);
		if (ret < 0)
			return ret;
		apple_mca_set_stream_constrained(snd_soc_rtd_to_cpu(dpcm->fe, 0),
						 SNDRV_PCM_STREAM_PLAYBACK, true);
	}
	return 0;
}

static int macaudio_dpcm_hw_params(struct snd_pcm_substream *substream,
				   struct snd_pcm_hw_params *params)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	struct snd_soc_dai *cpu_dai = snd_soc_rtd_to_cpu(rtd, 0);
	struct snd_interval *rate = hw_param_interval(params,
						      SNDRV_PCM_HW_PARAM_RATE);
	int bclk_ratio = macaudio_get_runtime_bclk_ratio(substream);
	int i;

	if (props->is_sense) {
		rate->min = rate->max = macaudio_sense_rate(ma, cpu_dai);
		return 0;
	}

	/* Speakers BE */
	if (props->is_speakers) {
		if (substream->stream == SNDRV_PCM_STREAM_CAPTURE) {
			/* Sense PCM: keep the existing BE rate (0 if not already running) */
			rate->min = rate->max = macaudio_sense_rate(ma, cpu_dai);

			return 0;
		} else {
			if (READ_ONCE(ma->safety_mode) == SAFETY_LEASE &&
			    !apple_speaker_safety_check_owner(ma->lease))
				return -EPERM;
			/*
			 * Set the sense PCM rate control to inform userspace of the
			 * new sample rate.
			 */
			ma->speaker_sample_rate = params_rate(params);
			if (ma->speaker_sample_rate_kctl)
				snd_ctl_notify(ma->card.snd_card,
					       SNDRV_CTL_EVENT_MASK_VALUE,
					       &ma->speaker_sample_rate_kctl->id);
		}
	}

	if (bclk_ratio) {
		struct snd_soc_dai *dai;
		int mclk = params_rate(params) * bclk_ratio;

		for_each_rtd_codec_dais(rtd, i, dai) {
			snd_soc_dai_set_sysclk(dai, 0, mclk, SND_SOC_CLOCK_IN);
			snd_soc_dai_set_bclk_ratio(dai, bclk_ratio);
		}

		snd_soc_dai_set_sysclk(cpu_dai, 0, mclk, SND_SOC_CLOCK_OUT);
		snd_soc_dai_set_bclk_ratio(cpu_dai, bclk_ratio);
	}

	return 0;
}

static int macaudio_fe_startup(struct snd_pcm_substream *substream)
{

	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	int max_rate, ret;

	if (ma->mca) {
		ret = snd_pcm_hw_constraint_single(substream->runtime,
						   SNDRV_PCM_HW_PARAM_RATE,
						   ma->mca->rate);
		if (ret < 0)
			return ret;
	}

	if (props->is_sense) {
		if (READ_ONCE(ma->safety_mode) == SAFETY_LEASE &&
		    !apple_speaker_safety_check_owner(ma->lease))
			return -EPERM;
		/*
		 * Sense stream will not return data while playback is inactive,
		 * so do not time out.
		 */
		substream->wait_time = MAX_SCHEDULE_TIMEOUT;
		return 0;
	}

	if (substream->stream == SNDRV_PCM_STREAM_PLAYBACK) {
		WRITE_ONCE(props->fe_owner_tgid, task_tgid_nr(current));
		WRITE_ONCE(props->fe_constrained, false);
	}

	if (substream->stream == SNDRV_PCM_STREAM_PLAYBACK &&
	    READ_ONCE(ma->safety_mode) == SAFETY_LEASE &&
	    macaudio_fe_routes_to_speakers(rtd)) {
		if (!apple_speaker_safety_check_owner(ma->lease))
			return -EPERM;
		ret = apple_speaker_safety_constrain_pcm(ma->lease, substream->runtime);
		if (ret < 0)
			return ret;
		apple_mca_set_stream_constrained(snd_soc_rtd_to_cpu(rtd, 0),
						 SNDRV_PCM_STREAM_PLAYBACK, true);
		WRITE_ONCE(props->fe_constrained, true);
	}

	if (ma->mca) {
		ret = snd_pcm_hw_constraint_mask64(substream->runtime,
						   SNDRV_PCM_HW_PARAM_FORMAT,
						   ma->mca->formats);
		if (ret < 0)
			return ret;
	}

	ret = snd_pcm_hw_constraint_minmax(substream->runtime,
					   SNDRV_PCM_HW_PARAM_CHANNELS,
					   0, ma->max_channels);
	if (ret < 0)
		return ret;

	max_rate = MACAUDIO_MAX_BCLK_FREQ / props->bclk_ratio;
	ret = snd_pcm_hw_constraint_minmax(substream->runtime,
					   SNDRV_PCM_HW_PARAM_RATE,
					   0, max_rate);
	if (ret < 0)
		return ret;

	return 0;
}

static int macaudio_fe_hw_params(struct snd_pcm_substream *substream,
				   struct snd_pcm_hw_params *params)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct snd_soc_pcm_runtime *be;
	struct snd_soc_dpcm *dpcm;

	be = NULL;
	for_each_dpcm_be(rtd, substream->stream, dpcm) {
		be = dpcm->be;
		break;
	}

	if (!be) {
		dev_err(rtd->dev, "opening PCM device '%s' with no audio route configured by the user\n",
				rtd->dai_link->name);
		return -EINVAL;
	}

	return macaudio_dpcm_hw_params(substream, params);
}


static void macaudio_dpcm_shutdown(struct snd_pcm_substream *substream)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct snd_soc_dai *cpu_dai = snd_soc_rtd_to_cpu(rtd, 0);
	struct snd_soc_dai *dai;
	int bclk_ratio = macaudio_get_runtime_bclk_ratio(substream);
	int i;

	if (!rtd->dai_link->no_pcm && !ma->is_aop) {
		struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];

		apple_mca_set_stream_constrained(cpu_dai, substream->stream, false);
		if (substream->stream == SNDRV_PCM_STREAM_PLAYBACK) {
			WRITE_ONCE(props->fe_constrained, false);
			WRITE_ONCE(props->fe_owner_tgid, 0);
		}
	}

	if (bclk_ratio) {
		for_each_rtd_codec_dais(rtd, i, dai)
			snd_soc_dai_set_sysclk(dai, 0, 0, SND_SOC_CLOCK_IN);

		snd_soc_dai_set_sysclk(cpu_dai, 0, 0, SND_SOC_CLOCK_OUT);
	}
}

static int macaudio_be_hw_free(struct snd_pcm_substream *substream)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	struct snd_soc_dai *dai;
	int i;

	if (props->is_speakers && substream->stream == SNDRV_PCM_STREAM_PLAYBACK) {
		/*
		 * Clear the DAI rates, so the next open can change the sample rate.
		 * This won't happen automatically if the sense PCM is open.
		 */
		for_each_rtd_dais(rtd, i, dai) {
			dai->symmetric_rate = 0;
		}

		/* Notify userspace that the speakers are closed */
		ma->speaker_sample_rate = 0;
		if (ma->speaker_sample_rate_kctl)
			snd_ctl_notify(ma->card.snd_card,
				       SNDRV_CTL_EVENT_MASK_VALUE,
				       &ma->speaker_sample_rate_kctl->id);
	}

	return 0;
}

static int macaudio_be_trigger(struct snd_pcm_substream *substream, int cmd)
{
	struct snd_soc_pcm_runtime *rtd = snd_soc_substream_to_rtd(substream);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];

	if (props->is_speakers && substream->stream == SNDRV_PCM_STREAM_PLAYBACK) {
		if (READ_ONCE(ma->safety_mode) == SAFETY_LEASE) {
			struct snd_soc_dpcm *dpcm;

			switch (cmd) {
			case SNDRV_PCM_TRIGGER_START:
			case SNDRV_PCM_TRIGGER_RESUME:
			case SNDRV_PCM_TRIGGER_PAUSE_RELEASE: {
				pid_t owner = apple_speaker_safety_owner(ma->lease);

				if (READ_ONCE(ma->lease_muted) ||
				    !apple_speaker_safety_is_active(ma->lease))
					return -EPIPE;
				for_each_dpcm_fe(rtd, SNDRV_PCM_STREAM_PLAYBACK, dpcm) {
					struct macaudio_link_props *fe_props =
						&ma->link_props[dpcm->fe->dai_link->id];
					struct snd_pcm_substream *fe_sub =
						dpcm->fe->pcm ?
						dpcm->fe->pcm->streams[SNDRV_PCM_STREAM_PLAYBACK].substream :
						NULL;

					if (!READ_ONCE(fe_props->fe_constrained) ||
					    !owner || READ_ONCE(fe_props->fe_owner_tgid) != owner)
						return -EPERM;
					if (fe_sub && fe_sub->runtime)
						apple_speaker_safety_enforce_sw_params(fe_sub->runtime);
				}
				return 0;
			}
			case SNDRV_PCM_TRIGGER_SUSPEND:
			case SNDRV_PCM_TRIGGER_PAUSE_PUSH:
			case SNDRV_PCM_TRIGGER_STOP:
				return 0;
			default:
				return -EINVAL;
			}
		}

		switch (cmd) {
		case SNDRV_PCM_TRIGGER_START:
		case SNDRV_PCM_TRIGGER_RESUME:
		case SNDRV_PCM_TRIGGER_PAUSE_RELEASE:
			ma->bes_active |= BIT(rtd->dai_link->id);
			break;
		case SNDRV_PCM_TRIGGER_SUSPEND:
		case SNDRV_PCM_TRIGGER_PAUSE_PUSH:
		case SNDRV_PCM_TRIGGER_STOP:
			ma->bes_active &= ~BIT(rtd->dai_link->id);
			break;
		default:
			return -EINVAL;
		}

		schedule_work(&ma->lock_update_work);
	}

	return 0;
}

static const struct snd_soc_ops macaudio_fe_ops = {
	.startup	= macaudio_fe_startup,
	.shutdown	= macaudio_dpcm_shutdown,
	.hw_params	= macaudio_fe_hw_params,
};

static const struct snd_soc_ops macaudio_be_ops = {
	.startup	= macaudio_be_startup,
	.hw_free	= macaudio_be_hw_free,
	.shutdown	= macaudio_dpcm_shutdown,
	.hw_params	= macaudio_dpcm_hw_params,
	.trigger	= macaudio_be_trigger,
};

static int macaudio_be_assign_tdm(struct snd_soc_pcm_runtime *rtd)
{
	struct snd_soc_card *card = rtd->card;
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	struct snd_soc_dai *dai;
	unsigned int mask;
	int nslots, ret, i;

	if (!props->tdm_mask)
		return 0;

	mask = props->tdm_mask;
	nslots = __fls(mask) + 1;

	if (rtd->dai_link->num_codecs == 1) {
		struct snd_soc_dai *codec_dai = snd_soc_rtd_to_codec(rtd, 0);

		/* A TDM jack codec receives the playback slots */
		if (props->is_headphones && ma->mca && ma->mca->codec_rx_tdm)
			return snd_soc_dai_set_tdm_slot(codec_dai, 0,
							mask, nslots, MACAUDIO_SLOTWIDTH);

		ret = snd_soc_dai_set_tdm_slot(codec_dai, mask,
					       0, nslots, MACAUDIO_SLOTWIDTH);

		/*
		 * Headphones get a pass on -ENOTSUPP (see the comment
		 * around bclk_ratio value for primary FE).
		 */
		if (ret == -ENOTSUPP && props->is_headphones)
			return 0;

		if (!ret && props->is_speakers) {
			int slot = __ffs(mask);

			if (slot < ARRAY_SIZE(ma->speaker_slot_names))
				ma->speaker_slot_names[slot] =
					codec_dai->component->name_prefix ?: "Speaker";
		}

		return ret;
	}

	for_each_rtd_codec_dais(rtd, i, dai) {
		int slot = __ffs(mask);

		mask &= ~(1 << slot);
		ret = snd_soc_dai_set_tdm_slot(dai, 1 << slot, 0, nslots,
					       MACAUDIO_SLOTWIDTH);
		if (ret)
			return ret;

		if (props->is_speakers && slot < ARRAY_SIZE(ma->speaker_slot_names))
			ma->speaker_slot_names[slot] =
				dai->component->name_prefix ?: "Speaker";

		if (props->codecs[i].idle_mode) {
			ret = snd_soc_dai_set_tdm_idle(dai, props->codecs[i].idle_mask,
						       0, props->codecs[i].idle_mode, 0);
		}
	}

	return 0;
}

static int macaudio_be_init(struct snd_soc_pcm_runtime *rtd)
{
	struct snd_soc_card *card = rtd->card;
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	struct snd_soc_dai *dai;
	int i, ret;

	ret = macaudio_be_assign_tdm(rtd);
	if (ret < 0)
		return ret;

	if (props->is_headphones) {
		for_each_rtd_codec_dais(rtd, i, dai)
			snd_soc_component_set_jack(dai->component, &ma->jack, NULL);
	}

	return 0;
}

static void macaudio_be_exit(struct snd_soc_pcm_runtime *rtd)
{
	struct snd_soc_card *card = rtd->card;
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	struct snd_soc_dai *dai;
	int i;

	if (props->is_headphones) {
		for_each_rtd_codec_dais(rtd, i, dai)
			snd_soc_component_set_jack(dai->component, NULL, NULL);
	}
}

static int macaudio_fe_init(struct snd_soc_pcm_runtime *rtd)
{
	struct snd_soc_card *card = rtd->card;
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	int nslots = props->bclk_ratio / MACAUDIO_SLOTWIDTH;

	if (props->tdm_slots) {
		unsigned int mask = GENMASK(props->tdm_slots - 1, 0);
		int ret;

		/*
		 * The frame is fixed. Set it here so that a capture-only link
		 * (the sense, which hw_params gives no bit clock ratio) can be
		 * configured before playback has run.
		 */
		ret = snd_soc_dai_set_bclk_ratio(snd_soc_rtd_to_cpu(rtd, 0), ma->mca->bclk_ratio);
		if (ret)
			return ret;
		/* Claim only this link's directions: links may share a DAI */
		return snd_soc_dai_set_tdm_slot(snd_soc_rtd_to_cpu(rtd, 0),
						rtd->dai_link->capture_only ? 0 : mask,
						rtd->dai_link->playback_only ? 0 : mask,
						props->tdm_slots, props->tdm_slot_width);
	}

	if (props->is_sense)
		return snd_soc_dai_set_tdm_slot(snd_soc_rtd_to_cpu(rtd, 0), 0, 0xffff, 16, 16);

	return snd_soc_dai_set_tdm_slot(snd_soc_rtd_to_cpu(rtd, 0), (1 << nslots) - 1,
					(1 << nslots) - 1, nslots, MACAUDIO_SLOTWIDTH);
}

static struct snd_soc_jack_pin macaudio_jack_pins[] = {
	{
		.pin = "Headphone",
		.mask = SND_JACK_HEADPHONE,
	},
	{
		.pin = "Headset Mic",
		.mask = SND_JACK_MICROPHONE,
	},
};

static int macaudio_aop_link_init(struct snd_soc_pcm_runtime *rtd)
{
	struct snd_soc_card *card = rtd->card;
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	struct snd_soc_dai *dai;
	int i, ret;

	if (props->is_speakers)
		WRITE_ONCE(ma->aop_cpu_dai, snd_soc_rtd_to_cpu(rtd, 0));

	ret = macaudio_be_assign_tdm(rtd);
	if (ret < 0)
		return ret;

	if (props->is_speakers && ma->cfg->amp == AMP_SN012776) {
		for_each_rtd_codec_dais(rtd, i, dai) {
			ret = snd_soc_component_update_bits(
				dai->component, TAS2764_TDM_CFG0,
				TAS2764_TDM_CFG0_CLASSD_SYNC,
				TAS2764_TDM_CFG0_CLASSD_SYNC);
			if (ret < 0)
				return ret;
		}
	}

	return 0;
}

static void macaudio_aop_link_exit(struct snd_soc_pcm_runtime *rtd)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];

	if (props->is_speakers)
		WRITE_ONCE(ma->aop_cpu_dai, NULL);
}

static int macaudio_probe(struct snd_soc_card *card)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	int ret;

	dev_dbg(card->dev, "%s!\n", __func__);

	if (!ma->has_headphones)
		return 0;

	ret = snd_soc_card_jack_new_pins(card, "Headphone Jack",
			SND_JACK_HEADSET | SND_JACK_HEADPHONE,
			&ma->jack, macaudio_jack_pins,
			ARRAY_SIZE(macaudio_jack_pins));
	if (ret < 0) {
		dev_err(card->dev, "jack creation failed: %d\n", ret);
		return ret;
	}

	return ret;
}

static int macaudio_add_backend_dai_route(struct snd_soc_card *card, struct snd_soc_dai *dai,
					  bool is_speakers)
{
	struct snd_soc_dapm_route routes[2];
	struct snd_soc_dapm_route *r;
	int nroutes = 0;
	int ret;

	memset(routes, 0, sizeof(routes));

	dev_dbg(card->dev, "adding routes for '%s'\n", dai->name);

	r = &routes[nroutes++];
	if (is_speakers)
		r->source = "Speaker Playback";
	else
		r->source = "Headphone Playback";
	r->sink = dai->stream[SNDRV_PCM_STREAM_PLAYBACK].widget->name;

	/* If headphone jack, add capture path */
	if (!is_speakers) {
		r = &routes[nroutes++];
		r->source = dai->stream[SNDRV_PCM_STREAM_CAPTURE].widget->name;
		r->sink = "Headset Capture";
	}

	/* If speakers, add sense capture path */
	if (is_speakers) {
		r = &routes[nroutes++];
		r->source = dai->stream[SNDRV_PCM_STREAM_CAPTURE].widget->name;
		r->sink = "Speaker Sense Capture";
	}

	ret = snd_soc_dapm_add_routes(card->dapm, routes, nroutes);
	if (ret)
		dev_err(card->dev, "failed adding dynamic DAPM routes for %s\n",
			dai->name);
	return ret;
}

static int macaudio_add_pin_routes(struct snd_soc_card *card, struct snd_soc_component *component,
				   bool is_speakers)
{
	struct snd_soc_dapm_route routes[2];
	struct snd_soc_dapm_route *r;
	int nroutes = 0;
	char buf[32];
	int ret;

	memset(routes, 0, sizeof(routes));

	/* Connect the far ends of CODECs to pins */
	if (is_speakers) {
		r = &routes[nroutes++];
		r->source = "OUT";
		if (component->name_prefix) {
			snprintf(buf, sizeof(buf) - 1, "%s OUT", component->name_prefix);
			r->source = buf;
		}
		r->sink = "Speaker";
	} else {
		r = &routes[nroutes++];
		r->source = "Jack HP";
		r->sink = "Headphone";
		r = &routes[nroutes++];
		r->source = "Headset Mic";
		r->sink = "Jack HS";
	}

	ret = snd_soc_dapm_add_routes(card->dapm, routes, nroutes);
	if (ret)
		dev_err(card->dev, "failed adding dynamic DAPM routes for %s\n",
			component->name);
	return ret;
}

static int macaudio_late_probe(struct snd_soc_card *card)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	struct snd_soc_pcm_runtime *rtd;
	struct snd_soc_dai *dai;
	int ret, i;

	/* Add the dynamic DAPM routes */
	for_each_card_rtds(card, rtd) {
		struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];

		if (ma->is_aop) {
			if (props->is_speakers && ma->cfg->amp != AMP_NONE) {
				for_each_rtd_codec_dais(rtd, i, dai) {
					ret = macaudio_add_pin_routes(card, dai->component, true);
					if (ret)
						return ret;
				}
			}
			continue;
		}

		if (!rtd->dai_link->no_pcm)
			continue;

		for_each_rtd_cpu_dais(rtd, i, dai) {
			ret = macaudio_add_backend_dai_route(card, dai, props->is_speakers);

			if (ret)
				return ret;
		}

		for_each_rtd_codec_dais(rtd, i, dai) {
			ret = macaudio_add_pin_routes(card, dai->component,
						      props->is_speakers);

			if (ret)
				return ret;
		}
	}

	if (ma->has_speakers) {
		if (ma->cfg->amp == AMP_NONE) {
			strscpy(ma->speaker_chmap,
				ma->cfg->stereo ? "Left Woofer,Right Woofer" : "Woofer",
				sizeof(ma->speaker_chmap));
		} else {
			int max_slot = -1;
			size_t pos = 0;

			for (i = 0; i < ARRAY_SIZE(ma->speaker_slot_names); i++)
				if (ma->speaker_slot_names[i])
					max_slot = i;
			ma->speaker_chmap[0] = '\0';
			for (i = 0; i <= max_slot; i++) {
				const char *lbl = ma->speaker_slot_names[i] ?: "Unused";

				pos += scnprintf(ma->speaker_chmap + pos,
						 sizeof(ma->speaker_chmap) - pos,
						 "%s%s", i ? "," : "", lbl);
			}
		}
	}

	if (ma->has_speakers && !ma->is_aop)
		ma->speaker_sample_rate_kctl = snd_soc_card_get_kcontrol(card,
									 "Speaker Sample Rate");
	if (ma->has_safety || ma->cfg->lease_only) {
		ma->speaker_lock_kctl = snd_soc_card_get_kcontrol(card,
								  "Speaker Volume Unlock");
		ma->speaker_fault_kctl = snd_soc_card_get_kcontrol(card,
								   "Speaker Protection Fault");
	}
	if (ma->has_safety && !ma->cfg->lease_only) {
		mutex_lock(&ma->volume_lock_mutex);
		macaudio_vlimit_unlock(ma, false);
		mutex_unlock(&ma->volume_lock_mutex);
	}

	/*
	 * Note: lease_only lock + initial mute + shared SDZ cutoff happen at the
	 * end of macaudio_fixup_controls() (which ASoC runs AFTER late_probe and
	 * BEFORE snd_card_register), so fixup_controls can still program live
	 * codec registers (HPF, OCE, amp gain) while SDZ is held high during probe.
	 */
	return 0;
}

#define CHECK(call, pattern, value, min)                                       \
	{                                                                      \
		int ret = call(card, pattern, value);                          \
		int err = (ret >= 0 && ret < min) ? -ERANGE : ret;             \
		if (err < 0) {                                                 \
			dev_err(card->dev, "%s on '%s': %d\n", #call, pattern, \
				ret);                                          \
			if (please_blow_up_my_speakers < 2)                    \
				return err;                                    \
		} else {                                                       \
			dev_dbg(card->dev, "%s on '%s': %d hits\n", #call,     \
				pattern, ret);                                 \
		}                                                              \
	}

#define CHECK_CONCAT(call, suffix, value) \
	{ \
		snprintf(buf, sizeof(buf), "%s%s", prefix, suffix); \
		CHECK(call, buf, value, 1); \
	}

static int macaudio_set_speaker(struct snd_soc_card *card, const char *prefix, bool tweeter)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	char buf[256];

	if (!ma->has_speakers || ma->cfg->amp == AMP_NONE)
		return 0;

	switch (ma->cfg->amp) {
	case AMP_TAS5770:
		if (ma->cfg->stereo) {
			CHECK_CONCAT(snd_soc_set_enum_kctl, "ASI1 Sel", "Left");
			CHECK_CONCAT(snd_soc_deactivate_kctl, "ASI1 Sel", 0);
		}

		CHECK_CONCAT(snd_soc_limit_volume, "Amp Gain Volume", ma->cfg->amp_gain);
		break;
	case AMP_SN012776:
		if (ma->cfg->stereo || ma->mca) {
			CHECK_CONCAT(snd_soc_set_enum_kctl, "ASI1 Sel", "Left");
			CHECK_CONCAT(snd_soc_deactivate_kctl, "ASI1 Sel", 0);
		}

		CHECK_CONCAT(snd_soc_limit_volume, "Amp Gain Volume", ma->cfg->amp_gain);
		CHECK_CONCAT(snd_soc_set_enum_kctl, "HPF Corner Frequency",
			     tweeter ? "800 Hz" : "2 Hz");

		if (please_blow_up_my_speakers < 2)
			CHECK_CONCAT(snd_soc_deactivate_kctl, "HPF Corner Frequency", 0);

		CHECK_CONCAT(snd_soc_set_enum_kctl, "OCE Handling", "Retry");
		CHECK_CONCAT(snd_soc_deactivate_kctl, "OCE Handling", 0);
		break;
	case AMP_SSM3515:
		/* TODO: check */
		CHECK_CONCAT(snd_soc_set_enum_kctl, "DAC Analog Gain Select", "8.4 V Span");

		if (please_blow_up_my_speakers < 2)
			CHECK_CONCAT(snd_soc_deactivate_kctl, "DAC Analog Gain Select", 0);

		/* TODO: HPF, needs new call to set */
		break;
	default:
		return -EINVAL;
	}

	return 0;
}

static int macaudio_fixup_controls(struct snd_soc_card *card)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	const char *p;

	/* Set the card ID early to avoid races with udev */
	p = strrchr(card->name, ' ');
	if (p) {
		snprintf(card->snd_card->id, sizeof(card->snd_card->id),
			 "Apple%s", p + 1);
	}

	if (ma->has_speakers && ma->cfg->amp != AMP_NONE) {
		/*
		 * This needs some care to avoid matches against cs42l84's
		 * "Jack HPF Corner Frequency".
		 */
		switch (ma->cfg->speakers) {
		case SPKR_NONE:
			WARN_ON(please_blow_up_my_speakers < 2);
			return please_blow_up_my_speakers >= 2 ? 0 : -EINVAL;
		case SPKR_1W:
			/* only 1W stereo system (J313) is uses cs42l83 */
			if (ma->cfg->stereo) {
				CHECK(macaudio_set_speaker, "* ", false, 0);
			} else {
				CHECK(macaudio_set_speaker, "", false, 0);
			}
			break;
		case SPKR_2W:
			CHECK(macaudio_set_speaker, "* Front ", false, 0);
			CHECK(macaudio_set_speaker, "* Rear ", false, 0);
			break;
		case SPKR_1W1T:
			CHECK(macaudio_set_speaker, "* Tweeter ", true, 0);
			CHECK(macaudio_set_speaker, "* Woofer ", false, 0);
			break;
		case SPKR_2W1T:
			CHECK(macaudio_set_speaker, "* Tweeter ", true, 0);
			CHECK(macaudio_set_speaker, "* Woofer 1 ", false, 0);
			CHECK(macaudio_set_speaker, "* Woofer 2 ", false, 0);
			break;
		}
	}

	if (ma->cfg->lease_only) {
		int ret;

		WRITE_ONCE(ma->safety_mode, SAFETY_LEASE);
		macaudio_lock_speaker_kctls(ma, true);
		/* Mute hardware and drop shared SDZ line before snd_card_register(). */
		ret = macaudio_lease_set_mute(ma, true);
		if (ret < 0)
			return ret;
	}

	return 0;
}

static const char * const macaudio_spk_mux_texts[] = {
	"Primary",
	"Secondary"
};

SOC_ENUM_SINGLE_VIRT_DECL(macaudio_spk_mux_enum, macaudio_spk_mux_texts);

static const struct snd_kcontrol_new macaudio_spk_mux =
	SOC_DAPM_ENUM("Speaker Playback Mux", macaudio_spk_mux_enum);

static const char * const macaudio_hp_mux_texts[] = {
	"Primary",
	"Secondary"
};

SOC_ENUM_SINGLE_VIRT_DECL(macaudio_hp_mux_enum, macaudio_hp_mux_texts);

static const struct snd_kcontrol_new macaudio_hp_mux =
	SOC_DAPM_ENUM("Headphones Playback Mux", macaudio_hp_mux_enum);

static const struct snd_soc_dapm_widget macaudio_aop_widgets[] = {
	SND_SOC_DAPM_SPK("Speaker", NULL),
};

static const struct snd_soc_dapm_widget macaudio_snd_widgets[] = {
	SND_SOC_DAPM_SPK("Speaker", NULL),
	SND_SOC_DAPM_SPK("Speaker (Static)", NULL),
	SND_SOC_DAPM_HP("Headphone", NULL),
	SND_SOC_DAPM_MIC("Headset Mic", NULL),

	SND_SOC_DAPM_MUX("Speaker Playback Mux", SND_SOC_NOPM, 0, 0, &macaudio_spk_mux),
	SND_SOC_DAPM_MUX("Headphone Playback Mux", SND_SOC_NOPM, 0, 0, &macaudio_hp_mux),

	SND_SOC_DAPM_AIF_OUT("Speaker Playback", NULL, 0, SND_SOC_NOPM, 0, 0),
	SND_SOC_DAPM_AIF_OUT("Headphone Playback", NULL, 0, SND_SOC_NOPM, 0, 0),

	SND_SOC_DAPM_AIF_IN("Headset Capture", NULL, 0, SND_SOC_NOPM, 0, 0),
	SND_SOC_DAPM_AIF_IN("Speaker Sense Capture", NULL, 0, SND_SOC_NOPM, 0, 0),
};

static int macaudio_sss_info(struct snd_kcontrol *kcontrol, struct snd_ctl_elem_info *uinfo)
{
	uinfo->type = SNDRV_CTL_ELEM_TYPE_INTEGER;
	uinfo->count = 1;
	uinfo->value.integer.min = 0;
	uinfo->value.integer.max = 192000;

	return 0;
}

static int macaudio_sss_get(struct snd_kcontrol *kcontrol, struct snd_ctl_elem_value *uvalue)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	/*
	 * TODO: Check if any locking is in order here. I would
	 * assume there is some ALSA-level lock, but DAPM implementations
	 * of kcontrol ops do explicit locking, so look into it.
	 */
	uvalue->value.integer.value[0] = ma->speaker_sample_rate;

	return 0;
}

static int macaudio_slk_info(struct snd_kcontrol *kcontrol, struct snd_ctl_elem_info *uinfo)
{
	uinfo->type = SNDRV_CTL_ELEM_TYPE_INTEGER;
	uinfo->count = 1;
	uinfo->value.integer.min = INT_MIN;
	uinfo->value.integer.max = INT_MAX;

	return 0;
}

static int macaudio_slk_put(struct snd_kcontrol *kcontrol, struct snd_ctl_elem_value *uvalue)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	s32 val = (s32)uvalue->value.integer.value[0];

	if (!ma->speaker_lock_owner || !capable(CAP_SYS_RAWIO))
		return -EPERM;

	/* Strict 50 ms hard-IRQ watchdog mode (beatdropd, zero UAPI changes) */
	if (val == SPEAKER_MAGIC_STRICT) {
		if (!READ_ONCE(ma->lease))
			return -EAGAIN;
		if (READ_ONCE(ma->safety_mode) != SAFETY_LEASE) {
			mutex_lock(&ma->volume_lock_mutex);
			cancel_delayed_work(&ma->lock_timeout_work);
			WRITE_ONCE(ma->safety_mode, SAFETY_LEASE);
			macaudio_lock_speaker_kctls(ma, true);
			mutex_unlock(&ma->volume_lock_mutex);
			if (!ma->is_aop)
				macaudio_stop_speaker_fes(ma);
		}
		return apple_speaker_safety_ping(ma->lease);
	}

	/* Explicit synchronous mute while holding strict safety lock */
	if (val == 0 && READ_ONCE(ma->safety_mode) == SAFETY_LEASE)
		return apple_speaker_safety_mute_sync(ma->lease, 0, false);

	/* Legacy 250 ms speakersafetyd mode (MCA boards only) */
	if (val != SPEAKER_MAGIC_VALUE ||
	    ma->cfg->lease_only ||
	    READ_ONCE(ma->safety_mode) == SAFETY_LEASE)
		return -EINVAL;

	/* Serves as a notification that the lock was lost at some point */
	if (ma->speaker_volume_was_locked) {
		ma->speaker_volume_was_locked = false;
		return -ETIMEDOUT;
	}

	mutex_lock(&ma->volume_lock_mutex);

	cancel_delayed_work(&ma->lock_timeout_work);

	ma->speaker_lock_remain = ms_to_ktime(SPEAKER_LOCK_TIMEOUT);
	ma->speaker_lock_timeout = ktime_add(ktime_get(), ma->speaker_lock_remain);
	macaudio_vlimit_update(ma);

	if (ma->speaker_lock_timeout_enabled) {
		dev_dbg(ma->card.dev, "Volume limit timeout ping: %ld us left\n",
			(long)ktime_to_us(ma->speaker_lock_remain));
		schedule_delayed_work(&ma->lock_timeout_work, usecs_to_jiffies(ktime_to_us(ma->speaker_lock_remain)));
	}

	mutex_unlock(&ma->volume_lock_mutex);

	return 0;
}

static int macaudio_slk_get(struct snd_kcontrol *kcontrol, struct snd_ctl_elem_value *uvalue)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	if (READ_ONCE(ma->safety_mode) == SAFETY_LEASE)
		uvalue->value.integer.value[0] = apple_speaker_safety_is_active(ma->lease) ? 1 : 0;
	else
		uvalue->value.integer.value[0] = ma->speaker_volume_unlocked ? 1 : 0;

	return 0;
}

static int macaudio_slk_lock(struct snd_kcontrol *kcontrol, struct snd_ctl_file *owner)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	if (!capable(CAP_SYS_RAWIO))
		return -EPERM;

	mutex_lock(&ma->volume_lock_mutex);
	ma->speaker_lock_owner = owner;
	apple_speaker_safety_set_owner(ma->lease, task_tgid_nr(current));
	if (!ma->cfg->lease_only) {
		macaudio_vlimit_update(ma);
		/*
		 * Reset the unintended lock flag when the control is first locked.
		 * At this point the state is locked and cannot be unlocked until
		 * userspace writes to this control, so this cannot spuriously become
		 * true again until that point.
		 */
		ma->speaker_volume_was_locked = false;
	}
	mutex_unlock(&ma->volume_lock_mutex);

	return 0;
}

static void macaudio_slk_unlock(struct snd_kcontrol *kcontrol)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	bool was_strict = (READ_ONCE(ma->safety_mode) == SAFETY_LEASE);

	if (was_strict) {
		apple_speaker_safety_mute_sync(ma->lease,
					       APPLE_SPKR_FAULT_RELEASED, true);
		mutex_lock(&ma->volume_lock_mutex);
		ma->speaker_lock_owner = NULL;
		/*
		 * Fail-closed: never downgrade from SAFETY_LEASE back to
		 * unprotected SAFETY_LEGACY on daemon exit or crash. Keep
		 * speaker kctls locked and hardware muted until a privileged
		 * safety daemon re-acquires the lease.
		 */
		mutex_unlock(&ma->volume_lock_mutex);
		return;
	}

	mutex_lock(&ma->volume_lock_mutex);
	apple_speaker_safety_set_owner(ma->lease, 0);
	ma->speaker_lock_owner = NULL;
	ma->speaker_lock_timeout = 0;
	macaudio_vlimit_update(ma);
	mutex_unlock(&ma->volume_lock_mutex);
}

static int macaudio_fault_info(struct snd_kcontrol *kcontrol, struct snd_ctl_elem_info *uinfo)
{
	uinfo->type = SNDRV_CTL_ELEM_TYPE_INTEGER;
	uinfo->count = 1;
	uinfo->value.integer.min = 0;
	uinfo->value.integer.max = INT_MAX;
	return 0;
}

static int macaudio_fault_get(struct snd_kcontrol *kcontrol, struct snd_ctl_elem_value *uvalue)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	uvalue->value.integer.value[0] = apple_speaker_safety_faults(ma->lease);
	return 0;
}

/*
 * Speaker limit controls go last. We only drop the unlock + fault controls,
 * leaving sample rate, since that can be useful for safety bring-up before
 * the kernel-side caps are ready.
 */
static int macaudio_chmap_info(struct snd_kcontrol *kcontrol,
			       struct snd_ctl_elem_info *uinfo)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	uinfo->type = SNDRV_CTL_ELEM_TYPE_BYTES;
	uinfo->count = sizeof(ma->speaker_chmap);
	return 0;
}

static int macaudio_chmap_get(struct snd_kcontrol *kcontrol,
			      struct snd_ctl_elem_value *uvalue)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	memcpy(uvalue->value.bytes.data, ma->speaker_chmap,
	       sizeof(ma->speaker_chmap));
	return 0;
}

/*
 * Speaker limit controls go last. We only drop the unlock + fault controls,
 * leaving channel map and sample rate, since those can be useful for safety
 * bring-up before the kernel-side caps are ready.
 */
#define MACAUDIO_NUM_SPEAKER_LIMIT_CONTROLS 2
/*
 * If there are no speakers configured at all, we can drop all four speaker
 * status/safety controls.
 */
#define MACAUDIO_NUM_SPEAKER_CONTROLS 4

static const struct snd_kcontrol_new macaudio_aop_controls[] = {
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ,
		.name = "Speaker Channel Map",
		.info = macaudio_chmap_info, .get = macaudio_chmap_get,
	},
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ |
			SNDRV_CTL_ELEM_ACCESS_WRITE |
			SNDRV_CTL_ELEM_ACCESS_VOLATILE,
		.name = "Speaker Volume Unlock",
		.info = macaudio_slk_info,
		.put = macaudio_slk_put, .get = macaudio_slk_get,
		.lock = macaudio_slk_lock, .unlock = macaudio_slk_unlock,
	},
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ |
			SNDRV_CTL_ELEM_ACCESS_VOLATILE,
		.name = "Speaker Protection Fault",
		.info = macaudio_fault_info, .get = macaudio_fault_get,
	},
};

static const struct snd_kcontrol_new macaudio_controls[] = {
	SOC_DAPM_PIN_SWITCH("Speaker"),
	SOC_DAPM_PIN_SWITCH("Headphone"),
	SOC_DAPM_PIN_SWITCH("Headset Mic"),
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ,
		.name = "Speaker Channel Map",
		.info = macaudio_chmap_info, .get = macaudio_chmap_get,
	},
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ |
			SNDRV_CTL_ELEM_ACCESS_VOLATILE,
		.name = "Speaker Sample Rate",
		.info = macaudio_sss_info, .get = macaudio_sss_get,
	},
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ |
			SNDRV_CTL_ELEM_ACCESS_WRITE |
			SNDRV_CTL_ELEM_ACCESS_VOLATILE,
		.name = "Speaker Volume Unlock",
		.info = macaudio_slk_info,
		.put = macaudio_slk_put, .get = macaudio_slk_get,
		.lock = macaudio_slk_lock, .unlock = macaudio_slk_unlock,
	},
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ |
			SNDRV_CTL_ELEM_ACCESS_VOLATILE,
		.name = "Speaker Protection Fault",
		.info = macaudio_fault_info, .get = macaudio_fault_get,
	},
};

static const struct snd_soc_dapm_route macaudio_dapm_routes[] = {
	/* Playback paths */
	{ "Speaker Playback Mux", "Primary", "PCM0 TX" },
	{ "Speaker Playback Mux", "Secondary", "PCM1 TX" },
	{ "Speaker Playback", NULL, "Speaker Playback Mux"},

	{ "Headphone Playback Mux", "Primary", "PCM0 TX" },
	{ "Headphone Playback Mux", "Secondary", "PCM1 TX" },
	{ "Headphone Playback", NULL, "Headphone Playback Mux"},
	/*
	 * Additional paths (to specific I2S ports) are added dynamically.
	 */

	/* Capture paths */
	{ "PCM0 RX", NULL, "Headset Capture" },

	/* Sense paths */
	{ "PCM2 RX", NULL, "Speaker Sense Capture" },
};

static const struct snd_soc_dapm_route macaudio_t8132_dapm_routes[] = {
	{ "Speaker Playback Mux", "Primary", "PCM2 TX" },
	{ "Speaker Playback Mux", "Secondary", "PCM0 TX" },
	{ "Speaker Playback", NULL, "Speaker Playback Mux"},

	{ "Headphone Playback Mux", "Primary", "PCM2 TX" },
	{ "Headphone Playback Mux", "Secondary", "PCM0 TX" },
	{ "Headphone Playback", NULL, "Headphone Playback Mux"},

	/* Sense rides on the speaker cluster; there is no headset capture yet */
	{ "PCM0 RX", NULL, "Speaker Sense Capture" },
};

static const struct macaudio_mca_layout macaudio_t8132_layout = {
	.fe = {
		{ .cpu = "mca-pcm-2", .slots = 2, .slot_width = 32 },
		{ .cpu = "mca-pcm-0", .slots = 4, .slot_width = 32, .speakers = true },
		/* 8 x 16 bits: V and I of up to four amps */
		{ .cpu = "mca-pcm-0", .slots = 8, .slot_width = 16, .speakers = true },
	},
	.bclk_ratio = 250,
	.rate = 48000,
	.formats = SNDRV_PCM_FMTBIT_S24_LE,
	/* the amps launch sense data on the falling edge (macOS TDM_CFG4) */
	.speaker_inv = SND_SOC_DAIFMT_NB_IF,
	.codec_rx_tdm = true,
	.routes = macaudio_t8132_dapm_routes,
	.num_routes = ARRAY_SIZE(macaudio_t8132_dapm_routes),
};

static const struct macaudio_mca_layout macaudio_t8132_6amp_layout = {
	.fe = {
		{ .cpu = "mca-pcm-2", .slots = 2, .slot_width = 32 },
		{ .cpu = "mca-pcm-0", .slots = 6, .slot_width = 32, .speakers = true },
		/* 12 x 16 bits: V and I of six amps */
		{ .cpu = "mca-pcm-0", .slots = 12, .slot_width = 16, .speakers = true },
	},
	.bclk_ratio = 250,
	.rate = 48000,
	.formats = SNDRV_PCM_FMTBIT_S24_LE,
	/* the amps launch sense data on the falling edge (macOS TDM_CFG4) */
	.speaker_inv = SND_SOC_DAIFMT_NB_IF,
	.codec_rx_tdm = true,
	.routes = macaudio_t8132_dapm_routes,
	.num_routes = ARRAY_SIZE(macaudio_t8132_dapm_routes),
};

/*	enable	amp		speakers	stereo	gain	safe_vol	lease_only */
struct macaudio_platform_cfg macaudio_j180_cfg = {
	false,	AMP_SN012776,	SPKR_1W1T,	false,	10,	-20,		true,
};
struct macaudio_platform_cfg macaudio_j274_cfg = {
	true,	AMP_TAS5770,	SPKR_1W,	false,	20,	-20,		true,
};

struct macaudio_platform_cfg macaudio_j293_cfg = {
	true,	AMP_TAS5770,	SPKR_2W,	true,	15,	-20,		true,
};

struct macaudio_platform_cfg macaudio_j313_cfg = {
	true,	AMP_TAS5770,	SPKR_1W,	true,	10,	-20,		true,
};

struct macaudio_platform_cfg macaudio_j314_cfg = {
	true,	AMP_SN012776,	SPKR_2W1T,	true,	15,	-20,		true,
};

struct macaudio_platform_cfg macaudio_j316_cfg = {
	true,	AMP_SN012776,	SPKR_2W1T,	true,	15,	-20,		true,
};

struct macaudio_platform_cfg macaudio_j37x_j47x_cfg = {
	true,	AMP_SN012776,	SPKR_1W,	false,	20,	-20,		true,
};

struct macaudio_platform_cfg macaudio_j413_cfg = {
	true,	AMP_SN012776,	SPKR_1W1T,	true,	15,	-20,		true,
};

static const struct macaudio_platform_cfg macaudio_j713_cfg = {
	.enable_speakers = true,
	.amp = AMP_SN012776,
	.speakers = SPKR_1W1T,
	.stereo = true,
	.amp_gain = 15,
	.safe_vol = -20,
	.lease_only = true,
	.mca_layout = &macaudio_t8132_layout,
};

static const struct macaudio_platform_cfg macaudio_j604_cfg = {
	.enable_speakers = true,
	.amp = AMP_SN012776,
	.speakers = SPKR_2W1T,
	.stereo = true,
	.amp_gain = 8,
	.safe_vol = -20,
	.lease_only = true,
	.mca_layout = &macaudio_t8132_6amp_layout,
};

static const struct macaudio_platform_cfg macaudio_j773g_cfg = {
	.enable_speakers = true,
	.amp = AMP_SN012776,
	.speakers = SPKR_1W,
	.stereo = false,
	.amp_gain = 0,
	.safe_vol = -20,
	.lease_only = true,
	.mca_layout = &macaudio_t8132_layout,
};

static const struct macaudio_platform_cfg macaudio_j616_cfg = {
	.enable_speakers = true,
	.amp = AMP_SN012776,
	.speakers = SPKR_2W1T,
	.stereo = true,
	.amp_gain = 8,
	.safe_vol = -20,
	.lease_only = true,
	.is_aop = true,
};

static const struct macaudio_platform_cfg macaudio_j700_cfg = {
	.enable_speakers = true,
	.amp = AMP_NONE,
	.speakers = SPKR_1W,
	.stereo = true,
	.amp_gain = 0,
	.safe_vol = 0,
	.lease_only = true,
	.is_aop = true,
};

static const struct macaudio_platform_cfg macaudio_t8142_cfg = {
	.enable_speakers = true,
	.amp = AMP_SN012776,
	.speakers = SPKR_1W1T,
	.stereo = true,
	.amp_gain = 15,
	.safe_vol = -20,
	.lease_only = true,
	.is_aop = true,
};

struct macaudio_platform_cfg macaudio_j415_cfg = {
	true,	AMP_SN012776,	SPKR_2W1T,	true,	15,	-20,		true,
};

struct macaudio_platform_cfg macaudio_j45x_cfg = {
	false,	AMP_SSM3515,	SPKR_1W1T,	true,	9,	-20,		true, /* TODO: gain?? */
};

struct macaudio_platform_cfg macaudio_j493_cfg = {
	true,	AMP_SN012776,	SPKR_2W,	true,	15,	-20,		true,
};

struct macaudio_platform_cfg macaudio_fallback_cfg = {
	false,	AMP_NONE,	SPKR_NONE,	false,	0,	0,
};

static int macaudio_setup_enable_gpio(struct macaudio_snd_data *ma,
				      struct device *dev)
{
	struct device_node *np = dev->of_node;
	const char *prop = NULL;
	struct of_phandle_args gpio;
	struct resource res;
	int ret;

	ma->enable_gpio = devm_gpiod_get_optional(dev, "speaker-enable",
						  GPIOD_OUT_LOW);
	if (IS_ERR(ma->enable_gpio))
		return PTR_ERR(ma->enable_gpio);
	if (ma->enable_gpio) {
		prop = "speaker-enable-gpios";
	} else {
		ma->enable_gpio = devm_gpiod_get_optional(dev, "enable",
							  GPIOD_OUT_LOW);
		if (IS_ERR(ma->enable_gpio))
			return PTR_ERR(ma->enable_gpio);
		if (ma->enable_gpio)
			prop = "enable-gpios";
	}

	if (!ma->enable_gpio)
		return 0;

	if (gpiod_cansleep(ma->enable_gpio)) {
		dev_err(dev, "speaker enable GPIO must not sleep\n");
		return -EINVAL;
	}

	ma->sdz_cut = true;

	/*
	 * When AOP firmware also touches the shared SDZ line (e.g. T6041 J616),
	 * map the 4-byte apple,t8103-pinctrl pin register directly so atomic
	 * cutoffs force the physical pin low regardless of cached GPIO state.
	 */
	if (of_property_present(np, "apple,shared-aop-enable-gpio") &&
	    !of_parse_phandle_with_args(np, prop, "#gpio-cells", 0, &gpio)) {
		if (of_device_is_compatible(gpio.np, "apple,t8103-pinctrl") &&
		    gpio.args_count == 2 && !gpio.args[1]) {
			ret = of_address_to_resource(gpio.np, 0, &res);
			if (!ret && (u64)gpio.args[0] * 4 + 4 <= resource_size(&res)) {
				ma->sdz_pin = devm_ioremap(dev,
							   res.start + gpio.args[0] * 4,
							   4);
				if (!ma->sdz_pin) {
					of_node_put(gpio.np);
					return -ENOMEM;
				}
			}
		}
		of_node_put(gpio.np);
	}

	macaudio_sdz_cut_atomic(ma);
	return 0;
}

/*
 * DT compatible/ID table rules:
 *
 * 1. Machines with **identical** speaker configurations (amps, models, chassis)
 *    are allowed to declare compatibility with the first model (chronologically),
 *    and are not enumerated in this array.
 *
 * 2. Machines with identical amps and speakers (=identical speaker protection
 *    rules) but a different chassis must use different compatibles, but may share
 *    the private data structure here. They are explicitly enumerated.
 *
 * 3. Machines with different amps or speaker layouts must use separate
 *    data structures.
 *
 * 4. Machines with identical speaker layouts and amps (but possibly different
 *    speaker models/chassis) may share the data structure, since only userspace
 *    cares about that (assuming our general -20dB safe level standard holds).
 */
static const struct of_device_id macaudio_snd_device_id[]  = {
	/* Model   ID      Amp         Gain    Speakers */
	/* j180    AID19   sn012776    10      1× 1W+1T */
	{ .compatible = "apple,j180-macaudio", .data = &macaudio_j180_cfg },
	/* j274    AID6    tas5770     20      1× 1W */
	{ .compatible = "apple,j274-macaudio", .data = &macaudio_j274_cfg },
	/* j293    AID3    tas5770     15      2× 2W */
	{ .compatible = "apple,j293-macaudio", .data = &macaudio_j293_cfg },
	/* j313    AID4    tas5770     10      2× 1W */
	{ .compatible = "apple,j313-macaudio", .data = &macaudio_j313_cfg },
	/* j314    AID8    sn012776    15      2× 2W+1T */
	{ .compatible = "apple,j314-macaudio", .data = &macaudio_j314_cfg },
	/* j316    AID9    sn012776    15      2× 2W+1T */
	{ .compatible = "apple,j316-macaudio", .data = &macaudio_j316_cfg },
	/* j375    AID10   sn012776    15      1× 1W */
	{ .compatible = "apple,j375-macaudio", .data = &macaudio_j37x_j47x_cfg },
	/* j413    AID13   sn012776    15      2× 1W+1T */
	{ .compatible = "apple,j413-macaudio", .data = &macaudio_j413_cfg },
	/* j414    AID14   sn012776    15      2× 2W+1T Compat: apple,j314-macaudio */
	/* j415    AID27   sn012776    15      2× 2W+1T */
	{ .compatible = "apple,j415-macaudio", .data = &macaudio_j415_cfg },
	/* j416    AID15   sn012776    15      2× 2W+1T Compat: apple,j316-macaudio */
	/* j456    AID5    ssm3515     15      2× 1W+1T */
	{ .compatible = "apple,j456-macaudio", .data = &macaudio_j45x_cfg },
	/* j457    AID7    ssm3515     15      2× 1W+1T Compat: apple,j456-macaudio */
	/* j473    AID12   sn012776    20      1× 1W */
	{ .compatible = "apple,j473-macaudio", .data = &macaudio_j37x_j47x_cfg },
	/* j474    AID26   sn012776    20      1× 1W    Compat: apple,j473-macaudio */
	/* j475    AID25   sn012776    20      1× 1W    Compat: apple,j375-macaudio */
	/* j493    AID18   sn012776    15      2× 2W */
	{ .compatible = "apple,j493-macaudio", .data = &macaudio_j493_cfg },
	/* j504    AID24   sn012776    15      2× 2W+1T Compat: apple,j314-macaudio */
	/* j514    AID28   sn012776    15      2x 2W+1T Compat: apple,j314-macaudio */
	/* j516    AID29   sn012776    15      2x 2W+1T Compat: apple,j316-macaudio */
	/* j575    AID33   sn012776    15      1x 1W    Compat: apple,j375-macaudio */
	/* j613    AID20   sn012776    15      2x 1W+1T Compat: apple,j413-macaudio */
	/* j615    AID21   sn012776    15      2x 2W+1T Compat: apple,j415-macaudio */
	/* j604    AID30   sn012776    8       2× 2W+1T (T8132 6-amp layout) */
	{ .compatible = "apple,j604-macaudio", .data = &macaudio_j604_cfg },
	/* j713    AID37   sn012776    15      2× 1W+1T (T8132 layout) */
	{ .compatible = "apple,j713-macaudio", .data = &macaudio_j713_cfg },
	/* j773g   AID36   sn012776    0       1× 1W    (T8132 layout) */
	{ .compatible = "apple,j773g-macaudio", .data = &macaudio_j773g_cfg },
	/* j614    AID34   sn012776    8       2× 2W+1T (T6040/T6041 AOP speakers) */
	{ .compatible = "apple,j614-macaudio", .data = &macaudio_j616_cfg },
	/* j616    AID35   sn012776    8       2× 2W+1T (T6040/T6041 AOP speakers) */
	{ .compatible = "apple,j616-macaudio", .data = &macaudio_j616_cfg },
	/* j700    AID44   AOP-int     0       2× 1W    (T8140 Neo AOP speakers) */
	{ .compatible = "apple,j700-macaudio", .data = &macaudio_j700_cfg },
	/* t8142   M5      sn012776    15      2× 1W+1T (T8142 AOP speakers) */
	{ .compatible = "apple,t8142-macaudio", .data = &macaudio_t8142_cfg },
	/* Fallback, jack only */
	{ .compatible = "apple,macaudio"},
	{ }
};
MODULE_DEVICE_TABLE(of, macaudio_snd_device_id);

static int macaudio_snd_platform_probe(struct platform_device *pdev)
{
	struct snd_soc_card *card;
	struct macaudio_snd_data *data;
	struct device *dev = &pdev->dev;
	struct snd_soc_dai_link *link;
	const struct of_device_id *of_id;
	int ret;
	int i;

	of_id = of_match_device(macaudio_snd_device_id, dev);
	if (!of_id)
		return -EINVAL;

	data = devm_kzalloc(dev, sizeof(*data), GFP_KERNEL);
	if (!data)
		return -ENOMEM;
	card = &data->card;
	snd_soc_card_set_drvdata(card, data);
	dev_set_drvdata(&pdev->dev, data);
	mutex_init(&data->volume_lock_mutex);
	data->lease_muted = true;

	card->owner = THIS_MODULE;
	card->driver_name = "macaudio";
	card->dev = dev;
	card->probe = macaudio_probe;
	card->late_probe = macaudio_late_probe;
	card->component_chaining = true;
	card->fully_routed = true;

	if (of_id->data)
		data->cfg = of_id->data;
	else
		data->cfg = &macaudio_fallback_cfg;

	card->fixup_controls = macaudio_fixup_controls;

	data->mca = data->cfg->mca_layout;
	data->is_aop = data->cfg->is_aop;
	if (data->is_aop) {
		card->dapm_widgets = macaudio_aop_widgets;
		card->num_dapm_widgets = ARRAY_SIZE(macaudio_aop_widgets);
		card->dapm_routes = NULL;
		card->num_dapm_routes = 0;
		card->controls = macaudio_aop_controls;
		card->num_controls = ARRAY_SIZE(macaudio_aop_controls);
	} else {
		card->dapm_widgets = macaudio_snd_widgets;
		card->num_dapm_widgets = ARRAY_SIZE(macaudio_snd_widgets);
		card->dapm_routes = data->mca ? data->mca->routes : macaudio_dapm_routes;
		card->num_dapm_routes = data->mca ? data->mca->num_routes :
						    ARRAY_SIZE(macaudio_dapm_routes);
		card->controls = macaudio_controls;
		card->num_controls = ARRAY_SIZE(macaudio_controls);
	}

	ret = macaudio_setup_enable_gpio(data, dev);
	if (ret)
		return ret;

	ret = macaudio_parse_of(data);
	if (ret)
		return ret;

	if (!data->is_aop) {
		/* Remove useless controls */
		if (!data->has_speakers) /* No speakers, remove both */
			card->num_controls -= MACAUDIO_NUM_SPEAKER_CONTROLS;
		else if (!data->cfg->safe_vol) /* No safety, remove unlock */
			card->num_controls -= MACAUDIO_NUM_SPEAKER_LIMIT_CONTROLS;
		else /* Speakers with safety, mark us as such */
			data->has_safety = true;
	}

	for_each_card_prelinks(card, i, link) {
		if (data->is_aop) {
			link->init = macaudio_aop_link_init;
			link->exit = macaudio_aop_link_exit;
		} else if (link->no_pcm) {
			link->ops = &macaudio_be_ops;
			link->init = macaudio_be_init;
			link->exit = macaudio_be_exit;
		} else {
			link->ops = &macaudio_fe_ops;
			link->init = macaudio_fe_init;
		}
	}

	INIT_WORK(&data->lock_update_work, macaudio_vlimit_update_work);
	INIT_DELAYED_WORK(&data->lock_timeout_work, macaudio_vlimit_timeout_work);

	/*
	 * On boards with a shared SDZ line and I2C speaker amps (J616/T8142),
	 * bring SDZ high briefly while ASoC probes/configures the codecs.
	 * macaudio_late_probe() immediately mutes and cuts SDZ back low.
	 */
	if ((data->sdz_pin || data->enable_gpio) && data->cfg->amp != AMP_NONE) {
		macaudio_sdz_enable(data);
		usleep_range(1000, 2000);
	}

	ret = devm_snd_soc_register_card(dev, card);
	if (ret) {
		macaudio_sdz_cut_atomic(data);
		return ret;
	}

	/*
	 * Register speaker safety AFTER devm_snd_soc_register_card() so LIFO
	 * devm teardown stops the watchdog and mutes hardware BEFORE the ASoC
	 * card and DAI links are torn down (M4).
	 */
	if (data->has_speakers && (data->has_safety || data->cfg->lease_only)) {
		WRITE_ONCE(data->lease, devm_apple_speaker_safety_register(dev,
								 &macaudio_lease_ops,
								 data));
		if (IS_ERR(data->lease)) {
			ret = PTR_ERR(data->lease);
			data->lease = NULL;
			macaudio_sdz_cut_atomic(data);
			return ret;
		}
		if (READ_ONCE(data->aop_cpu_dai))
			apple_aop_dai_bind_safety(READ_ONCE(data->aop_cpu_dai),
						  data->lease);
	}
	return 0;
}

static void macaudio_snd_platform_remove(struct platform_device *pdev)
{
	struct macaudio_snd_data *ma = dev_get_drvdata(&pdev->dev);

	apple_speaker_safety_suspend(ma->lease);
	macaudio_sdz_cut_atomic(ma);
	cancel_delayed_work_sync(&ma->lock_timeout_work);
}

static void macaudio_snd_platform_shutdown(struct platform_device *pdev)
{
	struct macaudio_snd_data *ma = dev_get_drvdata(&pdev->dev);

	apple_speaker_safety_suspend(ma->lease);
	macaudio_sdz_cut_atomic(ma);
}

static int macaudio_pm_suspend(struct device *dev)
{
	struct macaudio_snd_data *ma = dev_get_drvdata(dev);

	apple_speaker_safety_suspend(ma->lease);
	return snd_soc_suspend(dev);
}

static int macaudio_pm_resume(struct device *dev)
{
	struct macaudio_snd_data *ma = dev_get_drvdata(dev);
	bool had_sdz_cut = (ma->sdz_pin || ma->enable_gpio) && READ_ONCE(ma->sdz_cut);
	int ret;

	/*
	 * On shared-SDZ boards (J616/T8142), briefly raise SDZ with DVC=MAX
	 * cached so codec resume regcache_sync() succeeds over I2C, then
	 * immediately re-mute and drop SDZ until userspace re-arms (H3).
	 */
	if (had_sdz_cut && ma->cfg->amp != AMP_NONE) {
		macaudio_reset_all_tas2764(ma, true);
		WRITE_ONCE(ma->tas_regcache_dirty, false);
		macaudio_sdz_enable(ma);
		usleep_range(1000, 2000);
	}

	ret = snd_soc_resume(dev);

	if (had_sdz_cut || READ_ONCE(ma->safety_mode) == SAFETY_LEASE)
		macaudio_lease_set_mute(ma, true);
	return ret;
}

static const struct dev_pm_ops macaudio_pm_ops = {
	.suspend	= macaudio_pm_suspend,
	.resume		= macaudio_pm_resume,
	.freeze		= macaudio_pm_suspend,
	.thaw		= macaudio_pm_resume,
	.poweroff	= macaudio_pm_suspend,
	.restore	= macaudio_pm_resume,
};

static struct platform_driver macaudio_snd_driver = {
	.probe = macaudio_snd_platform_probe,
	.remove = macaudio_snd_platform_remove,
	.shutdown = macaudio_snd_platform_shutdown,
	.driver = {
		.name = DRIVER_NAME,
		.of_match_table = macaudio_snd_device_id,
		.pm = &macaudio_pm_ops,
	},
};
module_platform_driver(macaudio_snd_driver);

MODULE_AUTHOR("Martin Povišer <povik+lin@cutebit.org>");
MODULE_DESCRIPTION("Apple Silicon Macs machine-level sound driver");
MODULE_LICENSE("GPL");
