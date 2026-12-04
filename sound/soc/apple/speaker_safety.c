// SPDX-License-Identifier: GPL-2.0-only
/*
 * Internal hard-IRQ speaker safety watchdog and PCM constraint engine for
 * Apple Silicon Macs.
 *
 * Drives hardware mute/cutoff behind the existing ALSA "Speaker Volume Unlock"
 * control (zero new UAPI):
 *  - Hard-IRQ hrtimer watchdog (50 ms) with spinlock-only steady-state renewal
 *  - Atomic cutoff in hardirq, panic notifier, suspend, and teardown
 *  - High-priority sleeping mute worker (system_highpri_wq)
 *  - Generation-checked unmute and partial-unmute rollback
 *  - Shared ALSA PCM short-ring (8-20 ms) + stop-on-underrun enforcement
 */

#include <linux/device.h>
#include <linux/hrtimer.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/panic_notifier.h>
#include <linux/sched.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/workqueue.h>
#include <sound/pcm.h>
#include <sound/pcm_params.h>

#include "speaker_safety.h"

struct apple_speaker_safety {
	struct device *dev;
	const struct apple_speaker_safety_ops *ops;
	void *priv;

	/*
	 * Lock ordering: ops_lock -> state_lock.
	 * NEVER acquire ops_lock under state_lock.
	 * NEVER call flush_work(&mute_work) while holding ops_lock.
	 * Calling hrtimer_cancel(&watchdog) under ops_lock IS safe because
	 * watchdog_cb only acquires state_lock.
	 */
	struct mutex ops_lock;
	spinlock_t state_lock;

	pid_t owner_tgid;
	bool dead;
	bool armed;
	bool muted;
	bool was_expired;
	u64 generation;
	u32 fault_flags;

	struct hrtimer watchdog;
	struct work_struct mute_work;
	struct notifier_block panic_nb;
};

static enum hrtimer_restart apple_speaker_safety_watchdog_cb(struct hrtimer *timer)
{
	struct apple_speaker_safety *s =
		container_of(timer, struct apple_speaker_safety, watchdog);
	unsigned long flags;
	bool expired = false;

	spin_lock_irqsave(&s->state_lock, flags);
	if (!s->dead && s->armed) {
		WRITE_ONCE(s->armed, false);
		WRITE_ONCE(s->muted, true);
		WRITE_ONCE(s->was_expired, true);
		WRITE_ONCE(s->fault_flags,
			   s->fault_flags | APPLE_SPKR_FAULT_WATCHDOG);
		s->generation++;
		expired = true;
		if (s->ops && s->ops->mute_atomic)
			s->ops->mute_atomic(s->priv);
	}
	spin_unlock_irqrestore(&s->state_lock, flags);

	if (expired) {
		dev_warn_ratelimited(s->dev,
				     "speaker safety watchdog expired (%u ms); hardware muted\n",
				     APPLE_SPEAKER_SAFETY_TIMEOUT_MS);
		queue_work(system_highpri_wq, &s->mute_work);
	}

	return HRTIMER_NORESTART;
}

static void apple_speaker_safety_mute_work(struct work_struct *work)
{
	struct apple_speaker_safety *s =
		container_of(work, struct apple_speaker_safety, mute_work);
	unsigned long flags;
	bool should_mute;
	int ret;

	mutex_lock(&s->ops_lock);
	spin_lock_irqsave(&s->state_lock, flags);
	should_mute = !s->dead && !s->armed && s->ops;
	spin_unlock_irqrestore(&s->state_lock, flags);

	if (should_mute) {
		ret = s->ops->set_mute(s->priv, true);
		if (ret < 0) {
			dev_err(s->dev,
				"speaker safety sleeping mute failed (%d); latching fault\n",
				ret);
			spin_lock_irqsave(&s->state_lock, flags);
			WRITE_ONCE(s->armed, false);
			WRITE_ONCE(s->muted, true);
			WRITE_ONCE(s->fault_flags,
				   s->fault_flags | APPLE_SPKR_FAULT_MUTE_ERR);
			s->generation++;
			if (!s->dead && s->ops && s->ops->mute_atomic)
				s->ops->mute_atomic(s->priv);
			spin_unlock_irqrestore(&s->state_lock, flags);
		}
		if (!s->dead && s->ops && s->ops->notify)
			s->ops->notify(s->priv);
	}
	mutex_unlock(&s->ops_lock);
}

static int apple_speaker_safety_panic_cb(struct notifier_block *nb,
					 unsigned long action, void *data)
{
	struct apple_speaker_safety *s =
		container_of(nb, struct apple_speaker_safety, panic_nb);
	const struct apple_speaker_safety_ops *ops;

	WRITE_ONCE(s->armed, false);
	WRITE_ONCE(s->muted, true);
	WRITE_ONCE(s->fault_flags,
		   READ_ONCE(s->fault_flags) | APPLE_SPKR_FAULT_PANIC);

	if (!READ_ONCE(s->dead)) {
		ops = READ_ONCE(s->ops);
		if (ops && ops->mute_atomic)
			ops->mute_atomic(READ_ONCE(s->priv));
	}
	return NOTIFY_DONE;
}

void apple_speaker_safety_set_owner(struct apple_speaker_safety *s, pid_t tgid)
{
	unsigned long flags;

	if (!s)
		return;

	spin_lock_irqsave(&s->state_lock, flags);
	WRITE_ONCE(s->owner_tgid, tgid);
	WRITE_ONCE(s->was_expired, false);
	if (tgid)
		WRITE_ONCE(s->fault_flags,
			   s->fault_flags & ~APPLE_SPKR_FAULT_RELEASED);
	s->generation++;
	spin_unlock_irqrestore(&s->state_lock, flags);
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_set_owner);

int apple_speaker_safety_mute_sync(struct apple_speaker_safety *s,
				   u32 add_fault_flags, bool clear_owner)
{
	unsigned long flags;
	int ret = 0;

	if (!s)
		return 0;

	/*
	 * Acquire ops_lock BEFORE disarming and cancelling the hrtimer so a
	 * concurrent ping/unmute cannot interleave between state change and
	 * sleeping set_mute(true).
	 */
	mutex_lock(&s->ops_lock);

	spin_lock_irqsave(&s->state_lock, flags);
	WRITE_ONCE(s->armed, false);
	WRITE_ONCE(s->muted, true);
	WRITE_ONCE(s->fault_flags, s->fault_flags | add_fault_flags);
	s->generation++;
	if (clear_owner) {
		WRITE_ONCE(s->owner_tgid, 0);
		WRITE_ONCE(s->was_expired, false);
	}
	if (!s->dead && s->ops && s->ops->mute_atomic)
		s->ops->mute_atomic(s->priv);
	spin_unlock_irqrestore(&s->state_lock, flags);

	hrtimer_cancel(&s->watchdog);

	if (!s->dead && s->ops) {
		ret = s->ops->set_mute(s->priv, true);
		if (ret < 0) {
			dev_err(s->dev,
				"speaker safety sync mute failed (%d); latching fault\n",
				ret);
			spin_lock_irqsave(&s->state_lock, flags);
			WRITE_ONCE(s->fault_flags,
				   s->fault_flags | APPLE_SPKR_FAULT_MUTE_ERR);
			s->generation++;
			if (!s->dead && s->ops && s->ops->mute_atomic)
				s->ops->mute_atomic(s->priv);
			spin_unlock_irqrestore(&s->state_lock, flags);
		}
		if (s->ops->notify)
			s->ops->notify(s->priv);
	}

	mutex_unlock(&s->ops_lock);

	/* Flush outside ops_lock to prevent ABBA deadlock with mute_work. */
	flush_work(&s->mute_work);
	return ret;
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_mute_sync);

int apple_speaker_safety_ping(struct apple_speaker_safety *s)
{
	unsigned long flags;
	u64 gen_before;
	bool dead_now, fatal_now, gen_changed;
	int ret;

	if (!s)
		return -ENODEV;

	/*
	 * Fast path (already armed): spinlock-only, never contends on ops_lock
	 * or sleeping I2C transactions.
	 */
	spin_lock_irqsave(&s->state_lock, flags);
	if (s->dead || !s->ops) {
		spin_unlock_irqrestore(&s->state_lock, flags);
		return -ENODEV;
	}
	if (s->owner_tgid != task_tgid_nr(current)) {
		spin_unlock_irqrestore(&s->state_lock, flags);
		return -EPERM;
	}
	if (s->fault_flags & APPLE_SPKR_FAULT_FATAL_MASK) {
		spin_unlock_irqrestore(&s->state_lock, flags);
		return -EIO;
	}
	if (s->armed && !s->muted) {
		hrtimer_start(&s->watchdog,
			      ms_to_ktime(APPLE_SPEAKER_SAFETY_TIMEOUT_MS),
			      HRTIMER_MODE_REL_HARD);
		spin_unlock_irqrestore(&s->state_lock, flags);
		return 0;
	}
	if (s->was_expired) {
		/*
		 * Inform userspace once that the watchdog fired; the following
		 * ping re-arms hardware safely.
		 */
		WRITE_ONCE(s->was_expired, false);
		spin_unlock_irqrestore(&s->state_lock, flags);
		return -ETIMEDOUT;
	}
	spin_unlock_irqrestore(&s->state_lock, flags);

	/* Slow path: arm and unmute hardware under ops_lock. */
	mutex_lock(&s->ops_lock);
	spin_lock_irqsave(&s->state_lock, flags);
	if (s->dead || !s->ops) {
		spin_unlock_irqrestore(&s->state_lock, flags);
		mutex_unlock(&s->ops_lock);
		return -ENODEV;
	}
	if (s->owner_tgid != task_tgid_nr(current)) {
		spin_unlock_irqrestore(&s->state_lock, flags);
		mutex_unlock(&s->ops_lock);
		return -EPERM;
	}
	if (s->fault_flags & APPLE_SPKR_FAULT_FATAL_MASK) {
		spin_unlock_irqrestore(&s->state_lock, flags);
		mutex_unlock(&s->ops_lock);
		return -EIO;
	}
	if (s->armed && !s->muted) {
		hrtimer_start(&s->watchdog,
			      ms_to_ktime(APPLE_SPEAKER_SAFETY_TIMEOUT_MS),
			      HRTIMER_MODE_REL_HARD);
		spin_unlock_irqrestore(&s->state_lock, flags);
		mutex_unlock(&s->ops_lock);
		return 0;
	}
	gen_before = s->generation;
	spin_unlock_irqrestore(&s->state_lock, flags);

	ret = s->ops->set_mute(s->priv, false);
	if (ret < 0) {
		/* Roll back partial multi-amp unmute immediately. */
		spin_lock_irqsave(&s->state_lock, flags);
		WRITE_ONCE(s->armed, false);
		WRITE_ONCE(s->muted, true);
		s->generation++;
		if (!s->dead && s->ops && s->ops->mute_atomic)
			s->ops->mute_atomic(s->priv);
		spin_unlock_irqrestore(&s->state_lock, flags);

		if (!s->dead && s->ops)
			s->ops->set_mute(s->priv, true);
		mutex_unlock(&s->ops_lock);
		return ret;
	}

	spin_lock_irqsave(&s->state_lock, flags);
	dead_now = s->dead || !s->ops;
	fatal_now = !!(s->fault_flags & APPLE_SPKR_FAULT_FATAL_MASK);
	gen_changed = (s->generation != gen_before);
	if (dead_now || fatal_now || gen_changed) {
		WRITE_ONCE(s->armed, false);
		WRITE_ONCE(s->muted, true);
		s->generation++;
		if (!dead_now && s->ops->mute_atomic)
			s->ops->mute_atomic(s->priv);
		spin_unlock_irqrestore(&s->state_lock, flags);

		if (!dead_now)
			s->ops->set_mute(s->priv, true);
		mutex_unlock(&s->ops_lock);
		if (dead_now)
			return -ENODEV;
		return fatal_now ? -EIO : -EAGAIN;
	}

	WRITE_ONCE(s->armed, true);
	WRITE_ONCE(s->muted, false);
	WRITE_ONCE(s->fault_flags,
		   s->fault_flags & ~(APPLE_SPKR_FAULT_WATCHDOG |
				      APPLE_SPKR_FAULT_RELEASED));
	s->generation++;
	hrtimer_start(&s->watchdog,
		      ms_to_ktime(APPLE_SPEAKER_SAFETY_TIMEOUT_MS),
		      HRTIMER_MODE_REL_HARD);
	spin_unlock_irqrestore(&s->state_lock, flags);

	if (s->ops->notify)
		s->ops->notify(s->priv);
	mutex_unlock(&s->ops_lock);
	return 0;
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_ping);

void apple_speaker_safety_suspend(struct apple_speaker_safety *s)
{
	if (!s || READ_ONCE(s->dead))
		return;
	apple_speaker_safety_mute_sync(s, 0, false);
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_suspend);

bool apple_speaker_safety_is_active(const struct apple_speaker_safety *s)
{
	if (!s || READ_ONCE(s->dead))
		return false;
	return READ_ONCE(s->armed) && !READ_ONCE(s->muted) &&
	       !(READ_ONCE(s->fault_flags) & APPLE_SPKR_FAULT_FATAL_MASK);
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_is_active);

bool apple_speaker_safety_check_owner(const struct apple_speaker_safety *s)
{
	pid_t owner;

	if (!s || READ_ONCE(s->dead))
		return false;
	owner = READ_ONCE(s->owner_tgid);
	return owner != 0 && owner == task_tgid_nr(current);
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_check_owner);

pid_t apple_speaker_safety_owner(const struct apple_speaker_safety *s)
{
	if (!s)
		return 0;
	return READ_ONCE(s->owner_tgid);
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_owner);

u32 apple_speaker_safety_faults(const struct apple_speaker_safety *s)
{
	return s ? READ_ONCE(s->fault_flags) : 0;
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_faults);

void apple_speaker_safety_fault(struct apple_speaker_safety *s, u32 fault_bits)
{
	unsigned long flags;
	bool should_queue = false;

	if (!s)
		return;

	spin_lock_irqsave(&s->state_lock, flags);
	WRITE_ONCE(s->armed, false);
	WRITE_ONCE(s->muted, true);
	WRITE_ONCE(s->fault_flags, s->fault_flags | fault_bits);
	s->generation++;
	if (!s->dead && s->ops) {
		if (s->ops->mute_atomic)
			s->ops->mute_atomic(s->priv);
		should_queue = true;
	}
	spin_unlock_irqrestore(&s->state_lock, flags);

	hrtimer_try_to_cancel(&s->watchdog);
	if (should_queue)
		queue_work(system_highpri_wq, &s->mute_work);
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_fault);

int apple_speaker_safety_constrain_pcm(struct apple_speaker_safety *s,
				       struct snd_pcm_runtime *runtime)
{
	unsigned int max_us = APPLE_SPEAKER_SAFETY_MAX_RING_MS * 1000U;
	int ret;

	runtime->hw.info &= ~(SNDRV_PCM_INFO_NO_PERIOD_WAKEUP |
			      SNDRV_PCM_INFO_PAUSE |
			      SNDRV_PCM_INFO_RESUME);
	if (runtime->hw.periods_min > 2)
		runtime->hw.periods_min = 2;

	ret = snd_pcm_hw_constraint_minmax(runtime, SNDRV_PCM_HW_PARAM_BUFFER_TIME,
					   4000U, max_us);
	if (ret < 0)
		return ret;

	ret = snd_pcm_hw_constraint_minmax(runtime, SNDRV_PCM_HW_PARAM_PERIOD_TIME,
					   1000U, max_us / 2U);
	if (ret < 0)
		return ret;

	return snd_pcm_hw_constraint_integer(runtime, SNDRV_PCM_HW_PARAM_PERIODS);
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_constrain_pcm);

void apple_speaker_safety_enforce_sw_params(struct snd_pcm_runtime *runtime)
{
	if (!runtime || !runtime->buffer_size)
		return;

	if (runtime->stop_threshold > runtime->buffer_size)
		runtime->stop_threshold = runtime->buffer_size;
	runtime->silence_size = 0;
}
EXPORT_SYMBOL_GPL(apple_speaker_safety_enforce_sw_params);

static void apple_speaker_safety_unregister(void *data)
{
	struct apple_speaker_safety *s = data;
	unsigned long flags;

	atomic_notifier_chain_unregister(&panic_notifier_list, &s->panic_nb);

	mutex_lock(&s->ops_lock);
	spin_lock_irqsave(&s->state_lock, flags);
	WRITE_ONCE(s->armed, false);
	WRITE_ONCE(s->muted, true);
	s->generation++;
	if (s->ops && s->ops->mute_atomic)
		s->ops->mute_atomic(s->priv);
	spin_unlock_irqrestore(&s->state_lock, flags);

	hrtimer_cancel(&s->watchdog);

	if (s->ops)
		s->ops->set_mute(s->priv, true);

	spin_lock_irqsave(&s->state_lock, flags);
	WRITE_ONCE(s->dead, true);
	WRITE_ONCE(s->ops, NULL);
	WRITE_ONCE(s->priv, NULL);
	spin_unlock_irqrestore(&s->state_lock, flags);
	mutex_unlock(&s->ops_lock);

	flush_work(&s->mute_work);
}

struct apple_speaker_safety *
devm_apple_speaker_safety_register(struct device *dev,
				   const struct apple_speaker_safety_ops *ops,
				   void *priv)
{
	struct apple_speaker_safety *s;
	int ret;

	if (!dev || !ops || !ops->set_mute)
		return ERR_PTR(-EINVAL);

	/*
	 * Allocate via devm_kzalloc so the struct stays valid across card
	 * teardown (if ALSA calls kcontrol->unlock after our devm action
	 * marks s->dead = true).
	 */
	s = devm_kzalloc(dev, sizeof(*s), GFP_KERNEL);
	if (!s)
		return ERR_PTR(-ENOMEM);

	s->dev = dev;
	s->ops = ops;
	s->priv = priv;
	s->muted = true;
	mutex_init(&s->ops_lock);
	spin_lock_init(&s->state_lock);
	hrtimer_setup(&s->watchdog, apple_speaker_safety_watchdog_cb,
		      CLOCK_MONOTONIC, HRTIMER_MODE_REL_HARD);
	INIT_WORK(&s->mute_work, apple_speaker_safety_mute_work);

	s->panic_nb.notifier_call = apple_speaker_safety_panic_cb;
	s->panic_nb.priority = INT_MAX;
	atomic_notifier_chain_register(&panic_notifier_list, &s->panic_nb);

	ret = devm_add_action_or_reset(dev, apple_speaker_safety_unregister, s);
	if (ret < 0)
		return ERR_PTR(ret);

	return s;
}
EXPORT_SYMBOL_GPL(devm_apple_speaker_safety_register);

MODULE_DESCRIPTION("Apple Silicon internal speaker safety watchdog helper");
MODULE_LICENSE("GPL");
