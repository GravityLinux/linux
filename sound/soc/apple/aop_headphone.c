// SPDX-License-Identifier: GPL-2.0-only OR MIT
/* CS42L84 playback (cout) and headset mic capture (cin) over AOP + host ADMAC. */
#include <linux/dmaengine.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/platform_device.h>
#include <linux/uio.h>
#include <sound/dmaengine_pcm.h>
#include <sound/jack.h>
#include <sound/pcm_params.h>
#include <sound/soc.h>
#include "aop_dai.h"


#if IS_REACHABLE(CONFIG_SND_SOC_CS42L84)
struct aop_headphone_pdata {
	struct device *audio_dev;
	const void *context;
};

struct aop_headphone {
	struct snd_soc_card card;
	struct snd_soc_dai_link link;
	struct snd_soc_dai_link_component cpu, codec, platform;
	struct snd_soc_jack jack;
	struct snd_soc_jack_pin jack_pins[2];
	struct snd_dmaengine_dai_dma_data dma_tx, dma_rx;
	struct device *audio_dev;
	struct snd_soc_dai *codec_dai;
	const void *context;
	bool powered_tx, clock_tx;
	bool powered_rx, clock_rx;
};

static struct aop_headphone *headphone_data(struct snd_soc_dai *dai)
{
	return dev_get_drvdata(dai->dev);
}

static int headphone_power_off(struct aop_headphone *hp, bool is_capture)
{
	u32 dev_id = is_capture ? APPLE_AOP_DEV_CIN : APPLE_AOP_DEV_COUT;
	u32 dir_mask = is_capture ? 1 : 2;
	int stream = is_capture ? SNDRV_PCM_STREAM_CAPTURE : SNDRV_PCM_STREAM_PLAYBACK;
	bool *powered = is_capture ? &hp->powered_rx : &hp->powered_tx;
	bool *clock_running = is_capture ? &hp->clock_rx : &hp->clock_tx;
	int ret = 0, idle;

	if (!*powered)
		return 0;
	/* Disconnect the codec PLL while its input clock is still running. */
	snd_soc_dai_digital_mute(hp->codec_dai, 1, stream);
	if (*clock_running)
		ret = apple_aop_audio_power(hp->context, dev_id,
					    APPLE_AOP_PWR_PW0, dir_mask);
	idle = apple_aop_audio_power(hp->context, dev_id, APPLE_AOP_PWR_IDLE, 0);
	*powered = false;
	*clock_running = false;
	return ret ? ret : idle;
}

static int headphone_prepare(struct snd_pcm_substream *stream,
			     struct snd_soc_dai *dai)
{
	struct aop_headphone *hp = headphone_data(dai);
	bool is_capture = stream->stream == SNDRV_PCM_STREAM_CAPTURE;
	u32 dev_id = is_capture ? APPLE_AOP_DEV_CIN : APPLE_AOP_DEV_COUT;
	u32 dir_mask = is_capture ? 1 : 2;
	bool *clock_running = is_capture ? &hp->clock_rx : &hp->clock_tx;
	int ret;

	if (*clock_running)
		return 0;
	/* cout playback uses TX direction mask 2; cin capture uses RX mask 1. */
	ret = apple_aop_audio_power(hp->context, dev_id, APPLE_AOP_PWR_PWRD, dir_mask);
	if (!ret)
		*clock_running = true;
	return ret;
}

static int headphone_set_fmt(struct snd_soc_dai *dai, unsigned int fmt)
{
	return fmt == (SND_SOC_DAIFMT_I2S | SND_SOC_DAIFMT_IB_IF |
		       SND_SOC_DAIFMT_CBP_CFP) ? 0 : -EINVAL;
}

static int headphone_dai_probe(struct snd_soc_dai *dai)
{
	struct aop_headphone *hp = headphone_data(dai);

	hp->dma_tx.addr_width = DMA_SLAVE_BUSWIDTH_4_BYTES;
	hp->dma_tx.maxburst = 4;
	hp->dma_rx.addr_width = DMA_SLAVE_BUSWIDTH_4_BYTES;
	hp->dma_rx.maxburst = 4;
	snd_soc_dai_init_dma_data(dai, &hp->dma_tx, &hp->dma_rx);
	return 0;
}

static const struct snd_soc_dai_ops headphone_dai_ops = {
	.probe = headphone_dai_probe,
	.set_fmt = headphone_set_fmt,
	.prepare = headphone_prepare,
};

static struct snd_soc_dai_driver headphone_dai = {
	.name = "aop-headphone-tx",
	.ops = &headphone_dai_ops,
	.playback = {
		.stream_name = "AOP Headphone TX",
		.channels_min = 2,
		.channels_max = 2,
		.rates = SNDRV_PCM_RATE_48000,
		.formats = SNDRV_PCM_FMTBIT_S32_LE,
	},
	.capture = {
		.stream_name = "AOP Headphone RX",
		.channels_min = 1,
		.channels_max = 1,
		.rates = SNDRV_PCM_RATE_48000,
		.formats = SNDRV_PCM_FMTBIT_S32_LE,
	},
};

/* Like the protected speaker path, acquire the channel only after AOP has
 * powered and configured its interface. Generic DMAengine PCM registration
 * requests channels during card probe, when this AOP-owned bank is gated.
 */
static int headphone_open(struct snd_soc_component *component,
			  struct snd_pcm_substream *stream)
{
	struct aop_headphone *hp = dev_get_drvdata(component->dev);
	bool is_capture = stream->stream == SNDRV_PCM_STREAM_CAPTURE;
	u32 dev_id = is_capture ? APPLE_AOP_DEV_CIN : APPLE_AOP_DEV_COUT;
	const char *dma_name = is_capture ? "headphone-rx" : "headphone-tx";
	struct snd_dmaengine_dai_dma_data *dma_data = is_capture ? &hp->dma_rx : &hp->dma_tx;
	struct snd_pcm_hardware hw = {
		.info = SNDRV_PCM_INFO_INTERLEAVED | SNDRV_PCM_INFO_BLOCK_TRANSFER,
		.formats = SNDRV_PCM_FMTBIT_S32_LE,
		.rates = SNDRV_PCM_RATE_48000,
		.rate_min = 48000, .rate_max = 48000,
		.channels_min = is_capture ? 1 : 2,
		.channels_max = is_capture ? 1 : 2,
		.buffer_bytes_max = 65536,
		.period_bytes_min = 512, .period_bytes_max = 16384,
		.periods_min = 2, .periods_max = 32,
	};
	struct dma_chan *chan;
	int ret;

	ret = apple_aop_audio_power(hp->context, dev_id, APPLE_AOP_PWR_PW0, 0);
	if (ret)
		return ret;
	if (is_capture) {
		hp->powered_rx = true;
		ret = apple_aop_headphone_capture_configure(hp->context);
	} else {
		hp->powered_tx = true;
		ret = apple_aop_headphone_configure(hp->context);
	}
	if (ret)
		goto poweroff;
	chan = dma_request_chan(hp->audio_dev, dma_name);
	if (IS_ERR(chan)) {
		ret = PTR_ERR(chan);
		goto poweroff;
	}
	ret = stream->dma_buffer.dev.type == SNDRV_DMA_TYPE_UNKNOWN ?
		snd_pcm_set_managed_buffer(stream, SNDRV_DMA_TYPE_DEV_IRAM,
					  chan->device->dev, 0, 0) : 0;
	if (ret < 0)
		goto release;
	ret = snd_dmaengine_pcm_refine_runtime_hwparams(stream, dma_data, &hw, chan);
	if (ret < 0)
		goto release;
	hw.formats = SNDRV_PCM_FMTBIT_S32_LE;
	hw.info &= ~(SNDRV_PCM_INFO_MMAP | SNDRV_PCM_INFO_MMAP_VALID |
		     SNDRV_PCM_INFO_PAUSE | SNDRV_PCM_INFO_RESUME);
	stream->runtime->hw = hw;
	ret = snd_pcm_hw_constraint_integer(stream->runtime, SNDRV_PCM_HW_PARAM_PERIODS);
	if (ret < 0)
		goto release;
	ret = snd_dmaengine_pcm_open(stream, chan);
	if (!ret)
		return 0;
release:
	dma_release_channel(chan);
poweroff:
	headphone_power_off(hp, is_capture);
	return ret;
}

static int headphone_close(struct snd_soc_component *component,
			   struct snd_pcm_substream *stream)
{
	struct aop_headphone *hp = dev_get_drvdata(component->dev);
	bool is_capture = stream->stream == SNDRV_PCM_STREAM_CAPTURE;
	struct dma_chan *chan = snd_dmaengine_pcm_get_chan(stream);

	/* DMA teardown still needs the interface clock. Power off last. */
	snd_soc_dai_digital_mute(hp->codec_dai, 1,
				 is_capture ? SNDRV_PCM_STREAM_CAPTURE : SNDRV_PCM_STREAM_PLAYBACK);
	dmaengine_terminate_sync(chan);
	snd_dmaengine_pcm_close(stream);
	dma_release_channel(chan);
	return headphone_power_off(hp, is_capture);
}

static int headphone_params(struct snd_soc_component *component,
			    struct snd_pcm_substream *stream,
			    struct snd_pcm_hw_params *params)
{
	struct dma_slave_config config = {};
	int ret = snd_hwparams_to_dma_slave_config(stream, params, &config);

	if (ret)
		return ret;
	if (stream->stream == SNDRV_PCM_STREAM_CAPTURE)
		config.src_port_window_size = 1;
	else
		config.dst_port_window_size = 1;
	return dmaengine_slave_config(snd_dmaengine_pcm_get_chan(stream), &config);
}

static int headphone_trigger(struct snd_soc_component *component,
			     struct snd_pcm_substream *stream, int command)
{
	return snd_dmaengine_pcm_trigger(stream, command);
}

static int headphone_sync_stop(struct snd_soc_component *component,
			       struct snd_pcm_substream *stream)
{
	dmaengine_synchronize(snd_dmaengine_pcm_get_chan(stream));
	return 0;
}

static snd_pcm_uframes_t headphone_pointer(struct snd_soc_component *component,
					  struct snd_pcm_substream *stream)
{
	return snd_dmaengine_pcm_pointer(stream);
}

static int headphone_copy(struct snd_soc_component *component,
			  struct snd_pcm_substream *stream, int channel,
			  unsigned long offset, struct iov_iter *iter,
			  unsigned long bytes)
{
	__le32 *samples;
	unsigned int i;

	if (channel || offset % 4 || bytes % 4 ||
	    offset > stream->runtime->dma_bytes ||
	    bytes > stream->runtime->dma_bytes - offset)
		return -EINVAL;
	if (stream->stream == SNDRV_PCM_STREAM_CAPTURE) {
		const __le32 *raw = (const __le32 *)(stream->runtime->dma_area + offset);

		dma_rmb();
		samples = kmalloc(bytes, GFP_KERNEL);
		if (!samples)
			return -ENOMEM;
		/* Shift AOP's low-24-bit capture words up to MSB-aligned ALSA S32. */
		for (i = 0; i < bytes / 4; i++)
			samples[i] = cpu_to_le32(le32_to_cpu(raw[i]) << 8);
		if (copy_to_iter(samples, bytes, iter) != bytes) {
			kfree(samples);
			return -EFAULT;
		}
		kfree(samples);
		return 0;
	}
	if (offset % 8 || bytes % 8)
		return -EINVAL;
	samples = kmalloc(bytes, GFP_KERNEL);
	if (!samples)
		return -ENOMEM;
	if (copy_from_iter(samples, bytes, iter) != bytes) {
		kfree(samples);
		return -EFAULT;
	}
	/* Convert ALSA S32 to AOP's low-24-bit samples, as for spkr. */
	for (i = 0; i < bytes / 4; i++)
		samples[i] = cpu_to_le32(((s32)le32_to_cpu(samples[i]) >> 8) & 0xffffff);
	memcpy(stream->runtime->dma_area + offset, samples, bytes);
	dma_wmb();
	kfree(samples);
	return 0;
}

static int headphone_mmap(struct snd_soc_component *component,
			  struct snd_pcm_substream *stream,
			  struct vm_area_struct *vma)
{
	return -ENXIO;
}

static const struct snd_soc_component_driver headphone_component = {
	.name = "aop-headphone",
	.open = headphone_open,
	.close = headphone_close,
	.hw_params = headphone_params,
	.trigger = headphone_trigger,
	.sync_stop = headphone_sync_stop,
	.pointer = headphone_pointer,
	.copy = headphone_copy,
	.mmap = headphone_mmap,
};

static int headphone_link_init(struct snd_soc_pcm_runtime *rtd)
{
	struct aop_headphone *hp = snd_soc_card_get_drvdata(rtd->card);
	struct snd_soc_dai *codec = snd_soc_rtd_to_codec(rtd, 0);
	int ret;

	hp->codec_dai = codec;
	ret = snd_soc_dai_set_sysclk(codec, 0, 3072000, SND_SOC_CLOCK_IN);
	if (ret)
		return ret;
	/* Native playback uses two 32-bit slots relative to one frame edge. */
	ret = snd_soc_dai_set_tdm_slot(codec, 0, 3, 2, 32);
	if (ret)
		return ret;
	hp->jack_pins[0] = (struct snd_soc_jack_pin) {
		.pin = "Headphone", .mask = SND_JACK_HEADPHONE,
	};
	hp->jack_pins[1] = (struct snd_soc_jack_pin) {
		.pin = "Headset Mic", .mask = SND_JACK_MICROPHONE,
	};
	ret = snd_soc_card_jack_new_pins(rtd->card, "Headphone Jack",
				       SND_JACK_HEADSET, &hp->jack,
				       hp->jack_pins, ARRAY_SIZE(hp->jack_pins));
	if (ret)
		return ret;
	return snd_soc_component_set_jack(codec->component, &hp->jack, NULL);
}

static void headphone_link_exit(struct snd_soc_pcm_runtime *rtd)
{
	snd_soc_component_set_jack(snd_soc_rtd_to_codec(rtd, 0)->component, NULL, NULL);
}

static const struct snd_soc_dapm_widget headphone_widgets[] = {
	SND_SOC_DAPM_HP("Headphone", NULL),
	SND_SOC_DAPM_MIC("Headset Mic", NULL),
};
static const struct snd_soc_dapm_route headphone_routes[] = {
	{ "Headphone", NULL, "Jack HP" },
	{ "Jack HS", NULL, "Headset Mic" },
};

static void headphone_put_node(void *node)
{
	of_node_put(node);
}

static int headphone_child_probe(struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	struct aop_headphone *hp;
	struct device_node *codec;
	int ret;

	hp = devm_kzalloc(dev, sizeof(*hp), GFP_KERNEL);
	if (!hp)
		return -ENOMEM;
	const struct aop_headphone_pdata *pdata = dev_get_platdata(dev);

	hp->audio_dev = pdata->audio_dev;
	hp->context = pdata->context;
	platform_set_drvdata(pdev, hp);
	codec = of_parse_phandle(dev_of_node(hp->audio_dev), "apple,headphone-codec", 0);
	if (!codec)
		return -EINVAL;
	ret = devm_add_action_or_reset(dev, headphone_put_node, codec);
	if (ret)
		return ret;
	hp->cpu = (struct snd_soc_dai_link_component) {
		.name = dev_name(dev), .dai_name = "aop-headphone-tx",
	};
	hp->codec = (struct snd_soc_dai_link_component) {
		.of_node = codec, .dai_name = "cs42l84",
	};
	hp->platform.name = dev_name(dev);
	hp->link = (struct snd_soc_dai_link) {
		.name = "Headphone Jack", .stream_name = "Headphone Jack",
		.cpus = &hp->cpu, .num_cpus = 1,
		.codecs = &hp->codec, .num_codecs = 1,
		.platforms = &hp->platform, .num_platforms = 1,
		.nonatomic = 1,
		.dai_fmt = SND_SOC_DAIFMT_I2S | SND_SOC_DAIFMT_IB_IF |
			   SND_SOC_DAIFMT_CBC_CFC,
		.init = headphone_link_init, .exit = headphone_link_exit,
	};
	const char *chassis = NULL;
	const char *card_name = "J616 Headphones";

	if (!of_property_read_string(dev_of_node(hp->audio_dev),
				     "apple,chassis-name", &chassis) &&
	    chassis && chassis[0]) {
		card_name = devm_kasprintf(dev, GFP_KERNEL, "%s Headphones", chassis);
		if (!card_name)
			return -ENOMEM;
	}
	hp->card = (struct snd_soc_card) {
		.name = card_name, .driver_name = "AOPHeadphones",
		.owner = THIS_MODULE, .dev = dev,
		.dai_link = &hp->link, .num_links = 1,
		.dapm_widgets = headphone_widgets,
		.num_dapm_widgets = ARRAY_SIZE(headphone_widgets),
		.dapm_routes = headphone_routes,
		.num_dapm_routes = ARRAY_SIZE(headphone_routes),
		.fully_routed = true,
	};
	snd_soc_card_set_drvdata(&hp->card, hp);
	ret = devm_snd_soc_register_component(dev, &headphone_component,
					      &headphone_dai, 1);
	if (ret)
		return ret;
	return devm_snd_soc_register_card(dev, &hp->card);
}

static struct platform_driver headphone_driver = {
	.probe = headphone_child_probe,
	.driver = { .name = "aop-headphones" },
};
static DEFINE_MUTEX(headphone_driver_lock);
static unsigned int headphone_driver_users;

static void headphone_driver_put(void *unused)
{
	mutex_lock(&headphone_driver_lock);
	if (!--headphone_driver_users)
		platform_driver_unregister(&headphone_driver);
	mutex_unlock(&headphone_driver_lock);
}

static void headphone_child_unregister(void *child)
{
	platform_device_unregister(child);
}

static void headphone_context_put(void *context)
{
	apple_aop_audio_context_put(context);
}

int apple_aop_headphone_new(struct device *parent, const void *context)
{
	struct aop_headphone_pdata pdata = {
		.audio_dev = parent,
		.context = context,
	};
	/*
	 * Attach under parent->parent (not parent) and omit fwnode/of_node:
	 * soc_component_to_node() falls back to dev->parent->of_node, which
	 * would otherwise collide with apple-aop-dai on <&aop_audio>.
	 */
	struct platform_device_info info = {
		.parent = parent->parent, .name = "aop-headphones",
		.id = PLATFORM_DEVID_AUTO, .data = &pdata,
		.size_data = sizeof(pdata),
	};
	struct platform_device *child;
	int ret;

	mutex_lock(&headphone_driver_lock);
	ret = headphone_driver_users ? 0 : platform_driver_register(&headphone_driver);
	if (!ret)
		headphone_driver_users++;
	mutex_unlock(&headphone_driver_lock);
	if (ret)
		goto put;
	ret = devm_add_action_or_reset(parent, headphone_driver_put, NULL);
	if (ret)
		goto put;
	/* Parent actions run in reverse order: unregister child/ASoC/DMA
	 * before dropping its Rust context, then unregister the child driver.
	 */
	ret = devm_add_action_or_reset(parent, headphone_context_put, (void *)context);
	if (ret)
		return ret;
	child = platform_device_register_full(&info);
	if (IS_ERR(child))
		return PTR_ERR(child);
	return devm_add_action_or_reset(parent, headphone_child_unregister, child);
put:
	apple_aop_audio_context_put(context);
	return ret;
}
#else
int apple_aop_headphone_new(struct device *parent, const void *context)
{
	apple_aop_audio_context_put(context);
	return -ENODEV;
}
#endif
