/* SPDX-License-Identifier: GPL-2.0-only OR MIT */
/*
 * Internal bridge between Apple AOP audio transport (aop_audio.rs), the
 * unified AOP speaker/mic DAI driver (aop_dai.c), and the single machine
 * driver (macaudio.c).
 */
#ifndef _SOUND_SOC_APPLE_AOP_DAI_H
#define _SOUND_SOC_APPLE_AOP_DAI_H

#include <linux/types.h>

struct device;
struct snd_soc_dai;
struct apple_speaker_safety;

/* AOP audio fourccs (big-endian packed, matching from_fourcc() in aop_audio.rs) */
#define APPLE_AOP_DEV_HPAI		0x68706169U /* "hpai" */
#define APPLE_AOP_DEV_SPKR		0x73706b72U /* "spkr" */
#define APPLE_AOP_DEV_COUT		0x636f7574U /* "cout" */
#define APPLE_AOP_DEV_CIN		0x63696e20U /* "cin " */

#define APPLE_AOP_PWR_PW0		0x70773020U /* "pw0 " */
#define APPLE_AOP_PWR_PWRD		0x70777264U /* "pwrd" */
#define APPLE_AOP_PWR_IDLE		0x69646c65U /* "idle" */

/* Hardware quirk flags passed from aop_audio.rs to aop_dai.c */
#define APPLE_AOP_DAI_F_PROP701			BIT(0) /* T6041 serializer template */
#define APPLE_AOP_DAI_F_PROP700_MUTE		BIT(1) /* T8140/T8142 firmware mute prop */
#define APPLE_AOP_DAI_F_FLOAT_DMA		BIT(2) /* T8140 LEAP float32 TX0 */
#define APPLE_AOP_DAI_F_START_BEFORE_PWRD	BIT(3) /* T8140 LEAP TX0 start order */
#define APPLE_AOP_DAI_F_RAW_MIC_RX		BIT(4) /* T8140/T8142 LEAP raw RX0 mic */

/* Exported by aop_audio.rs (Rust) for aop_dai.c (C) */
void apple_aop_audio_context_put(const void *context);
int apple_aop_audio_power(const void *context, u32 dev_id, u32 state, u32 active);
int apple_aop_audio_configure_prop701(const void *context, u32 channels, bool enable_rx);
int apple_aop_headphone_configure(const void *context);
int apple_aop_headphone_capture_configure(const void *context);
int apple_aop_audio_set_mute_prop700(const void *context, bool muted);
bool apple_aop_audio_is_healthy(const void *context);

/* Called by aop_audio.rs during probe */
int apple_aop_dai_register(struct device *dev, const void *context, u32 flags);
int apple_aop_headphone_new(struct device *dev, const void *context);

/* Called by macaudio.c when binding an AOP-backed speaker CPU DAI */
#if IS_REACHABLE(CONFIG_SND_SOC_APPLE_AOP_AUDIO)
void apple_aop_dai_bind_safety(struct snd_soc_dai *cpu_dai,
			      struct apple_speaker_safety *safety);
void apple_aop_dai_mute_atomic(struct snd_soc_dai *cpu_dai);
int apple_aop_dai_set_muted(struct snd_soc_dai *cpu_dai, bool muted);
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

#endif /* _SOUND_SOC_APPLE_AOP_DAI_H */
