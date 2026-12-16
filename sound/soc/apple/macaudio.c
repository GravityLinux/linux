// SPDX-License-Identifier: GPL-2.0-only
/*
 * ASoC machine driver for Apple Silicon Macs with AOP audio (M4 and later)
 *
 * Copyright (C) The Asahi Linux Contributors
 */

#include <linux/capability.h>
#include <linux/delay.h>
#include <linux/gpio/consumer.h>
#include <linux/io.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/of_address.h>
#include <linux/of_device.h>
#include <linux/platform_device.h>
#include <sound/control.h>
#include <sound/core.h>
#include <sound/pcm.h>
#include <sound/soc.h>

#include "../codecs/tas2764.h"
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

#define DRIVER_NAME		"snd-soc-macaudio"
#define MACAUDIO_SLOTWIDTH	32
#define MACAUDIO_BCLK_RATIO	250 /* AOP prop701: 12 MHz / 48 kHz = 250 BCLKs */
#define SPEAKER_MAGIC_STRICT	((s32)0xdec1be16)

enum macaudio_amp_type {
	AMP_NONE,
	AMP_SN012776,
};

enum macaudio_spkr_config {
	SPKR_1W,	/* 1 woofer / ch */
	SPKR_1W1T,	/* 1 woofer + 1 tweeter / ch */
	SPKR_2W1T,	/* 2 woofers + 1 tweeter / ch */
};

struct macaudio_platform_cfg {
	enum macaudio_amp_type amp;
	enum macaudio_spkr_config speakers;
	bool stereo;
	int amp_gain;
};

struct ma_codec_idle {
	int idle_mode;
	u32 idle_mask;
};

struct macaudio_link_props {
	bool is_speakers;
	bool is_sense;
	unsigned int tdm_mask;
	struct ma_codec_idle *codecs;
};

struct macaudio_snd_data {
	struct snd_soc_card card;
	const struct macaudio_platform_cfg *cfg;
	bool has_speakers;
	bool has_sense;

	/* Internal hard-IRQ speaker safety watchdog (zero UAPI changes) */
	struct apple_speaker_safety *lease;
	struct snd_kcontrol *speaker_lock_kctl;
	struct snd_kcontrol *speaker_fault_kctl;
	struct mutex lock_mutex;
	struct snd_ctl_file *speaker_lock_owner;
	bool kctls_locked;
	struct snd_soc_dai *aop_cpu_dai;

	/* Optional shared atomic SDZ/enable cutoff GPIO */
	struct gpio_desc *enable_gpio;
	void __iomem *sdz_pin;
	bool sdz_cut;
	bool tas_regcache_dirty;

	struct macaudio_link_props *link_props;
	const char *speaker_slot_names[8];
	char speaker_chmap[256];
};

static void macaudio_sdz_cut_atomic(struct macaudio_snd_data *ma)
{
	if (ma->sdz_pin) {
		/*
		 * Force the physical pin low even if AOP mutated the cached
		 * pinctrl output register (e.g. T6041 J616 / T8132).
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
	if (ma->cfg->amp == AMP_SN012776 &&
	    snd_soc_control_matches(kctl, "* Speaker Volume"))
		return true;

	if (snd_soc_control_matches(kctl, "* Amp Gain Volume") ||
	    snd_soc_control_matches(kctl, "Amp Gain Volume") ||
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

	if (ma->cfg->amp != AMP_SN012776)
		return 0;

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

static void macaudio_lease_mute_atomic(void *priv)
{
	struct macaudio_snd_data *ma = priv;
	struct snd_soc_dai *aop_dai = READ_ONCE(ma->aop_cpu_dai);

	macaudio_sdz_cut_atomic(ma);
	if (aop_dai)
		apple_aop_dai_mute_atomic(aop_dai);
}

static int macaudio_lease_set_mute(void *priv, bool muted)
{
	struct macaudio_snd_data *ma = priv;
	struct snd_soc_dai *aop_dai = READ_ONCE(ma->aop_cpu_dai);
	struct snd_soc_pcm_runtime *rtd;
	struct snd_soc_dai *dai;
	int i, ret = 0, err = 0;

	if (muted) {
		if (aop_dai) {
			err = apple_aop_dai_set_muted(aop_dai, true);
			if (err && !ret)
				ret = err;
		}

		/*
		 * If the board owns a shared SDZ cutoff line, softly ramp down
		 * active TAS2764 amps (DVC=MAX + MUTE -> 6-7 ms -> SHUTDOWN ->
		 * 2-3 ms) on graceful mute before pulling SDZ low to avoid
		 * class-D pop. Always keep regcache reset to cache-only DVC=MAX
		 * even if mute_atomic() already asserted SDZ low, and skip live
		 * I2C accesses while SDZ is cut.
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
	 * before lifting mute so chips can never wake at 0 dB with stale regs.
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

	if (aop_dai)
		apple_aop_dai_set_muted(aop_dai, false);
	return 0;
}

static const struct apple_speaker_safety_ops macaudio_lease_ops = {
	.mute_atomic	= macaudio_lease_mute_atomic,
	.set_mute	= macaudio_lease_set_mute,
	.notify		= macaudio_safety_notify,
};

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

static void macaudio_get_codec_idle_props(struct device_node *np,
					  struct ma_codec_idle *idle, int idx)
{
	char propname[32];

	snprintf(propname, sizeof(propname), "dai-tdm-idle-mode-%d", idx);
	if (of_property_match_string(np, propname, "zero"))
		return;

	idle->idle_mode = SND_SOC_DAI_TDM_IDLE_ZERO;
	snprintf(propname, sizeof(propname), "dai-tdm-slot-tx-idle-mask-%d", idx);
	of_property_read_u32(np, propname, &idle->idle_mask);
}

static int macaudio_parse_of(struct macaudio_snd_data *ma)
{
	struct snd_soc_card *card = &ma->card;
	struct device *dev = card->dev;
	struct device_node *np = NULL, *cpu = NULL, *codec = NULL;
	struct snd_soc_dai_link *link;
	struct macaudio_link_props *link_props;
	int total_links = 0, num_links = 0, ret, i;

	ret = snd_soc_of_parse_card_name(card, "model");
	if (ret)
		return dev_err_probe(dev, ret, "parsing card name\n");

	/*
	 * Set long_name to prevent snd_soc_set_dmi_name() from setting one from
	 * placeholder SMBIOS data provided by the bootloader.
	 */
	card->long_name = card->name;

	for_each_available_child_of_node(dev->of_node, np)
		total_links++;
	if (!total_links)
		return -EINVAL;

	card->dai_link = devm_kcalloc(dev, total_links, sizeof(*link), GFP_KERNEL);
	ma->link_props = devm_kcalloc(dev, total_links, sizeof(*link_props), GFP_KERNEL);
	if (!card->dai_link || !ma->link_props)
		return -ENOMEM;

	link = card->dai_link;
	link_props = ma->link_props;

	for_each_available_child_of_node(dev->of_node, np) {
		const char *link_name;
		bool speakers, sense;
		int num_codecs = 0;

		ret = of_property_read_string(np, "link-name", &link_name);
		if (ret) {
			dev_err_probe(dev, ret, "missing link name\n");
			goto err_free;
		}
		speakers = !strcmp(link_name, "Speaker") ||
			   !strcmp(link_name, "Speakers");
		sense = !strcmp(link_name, "Speaker Sense");
		if (!speakers && !sense) {
			ret = dev_err_probe(dev, -EINVAL,
					    "unsupported link '%s'\n", link_name);
			goto err_free;
		}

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
		link->capture_only = sense ? 1 : 0;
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

		{
			const char *target_dai = sense ? "aop-speaker-rx" : "aop-speaker-tx";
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
			query.dai_name = target_dai;
			cpu_dai = snd_soc_find_dai_with_mutex(&query);
			of_node_put(args.np);
			if (!cpu_dai) {
				ret = dev_err_probe(dev, -EPROBE_DEFER,
						    "waiting for %s DAI\n", target_dai);
				goto err_free;
			}
			link->cpus[0].name = devm_kstrdup(dev, cpu_dai->component->name,
							  GFP_KERNEL);
			if (!link->cpus[0].name) {
				ret = -ENOMEM;
				goto err_free;
			}
			link->cpus[0].dai_name = target_dai;
			link->platforms[0].name = link->cpus[0].name;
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
			link_props->codecs = devm_kcalloc(dev, num_codecs,
							  sizeof(*link_props->codecs),
							  GFP_KERNEL);
			if (!link->codecs || !link_props->codecs) {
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
				macaudio_get_codec_idle_props(np, &link_props->codecs[i], i);
			}
		} else {
			/* AOP-internal amp (T8140 Neo) or Speaker Sense: dummy ASoC codec. */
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
		link_props->is_sense = sense;
		if (speakers) {
			ma->has_speakers = true;
			if (num_codecs > 0)
				link_props->tdm_mask = GENMASK(num_codecs - 1, 0);
		} else if (sense) {
			ma->has_sense = true;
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
	for (i = 0; i < total_links; i++)
		snd_soc_of_put_dai_link_codecs(&card->dai_link[i]);
	return ret;
}

static int macaudio_assign_tdm(struct snd_soc_pcm_runtime *rtd)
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

		ret = snd_soc_dai_set_tdm_slot(codec_dai, mask,
					       0, nslots, MACAUDIO_SLOTWIDTH);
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

		mask &= ~(1U << slot);
		ret = snd_soc_dai_set_tdm_slot(dai, 1U << slot, 0, nslots,
					       MACAUDIO_SLOTWIDTH);
		if (ret)
			return ret;

		if (props->is_speakers && slot < ARRAY_SIZE(ma->speaker_slot_names))
			ma->speaker_slot_names[slot] =
				dai->component->name_prefix ?: "Speaker";

		if (props->codecs[i].idle_mode)
			snd_soc_dai_set_tdm_idle(dai, props->codecs[i].idle_mask,
						 0, props->codecs[i].idle_mode, 0);
	}

	return 0;
}

static int macaudio_link_init(struct snd_soc_pcm_runtime *rtd)
{
	struct snd_soc_card *card = rtd->card;
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];
	struct snd_soc_dai *dai;
	int i, ret;

	if (props->is_sense)
		return 0;

	if (props->is_speakers)
		WRITE_ONCE(ma->aop_cpu_dai, snd_soc_rtd_to_cpu(rtd, 0));

	ret = macaudio_assign_tdm(rtd);
	if (ret < 0)
		return ret;

	if (props->is_speakers && ma->cfg->amp == AMP_SN012776) {
		for_each_rtd_codec_dais(rtd, i, dai) {
			/*
			 * Call set_bclk_ratio() AFTER macaudio_assign_tdm() so
			 * tas2764 crops and programs SDOUT_HIZ_1..4 + FORCE_0_EN
			 * for V/I sense zero-drive slots across the 250-BCLK frame.
			 */
			ret = snd_soc_dai_set_bclk_ratio(dai, MACAUDIO_BCLK_RATIO);
			if (ret < 0 && ret != -ENOTSUPP)
				return ret;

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

static void macaudio_link_exit(struct snd_soc_pcm_runtime *rtd)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(rtd->card);
	struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];

	if (props->is_speakers)
		WRITE_ONCE(ma->aop_cpu_dai, NULL);
}

static int macaudio_add_speaker_route(struct snd_soc_card *card,
				      struct snd_soc_component *component)
{
	struct snd_soc_dapm_route route = {};
	char buf[32];
	int ret;

	if (component->name_prefix) {
		snprintf(buf, sizeof(buf), "%s OUT", component->name_prefix);
		route.source = buf;
	} else {
		route.source = "OUT";
	}
	route.sink = "Speaker";

	ret = snd_soc_dapm_add_routes(card->dapm, &route, 1);
	if (ret)
		dev_err(card->dev, "failed adding speaker DAPM route for %s\n",
			component->name);
	return ret;
}

static int macaudio_late_probe(struct snd_soc_card *card)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	struct snd_soc_pcm_runtime *rtd;
	struct snd_soc_dai *dai;
	int ret, i;

	for_each_card_rtds(card, rtd) {
		struct macaudio_link_props *props = &ma->link_props[rtd->dai_link->id];

		if (props->is_speakers && ma->cfg->amp != AMP_NONE) {
			for_each_rtd_codec_dais(rtd, i, dai) {
				ret = macaudio_add_speaker_route(card, dai->component);
				if (ret)
					return ret;
			}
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

	ma->speaker_lock_kctl = snd_soc_card_get_kcontrol(card,
							  "Speaker Volume Unlock");
	ma->speaker_fault_kctl = snd_soc_card_get_kcontrol(card,
							   "Speaker Protection Fault");

	/*
	 * Kcontrol locking, initial mute, and shared SDZ cutoff run at the end
	 * of macaudio_fixup_controls() (which ASoC calls after late_probe and
	 * before snd_card_register), allowing fixup_controls to configure live
	 * TAS2764 registers while SDZ is briefly held high during probe.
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
			return err;                                            \
		}                                                              \
		dev_dbg(card->dev, "%s on '%s': %d hits\n", #call,             \
			pattern, ret);                                         \
	}

#define CHECK_CONCAT(call, suffix, value)                                      \
	{                                                                      \
		snprintf(buf, sizeof(buf), "%s%s", prefix, suffix);            \
		CHECK(call, buf, value, 1);                                    \
	}

static int macaudio_set_int_kctl(struct snd_soc_card *card, const char *pattern,
				 long val)
{
	struct snd_card *snd_card = card->snd_card;
	struct snd_kcontrol *kctl;
	int hits = 0, ret;

	list_for_each_entry(kctl, &snd_card->controls, list) {
		struct snd_ctl_elem_value uval = {};

		if (!snd_soc_control_matches(kctl, pattern) || !kctl->put)
			continue;
		uval.value.integer.value[0] = val;
		ret = kctl->put(kctl, &uval);
		if (ret < 0)
			return ret;
		hits++;
	}
	return hits;
}

static int macaudio_set_speaker(struct snd_soc_card *card, const char *prefix,
				bool tweeter)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	char buf[256];

	if (!ma->has_speakers || ma->cfg->amp != AMP_SN012776)
		return 0;

	CHECK_CONCAT(snd_soc_set_enum_kctl, "ASI1 Sel", "Left");
	CHECK_CONCAT(snd_soc_deactivate_kctl, "ASI1 Sel", 0);

	if (ma->cfg->amp_gain > 0) {
		CHECK_CONCAT(snd_soc_limit_volume, "Amp Gain Volume", ma->cfg->amp_gain);
	} else {
		CHECK_CONCAT(macaudio_set_int_kctl, "Amp Gain Volume", 0);
		CHECK_CONCAT(snd_soc_deactivate_kctl, "Amp Gain Volume", 0);
	}

	CHECK_CONCAT(snd_soc_set_enum_kctl, "HPF Corner Frequency",
		     tweeter ? "800 Hz" : "2 Hz");
	CHECK_CONCAT(snd_soc_deactivate_kctl, "HPF Corner Frequency", 0);

	CHECK_CONCAT(snd_soc_set_enum_kctl, "OCE Handling", "Retry");
	CHECK_CONCAT(snd_soc_deactivate_kctl, "OCE Handling", 0);

	/* Enable ISENSE/VSENSE before locking speaker kcontrols. */
	if (ma->has_sense) {
		CHECK_CONCAT(macaudio_set_int_kctl, "ISENSE Switch", 1);
		CHECK_CONCAT(macaudio_set_int_kctl, "VSENSE Switch", 1);
	}

	return 0;
}

static int macaudio_fixup_controls(struct snd_soc_card *card)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	const char *p;

	/* Set the card ID early to avoid races with udev */
	p = strrchr(card->name, ' ');
	if (p)
		snprintf(card->snd_card->id, sizeof(card->snd_card->id),
			 "Apple%s", p + 1);

	if (ma->has_speakers && ma->cfg->amp == AMP_SN012776) {
		switch (ma->cfg->speakers) {
		case SPKR_1W:
			CHECK(macaudio_set_speaker, ma->cfg->stereo ? "* " : "",
			      false, 0);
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

	macaudio_lock_speaker_kctls(ma, true);
	/* Mute hardware and drop shared SDZ line before snd_card_register(). */
	return macaudio_lease_set_mute(ma, true);
}

static const struct snd_soc_dapm_widget macaudio_widgets[] = {
	SND_SOC_DAPM_SPK("Speaker", NULL),
};

static int macaudio_slk_info(struct snd_kcontrol *kcontrol,
			     struct snd_ctl_elem_info *uinfo)
{
	uinfo->type = SNDRV_CTL_ELEM_TYPE_INTEGER;
	uinfo->count = 1;
	uinfo->value.integer.min = INT_MIN;
	uinfo->value.integer.max = INT_MAX;
	return 0;
}

static int macaudio_slk_put(struct snd_kcontrol *kcontrol,
			    struct snd_ctl_elem_value *uvalue)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	s32 val = (s32)uvalue->value.integer.value[0];

	if (!READ_ONCE(ma->speaker_lock_owner) || !capable(CAP_SYS_RAWIO))
		return -EPERM;

	if (val == SPEAKER_MAGIC_STRICT) {
		if (!READ_ONCE(ma->lease))
			return -EAGAIN;
		return apple_speaker_safety_ping(ma->lease);
	}

	if (val == 0)
		return apple_speaker_safety_mute_sync(ma->lease, 0, false);

	return -EINVAL;
}

static int macaudio_slk_get(struct snd_kcontrol *kcontrol,
			    struct snd_ctl_elem_value *uvalue)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	uvalue->value.integer.value[0] =
		apple_speaker_safety_is_active(ma->lease) ? 1 : 0;
	return 0;
}

static int macaudio_slk_lock(struct snd_kcontrol *kcontrol,
			     struct snd_ctl_file *owner)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	if (!capable(CAP_SYS_RAWIO))
		return -EPERM;

	mutex_lock(&ma->lock_mutex);
	WRITE_ONCE(ma->speaker_lock_owner, owner);
	apple_speaker_safety_set_owner(ma->lease, task_tgid_nr(current));
	mutex_unlock(&ma->lock_mutex);
	return 0;
}

static void macaudio_slk_unlock(struct snd_kcontrol *kcontrol)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	apple_speaker_safety_mute_sync(ma->lease, APPLE_SPKR_FAULT_RELEASED, true);
	mutex_lock(&ma->lock_mutex);
	WRITE_ONCE(ma->speaker_lock_owner, NULL);
	mutex_unlock(&ma->lock_mutex);
}

static int macaudio_fault_info(struct snd_kcontrol *kcontrol,
			       struct snd_ctl_elem_info *uinfo)
{
	uinfo->type = SNDRV_CTL_ELEM_TYPE_INTEGER;
	uinfo->count = 1;
	uinfo->value.integer.min = 0;
	uinfo->value.integer.max = INT_MAX;
	return 0;
}

static int macaudio_fault_get(struct snd_kcontrol *kcontrol,
			      struct snd_ctl_elem_value *uvalue)
{
	struct snd_soc_card *card = snd_kcontrol_chip(kcontrol);
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	uvalue->value.integer.value[0] = apple_speaker_safety_faults(ma->lease);
	return 0;
}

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

static const struct snd_kcontrol_new macaudio_controls[] = {
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ,
		.name = "Speaker Channel Map",
		.info = macaudio_chmap_info,
		.get = macaudio_chmap_get,
	},
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ |
			  SNDRV_CTL_ELEM_ACCESS_WRITE |
			  SNDRV_CTL_ELEM_ACCESS_VOLATILE,
		.name = "Speaker Volume Unlock",
		.info = macaudio_slk_info,
		.put = macaudio_slk_put,
		.get = macaudio_slk_get,
		.lock = macaudio_slk_lock,
		.unlock = macaudio_slk_unlock,
	},
	{
		.iface = SNDRV_CTL_ELEM_IFACE_MIXER,
		.access = SNDRV_CTL_ELEM_ACCESS_READ |
			  SNDRV_CTL_ELEM_ACCESS_VOLATILE,
		.name = "Speaker Protection Fault",
		.info = macaudio_fault_info,
		.get = macaudio_fault_get,
	},
};

static const struct macaudio_platform_cfg macaudio_j604_cfg = {
	.amp = AMP_SN012776,
	.speakers = SPKR_2W1T,
	.stereo = true,
	.amp_gain = 8,
};

static const struct macaudio_platform_cfg macaudio_j616_cfg = {
	.amp = AMP_SN012776,
	.speakers = SPKR_2W1T,
	.stereo = true,
	.amp_gain = 8,
};

static const struct macaudio_platform_cfg macaudio_j62x_cfg = {
	.amp = AMP_SN012776,
	.speakers = SPKR_1W1T,
	.stereo = true,
	.amp_gain = 8,
};

static const struct macaudio_platform_cfg macaudio_j700_cfg = {
	.amp = AMP_NONE,
	.speakers = SPKR_1W,
	.stereo = true,
	.amp_gain = 0,
};

static const struct macaudio_platform_cfg macaudio_j713_cfg = {
	.amp = AMP_SN012776,
	.speakers = SPKR_1W1T,
	.stereo = true,
	.amp_gain = 15,
};

static const struct macaudio_platform_cfg macaudio_j715_cfg = {
	.amp = AMP_SN012776,
	.speakers = SPKR_2W1T,
	.stereo = true,
	.amp_gain = 8,
};

static const struct macaudio_platform_cfg macaudio_j773g_cfg = {
	.amp = AMP_SN012776,
	.speakers = SPKR_1W,
	.stereo = false,
	.amp_gain = 0,
};

static const struct macaudio_platform_cfg macaudio_j873s_cfg = {
	.amp = AMP_SN012776,
	.speakers = SPKR_1W,
	.stereo = false,
	.amp_gain = 15,
};

static const struct macaudio_platform_cfg macaudio_t8142_cfg = {
	.amp = AMP_SN012776,
	.speakers = SPKR_1W1T,
	.stereo = true,
	.amp_gain = 15,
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
	 * When AOP firmware also touches the shared SDZ line (e.g. T6041 J616
	 * and T8132), map the 4-byte apple,t8103-pinctrl pin register directly
	 * so atomic cutoffs force the physical pin low regardless of cached
	 * GPIO state.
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

static const struct of_device_id macaudio_snd_device_id[] = {
	/* Model   ID      Amp         Gain    Speakers */
	/* j604    AID30   sn012776    8       2x 2W+1T (T8132 AOP speakers) */
	{ .compatible = "apple,j604-macaudio", .data = &macaudio_j604_cfg },
	/* j614    AID34   sn012776    8       2x 2W+1T (T6040/T6041 AOP speakers) */
	{ .compatible = "apple,j614-macaudio", .data = &macaudio_j616_cfg },
	/* j616    AID35   sn012776    8       2x 2W+1T (T6040/T6041 AOP speakers) */
	{ .compatible = "apple,j616-macaudio", .data = &macaudio_j616_cfg },
	/* j623    iMac    sn012776    8       2x 1W+1T (T8132 AOP speakers) */
	{ .compatible = "apple,j623-macaudio", .data = &macaudio_j62x_cfg },
	/* j624    iMac    sn012776    8       2x 1W+1T (T8132 AOP speakers) */
	{ .compatible = "apple,j624-macaudio", .data = &macaudio_j62x_cfg },
	/* j700    AID44   AOP-int     0       2x 1W    (T8140 Neo AOP speakers) */
	{ .compatible = "apple,j700-macaudio", .data = &macaudio_j700_cfg },
	/* j713    AID37   sn012776    15      2x 1W+1T (T8132 AOP speakers) */
	{ .compatible = "apple,j713-macaudio", .data = &macaudio_j713_cfg },
	/* j715    AID38   sn012776    8       2x 2W+1T (T8132 AOP speakers) */
	{ .compatible = "apple,j715-macaudio", .data = &macaudio_j715_cfg },
	/* j773g   AID36   sn012776    0       1x 1W    (T8132 AOP speakers) */
	{ .compatible = "apple,j773g-macaudio", .data = &macaudio_j773g_cfg },
	/* j773s   AID36   sn012776    0       1x 1W    (T6040 AOP speakers) */
	{ .compatible = "apple,j773s-macaudio", .data = &macaudio_j773g_cfg },
	/* j873s   AID48   sn012776    15      1x 1W    (T6050 AOP speakers) */
	{ .compatible = "apple,j873s-macaudio", .data = &macaudio_j873s_cfg },
	/* t8142   M5      sn012776    15      2x 1W+1T (T8142 AOP speakers) */
	{ .compatible = "apple,t8142-macaudio", .data = &macaudio_t8142_cfg },
	{ }
};
MODULE_DEVICE_TABLE(of, macaudio_snd_device_id);

static int macaudio_resume_pre(struct snd_soc_card *card);
static int macaudio_resume_post(struct snd_soc_card *card);

static int macaudio_snd_platform_probe(struct platform_device *pdev)
{
	struct snd_soc_card *card;
	struct macaudio_snd_data *data;
	struct device *dev = &pdev->dev;
	struct snd_soc_dai_link *link;
	const struct of_device_id *of_id;
	int ret, i;

	of_id = of_match_device(macaudio_snd_device_id, dev);
	if (!of_id || !of_id->data)
		return -EINVAL;

	data = devm_kzalloc(dev, sizeof(*data), GFP_KERNEL);
	if (!data)
		return -ENOMEM;

	data->cfg = of_id->data;
	mutex_init(&data->lock_mutex);

	card = &data->card;
	snd_soc_card_set_drvdata(card, data);
	dev_set_drvdata(dev, data);

	card->owner = THIS_MODULE;
	card->driver_name = "macaudio";
	card->dev = dev;
	card->late_probe = macaudio_late_probe;
	card->fixup_controls = macaudio_fixup_controls;
	card->resume_pre = macaudio_resume_pre;
	card->resume_post = macaudio_resume_post;
	card->component_chaining = true;
	card->fully_routed = true;
	card->dapm_widgets = macaudio_widgets;
	card->num_dapm_widgets = ARRAY_SIZE(macaudio_widgets);
	card->controls = macaudio_controls;
	card->num_controls = ARRAY_SIZE(macaudio_controls);

	ret = macaudio_setup_enable_gpio(data, dev);
	if (ret)
		return ret;

	ret = macaudio_parse_of(data);
	if (ret)
		return ret;

	for_each_card_prelinks(card, i, link) {
		link->init = macaudio_link_init;
		link->exit = macaudio_link_exit;
	}

	/*
	 * On boards with a shared SDZ line and I2C speaker amps, bring SDZ
	 * high briefly while ASoC probes and configures the codecs;
	 * macaudio_fixup_controls() mutes and cuts SDZ back low before the
	 * card is registered to userspace.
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
	 * card and DAI links are torn down.
	 */
	if (data->has_speakers) {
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

static int macaudio_resume_pre(struct snd_soc_card *card)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);
	bool had_sdz_cut = (ma->sdz_pin || ma->enable_gpio) && READ_ONCE(ma->sdz_cut);

	/*
	 * On shared-SDZ boards, briefly raise SDZ with DVC=MAX cached inside
	 * ASoC's deferred resume work so codec regcache_sync() succeeds over
	 * I2C; macaudio_resume_post() immediately re-mutes and drops SDZ until
	 * userspace re-arms.
	 */
	if (had_sdz_cut && ma->cfg->amp != AMP_NONE) {
		macaudio_reset_all_tas2764(ma, true);
		WRITE_ONCE(ma->tas_regcache_dirty, false);
		macaudio_sdz_enable(ma);
		usleep_range(1000, 2000);
	}

	return 0;
}

static int macaudio_resume_post(struct snd_soc_card *card)
{
	struct macaudio_snd_data *ma = snd_soc_card_get_drvdata(card);

	macaudio_lease_set_mute(ma, true);
	return 0;
}

static int macaudio_pm_resume(struct device *dev)
{
	return snd_soc_resume(dev);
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
MODULE_DESCRIPTION("Apple Silicon Macs AOP machine-level sound driver");
MODULE_LICENSE("GPL");
