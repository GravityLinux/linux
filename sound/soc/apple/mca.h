/* SPDX-License-Identifier: GPL-2.0-only */
#ifndef _SOUND_SOC_APPLE_MCA_H
#define _SOUND_SOC_APPLE_MCA_H

#include <linux/types.h>

struct snd_soc_dai;

#if IS_REACHABLE(CONFIG_SND_SOC_APPLE_MCA)
void apple_mca_set_stream_constrained(struct snd_soc_dai *dai, int stream,
				      bool constrained);
void apple_mca_mute_atomic(struct snd_soc_dai *dai, int stream);
#else
static inline void apple_mca_set_stream_constrained(struct snd_soc_dai *dai,
						    int stream,
						    bool constrained)
{
}

static inline void apple_mca_mute_atomic(struct snd_soc_dai *dai, int stream)
{
}
#endif

#endif /* _SOUND_SOC_APPLE_MCA_H */
