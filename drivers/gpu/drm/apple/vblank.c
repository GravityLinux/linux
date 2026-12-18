// SPDX-License-Identifier: GPL-2.0-only OR MIT
/*
 * Vblank timing for DCP.
 *
 * DCP raises no vblank interrupt the AP can see, but it completes each swap
 * on the frame boundary. On 26.6+ firmware with presentation notifications
 * enabled, D590 swap_complete carries the hardware presentation timestamp in
 * DCP's 24 MHz timebase, eliminating RTKit/workqueue delivery jitter; on older
 * firmware or when unavailable, AP completion time is used as a fallback.
 *
 * The frame grid is modelled from those completions and an hrtimer delivers
 * vblanks between swaps. Timestamps are offset so that drm_crtc_next_vblank_start()
 * lands on or before the swap submission deadline for the next frame.
 */

#include <linux/hrtimer.h>
#include <linux/ktime.h>
#include <linux/math64.h>
#include <linux/minmax.h>
#include <linux/spinlock.h>

#include <drm/drm_crtc.h>
#include <drm/drm_vblank.h>

#include "dcp.h"

/* How long before presentation a swap must reach DCP to make the frame. */
#define DCP_SWAP_LEAD_NS (2400 * NSEC_PER_USEC)

/* Completions at most this far off the grid adjust it; larger jumps resync. */
#define DCP_SYNC_WINDOW(period) ((period) / 4)

/*
 * Initial and steady-state windows (in frames) for measuring actual frame
 * period. Hardware timestamps converge cleanly within a single second.
 */
#define DCP_PERIOD_FAST_FRAMES 60
#define DCP_PERIOD_FRAMES 600

/* Off by more than 0.5% from the mode's nominal period, reject measurement. */
#define DCP_PERIOD_TOLERANCE(period) ((period) / 200)

/*
 * Maximum forward tolerance when snapping a vblank IRQ/completion timestamp to
 * the grid. Kept well below half a frame so a delayed swap_complete cannot
 * jump ahead into the next frame.
 */
static s64 irq_snap_margin(u64 period)
{
	return min_t(u64, period / 8, 500 * NSEC_PER_USEC);
}

static u64 mode_period(struct apple_crtc *crtc)
{
	return drm_crtc_vblank_crtc(&crtc->base)->framedur_ns;
}

/* Presentation timestamp minus the reported vblank timestamp of its frame. */
static s64 completion_offset(struct apple_crtc *crtc)
{
	struct drm_vblank_crtc *vblank = drm_crtc_vblank_crtc(&crtc->base);
	const struct drm_display_mode *mode = &vblank->hwmode;
	s64 max_offset;
	u64 blank;

	if (!vblank->framedur_ns)
		return 0;

	max_offset = vblank->framedur_ns / 3;
	if (!mode->crtc_vtotal)
		return min_t(s64, DCP_SWAP_LEAD_NS, max_offset);

	blank = div_u64((u64)vblank->framedur_ns *
				(mode->crtc_vtotal - mode->crtc_vblank_start),
			mode->crtc_vtotal);
	return clamp_t(s64, (s64)DCP_SWAP_LEAD_NS - (s64)blank, 0, max_offset);
}

/* Largest grid point at or before @t. */
static ktime_t grid_floor(struct apple_crtc *crtc, ktime_t t)
{
	s64 period = crtc->vblank_period;
	s64 since = ktime_to_ns(ktime_sub(t, crtc->vblank_base));
	s64 n = div64_s64(since, period);

	if (since < 0 && n * period != since)
		n--;
	return ktime_add_ns(crtc->vblank_base, n * period);
}

/* Grid point nearest to @t. */
static ktime_t grid_nearest(struct apple_crtc *crtc, ktime_t t)
{
	return grid_floor(crtc, ktime_add_ns(t, crtc->vblank_period / 2));
}

static void reset_grid(struct apple_crtc *crtc, ktime_t base)
{
	crtc->vblank_base = base;
	crtc->vblank_ref = base;
	crtc->vblank_ref_frames = 0;
	crtc->vblank_period_locked = false;
}

static enum hrtimer_restart vblank_timer_fn(struct hrtimer *timer)
{
	struct apple_crtc *crtc = container_of(timer, struct apple_crtc, vblank_timer);
	unsigned long flags;
	ktime_t now, next;

	spin_lock_irqsave(&crtc->vblank_lock, flags);
	if (!crtc->vblank_enabled || !crtc->vblank_period) {
		spin_unlock_irqrestore(&crtc->vblank_lock, flags);
		return HRTIMER_NORESTART;
	}
	now = ktime_add_ns(ktime_get(), irq_snap_margin(crtc->vblank_period));
	next = ktime_add_ns(grid_floor(crtc, now), crtc->vblank_period);
	hrtimer_set_expires(timer, next);
	spin_unlock_irqrestore(&crtc->vblank_lock, flags);

	drm_crtc_handle_vblank(&crtc->base);
	return HRTIMER_RESTART;
}

void apple_crtc_vblank_init(struct apple_crtc *crtc)
{
	spin_lock_init(&crtc->vblank_lock);
	hrtimer_setup(&crtc->vblank_timer, vblank_timer_fn, CLOCK_MONOTONIC,
		      HRTIMER_MODE_ABS);
}

/* Reset the grid and monotonic guard for a new mode. */
void apple_crtc_vblank_reset(struct apple_crtc *crtc)
{
	unsigned long flags;

	spin_lock_irqsave(&crtc->vblank_lock, flags);
	crtc->vblank_synced = false;
	crtc->vblank_last_ts = 0;
	crtc->vblank_period = mode_period(crtc);
	crtc->vblank_offset = completion_offset(crtc);
	reset_grid(crtc, ktime_get());
	spin_unlock_irqrestore(&crtc->vblank_lock, flags);
}

int apple_crtc_enable_vblank(struct drm_crtc *base)
{
	struct apple_crtc *crtc = to_apple_crtc(base);
	unsigned long flags;
	ktime_t next;

	spin_lock_irqsave(&crtc->vblank_lock, flags);
	if (!crtc->vblank_period) {
		crtc->vblank_period = mode_period(crtc);
		crtc->vblank_offset = completion_offset(crtc);
		crtc->vblank_last_ts = 0;
		reset_grid(crtc, ktime_get());
	}
	if (!crtc->vblank_period) {
		spin_unlock_irqrestore(&crtc->vblank_lock, flags);
		return -EINVAL;
	}
	crtc->vblank_enabled = true;
	next = ktime_add_ns(grid_floor(crtc, ktime_get()), crtc->vblank_period);
	hrtimer_start(&crtc->vblank_timer, next, HRTIMER_MODE_ABS);
	spin_unlock_irqrestore(&crtc->vblank_lock, flags);

	return 0;
}

void apple_crtc_disable_vblank(struct drm_crtc *base)
{
	struct apple_crtc *crtc = to_apple_crtc(base);
	unsigned long flags;

	/*
	 * Called under the vblank core's locks, which the timer takes, so
	 * it cannot wait for a running timer; that one stops by itself.
	 */
	spin_lock_irqsave(&crtc->vblank_lock, flags);
	crtc->vblank_enabled = false;
	hrtimer_try_to_cancel(&crtc->vblank_timer);
	spin_unlock_irqrestore(&crtc->vblank_lock, flags);
}

bool apple_crtc_get_vblank_timestamp(struct drm_crtc *base, int *max_error,
				     ktime_t *vblank_time, bool in_vblank_irq)
{
	struct apple_crtc *crtc = to_apple_crtc(base);
	unsigned long flags;
	ktime_t now, ts;
	bool ok;

	spin_lock_irqsave(&crtc->vblank_lock, flags);
	ok = crtc->vblank_period != 0;
	if (ok) {
		now = ktime_get();
		if (in_vblank_irq)
			now = ktime_add_ns(now,
					   irq_snap_margin(crtc->vblank_period));
		ts = grid_floor(crtc, now);
		/*
		 * drm_update_vblank_count() computes an unsigned diff against
		 * vblank->time, so never let a grid adjustment move the
		 * reported timestamp backwards.
		 */
		if (crtc->vblank_last_ts &&
		    ktime_before(ts, crtc->vblank_last_ts))
			ts = crtc->vblank_last_ts;
		else
			crtc->vblank_last_ts = ts;
		*vblank_time = ts;
	}
	spin_unlock_irqrestore(&crtc->vblank_lock, flags);

	return ok;
}

/* Fit the grid to a swap completion with presentation time @present. */
void apple_crtc_vblank_completion(struct apple_crtc *crtc, ktime_t present,
				  bool from_hw_ts)
{
	ktime_t seen, expected;
	unsigned long flags;
	s64 error, frames;
	u64 period, window;

	spin_lock_irqsave(&crtc->vblank_lock, flags);
	period = crtc->vblank_period;
	if (!period) {
		spin_unlock_irqrestore(&crtc->vblank_lock, flags);
		return;
	}

	seen = ktime_sub_ns(present, crtc->vblank_offset);
	expected = grid_nearest(crtc, seen);
	error = ktime_to_ns(ktime_sub(seen, expected));

	if (!crtc->vblank_synced || abs(error) > DCP_SYNC_WINDOW(period)) {
		crtc->vblank_synced = true;
		reset_grid(crtc, seen);
		if (crtc->vblank_enabled) {
			ktime_t next = ktime_add_ns(grid_floor(crtc, ktime_get()),
						    crtc->vblank_period);
			hrtimer_start(&crtc->vblank_timer, next,
				      HRTIMER_MODE_ABS);
		}
		goto out;
	}

	frames = div64_s64(ktime_to_ns(ktime_sub(expected, crtc->vblank_base)) +
				   (s64)(period / 2),
			   period);
	if (from_hw_ts) {
		/*
		 * Hardware presentation timestamps have sub-microsecond jitter
		 * and no asymmetric late RTKit delivery tail.
		 */
		crtc->vblank_base = ktime_add_ns(expected, error / 4);
	} else {
		/*
		 * AP arrival timestamps can be late but never early, so trust
		 * early samples immediately and damp late ones.
		 */
		crtc->vblank_base = ktime_add_ns(expected,
						 error < 0 ? error : error / 16);
	}

	if (frames > 0)
		crtc->vblank_ref_frames += frames;

	window = (from_hw_ts && !crtc->vblank_period_locked) ?
		 DCP_PERIOD_FAST_FRAMES : DCP_PERIOD_FRAMES;
	if (crtc->vblank_ref_frames >= window) {
		s64 elapsed = ktime_to_ns(ktime_sub(crtc->vblank_base,
						    crtc->vblank_ref));
		u64 nominal = mode_period(crtc);

		if (elapsed > 0 && nominal) {
			u64 measured = div64_u64(elapsed, crtc->vblank_ref_frames);

			if (abs((s64)measured - (s64)nominal) <=
			    DCP_PERIOD_TOLERANCE(nominal)) {
				crtc->vblank_period = measured;
				crtc->vblank_period_locked = true;
			}
		}
		crtc->vblank_ref = crtc->vblank_base;
		crtc->vblank_ref_frames = 0;
	}
out:
	spin_unlock_irqrestore(&crtc->vblank_lock, flags);
}
