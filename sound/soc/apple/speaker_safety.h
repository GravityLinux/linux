/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * Internal hard-IRQ speaker safety watchdog & PCM constraint helper for Apple
 * Silicon Macs.
 *
 * Uses existing standard ALSA control UAPI (SNDRV_CTL_IOCTL_ELEM_LOCK and
 * SNDRV_CTL_IOCTL_ELEM_WRITE on "Speaker Volume Unlock") with zero new UAPI
 * headers or char devices.
 */
#ifndef _SOUND_SOC_APPLE_SPEAKER_SAFETY_H
#define _SOUND_SOC_APPLE_SPEAKER_SAFETY_H

#include <linux/types.h>

struct device;
struct snd_pcm_runtime;
struct apple_speaker_safety;

/* Watchdog timing and ALSA ring bounds (strict hard-mute mode) */
#define APPLE_SPEAKER_SAFETY_TIMEOUT_MS		50U
#define APPLE_SPEAKER_SAFETY_MIN_RING_MS	8U
#define APPLE_SPEAKER_SAFETY_MAX_RING_MS	20U

/* Fault bitmask exposed via read-only ALSA kcontrol "Speaker Protection Fault" */
#define APPLE_SPKR_FAULT_WATCHDOG	(1U << 0) /* Missed renewal deadline */
#define APPLE_SPKR_FAULT_AMP_HW		(1U << 1) /* Amp OCP/OTP/BOP/I2C fault (latched) */
#define APPLE_SPKR_FAULT_DMA_STALL	(1U << 2) /* DMA stall or ring error (latched) */
#define APPLE_SPKR_FAULT_PANIC		(1U << 3) /* Kernel panic cutoff (latched) */
#define APPLE_SPKR_FAULT_RELEASED	(1U << 4) /* ALSA control lock released */
#define APPLE_SPKR_FAULT_MUTE_ERR	(1U << 5) /* Hardware mute failed (latched) */

#define APPLE_SPKR_FAULT_FATAL_MASK \
	(APPLE_SPKR_FAULT_AMP_HW | APPLE_SPKR_FAULT_DMA_STALL | \
	 APPLE_SPKR_FAULT_PANIC | APPLE_SPKR_FAULT_MUTE_ERR)

struct apple_speaker_safety_ops {
	/*
	 * Optional. Invoked from hardirq (hrtimer expiry), panic notifier,
	 * suspend, and unlock/teardown. MUST NOT sleep or take mutexes.
	 */
	void (*mute_atomic)(void *priv);

	/*
	 * Required. Called in sleeping process context (ALSA kcontrol write,
	 * system_highpri_wq mute worker, suspend, unlock, or teardown) with
	 * ops_lock held.
	 */
	int (*set_mute)(void *priv, bool muted);

	/*
	 * Optional. Invoked from process context after a watchdog expiry or
	 * fault so the machine driver can notify ALSA control listeners.
	 */
	void (*notify)(void *priv);
};

#if IS_ENABLED(CONFIG_SND_SOC_APPLE_SPEAKER_SAFETY)

struct apple_speaker_safety *
devm_apple_speaker_safety_register(struct device *dev,
				   const struct apple_speaker_safety_ops *ops,
				   void *priv);

/* Called from ALSA kcontrol .lock / .unlock / .put / .get */
void apple_speaker_safety_set_owner(struct apple_speaker_safety *s, pid_t tgid);
int apple_speaker_safety_ping(struct apple_speaker_safety *s);
int apple_speaker_safety_mute_sync(struct apple_speaker_safety *s,
				   u32 add_fault_flags, bool clear_owner);
void apple_speaker_safety_suspend(struct apple_speaker_safety *s);

/* Lockless / spinlock-safe queries usable in PCM open, prepare, trigger, copy */
bool apple_speaker_safety_is_active(const struct apple_speaker_safety *s);
bool apple_speaker_safety_check_owner(const struct apple_speaker_safety *s);
pid_t apple_speaker_safety_owner(const struct apple_speaker_safety *s);
u32 apple_speaker_safety_faults(const struct apple_speaker_safety *s);

/* Safe in any context (including IRQ / hrtimer poll) */
void apple_speaker_safety_fault(struct apple_speaker_safety *s, u32 fault_bits);

/* Shared ALSA PCM short-ring + stop-on-underrun enforcement helpers */
int apple_speaker_safety_constrain_pcm(struct apple_speaker_safety *s,
				       struct snd_pcm_runtime *runtime);
void apple_speaker_safety_enforce_sw_params(struct snd_pcm_runtime *runtime);

#else

static inline struct apple_speaker_safety *
devm_apple_speaker_safety_register(struct device *dev,
				   const struct apple_speaker_safety_ops *ops,
				   void *priv)
{
	return NULL;
}

static inline void apple_speaker_safety_set_owner(struct apple_speaker_safety *s,
						  pid_t tgid)
{
}

static inline int apple_speaker_safety_ping(struct apple_speaker_safety *s)
{
	return -EOPNOTSUPP;
}

static inline int apple_speaker_safety_mute_sync(struct apple_speaker_safety *s,
						 u32 add_fault_flags,
						 bool clear_owner)
{
	return 0;
}

static inline void apple_speaker_safety_suspend(struct apple_speaker_safety *s)
{
}

static inline bool apple_speaker_safety_is_active(const struct apple_speaker_safety *s)
{
	return false;
}

static inline bool apple_speaker_safety_check_owner(const struct apple_speaker_safety *s)
{
	return false;
}

static inline pid_t apple_speaker_safety_owner(const struct apple_speaker_safety *s)
{
	return 0;
}

static inline u32 apple_speaker_safety_faults(const struct apple_speaker_safety *s)
{
	return 0;
}

static inline void apple_speaker_safety_fault(struct apple_speaker_safety *s,
					      u32 fault_bits)
{
}

static inline int apple_speaker_safety_constrain_pcm(struct apple_speaker_safety *s,
						     struct snd_pcm_runtime *runtime)
{
	return 0;
}

static inline void apple_speaker_safety_enforce_sw_params(struct snd_pcm_runtime *runtime)
{
}

#endif /* CONFIG_SND_SOC_APPLE_SPEAKER_SAFETY */

#endif /* _SOUND_SOC_APPLE_SPEAKER_SAFETY_H */
