// SPDX-License-Identifier: GPL-2.0-only OR MIT
/*
 * Apple SoC Watchdog driver
 *
 * Copyright (C) The Asahi Linux Contributors
 */

#include <linux/bits.h>
#include <linux/clk.h>
#include <linux/clockchips.h>
#include <linux/cpumask.h>
#include <linux/delay.h>
#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/kernel.h>
#include <linux/limits.h>
#include <linux/math64.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/platform_device.h>
#include <linux/pm_wakeup.h>
#include <linux/rtc.h>
#include <linux/spinlock.h>
#include <linux/timekeeping.h>
#include <linux/watchdog.h>

/*
 * Apple Watchdog MMIO registers
 *
 * This HW block has three separate watchdogs. WD0 resets the machine
 * to recovery mode and is not very useful for us. WD1 and WD2 trigger a normal
 * machine reset. WD0 additionally supports a configurable interrupt.
 * WD0 is never armed to reset the machine here; its interrupt is used as a
 * wake alarm instead (see below).
 *
 * APPLE_WDT_WDx_CUR_TIME is a simple counter incremented for each tick of the
 * reference clock. It can also be overwritten to any value.
 * Whenever APPLE_WDT_CTRL_RESET_EN is set in APPLE_WDT_WDx_CTRL and
 * APPLE_WDT_WDx_CUR_TIME >= APPLE_WDT_WDx_BITE_TIME the entire machine is
 * reset.
 * Whenever APPLE_WDT_CTRL_IRQ_EN is set and APPLE_WDTx_WD1_CUR_TIME >=
 * APPLE_WDTx_WD1_BARK_TIME an interrupt is triggered and
 * APPLE_WDT_CTRL_IRQ_STATUS is set. The interrupt can be cleared by writing
 * 1 to APPLE_WDT_CTRL_IRQ_STATUS.
 */
#define APPLE_WDT_WD0_CUR_TIME		0x00
#define APPLE_WDT_WD0_BITE_TIME		0x04
#define APPLE_WDT_WD0_BARK_TIME		0x08
#define APPLE_WDT_WD0_CTRL		0x0c

#define APPLE_WDT_WD1_CUR_TIME		0x10
#define APPLE_WDT_WD1_BITE_TIME		0x14
#define APPLE_WDT_WD1_CTRL		0x1c

#define APPLE_WDT_WD2_CUR_TIME		0x20
#define APPLE_WDT_WD2_BITE_TIME		0x24
#define APPLE_WDT_WD2_CTRL		0x2c

#define APPLE_WDT_CTRL_IRQ_EN		BIT(0)
#define APPLE_WDT_CTRL_IRQ_STATUS	BIT(1)
#define APPLE_WDT_CTRL_RESET_EN		BIT(2)

#define APPLE_WDT_TIMEOUT_DEFAULT	30

struct apple_wdt {
	struct watchdog_device wdd;
	struct device *dev;
	void __iomem *regs;
	unsigned long clk_rate;

	/*
	 * WD0 sits in the always-on domain and is multiplexed between the
	 * broadcast clockevent (deep-idle CPU wakeup) and the optional
	 * alarm-only RTC (s2idle wakeup).
	 */
	raw_spinlock_t wd0_lock;
#ifdef CONFIG_GENERIC_CLOCKEVENTS
	struct clock_event_device ce;
	bool ce_armed;
	u64 ce_deadline_ns;
#endif
	struct rtc_device *rtc;
	time64_t alarm_time;
	bool alarm_enabled;
};

static struct apple_wdt *to_apple_wdt(struct watchdog_device *wdd)
{
	return container_of(wdd, struct apple_wdt, wdd);
}

static int apple_wdt_start(struct watchdog_device *wdd)
{
	struct apple_wdt *wdt = to_apple_wdt(wdd);

	writel_relaxed(0, wdt->regs + APPLE_WDT_WD1_CUR_TIME);
	writel_relaxed(APPLE_WDT_CTRL_RESET_EN, wdt->regs + APPLE_WDT_WD1_CTRL);

	return 0;
}

static int apple_wdt_stop(struct watchdog_device *wdd)
{
	struct apple_wdt *wdt = to_apple_wdt(wdd);

	writel_relaxed(0, wdt->regs + APPLE_WDT_WD1_CTRL);

	return 0;
}

static int apple_wdt_ping(struct watchdog_device *wdd)
{
	struct apple_wdt *wdt = to_apple_wdt(wdd);

	writel_relaxed(0, wdt->regs + APPLE_WDT_WD1_CUR_TIME);

	return 0;
}

static int apple_wdt_set_timeout(struct watchdog_device *wdd, unsigned int s)
{
	struct apple_wdt *wdt = to_apple_wdt(wdd);
	u32 actual;

	writel_relaxed(0, wdt->regs + APPLE_WDT_WD1_CUR_TIME);

	actual = min(s, wdd->max_hw_heartbeat_ms / 1000);
	writel_relaxed(wdt->clk_rate * actual, wdt->regs + APPLE_WDT_WD1_BITE_TIME);

	wdd->timeout = s;

	return 0;
}

static unsigned int apple_wdt_get_timeleft(struct watchdog_device *wdd)
{
	struct apple_wdt *wdt = to_apple_wdt(wdd);
	u32 cur_time, reset_time;

	cur_time = readl_relaxed(wdt->regs + APPLE_WDT_WD1_CUR_TIME);
	reset_time = readl_relaxed(wdt->regs + APPLE_WDT_WD1_BITE_TIME);

	return (reset_time - cur_time) / wdt->clk_rate;
}

static int apple_wdt_restart(struct watchdog_device *wdd, unsigned long mode,
			     void *cmd)
{
	struct apple_wdt *wdt = to_apple_wdt(wdd);

	writel_relaxed(APPLE_WDT_CTRL_RESET_EN, wdt->regs + APPLE_WDT_WD1_CTRL);
	writel_relaxed(0, wdt->regs + APPLE_WDT_WD1_BITE_TIME);
	writel_relaxed(0, wdt->regs + APPLE_WDT_WD1_CUR_TIME);

	/*
	 * Flush writes and then wait for the SoC to reset. Even though the
	 * reset is queued almost immediately experiments have shown that it
	 * can take up to ~120-125ms until the SoC is actually reset. Just
	 * wait 150ms here to be safe.
	 */
	(void)readl(wdt->regs + APPLE_WDT_WD1_CUR_TIME);
	mdelay(150);

	return 0;
}

static const struct watchdog_ops apple_wdt_ops = {
	.owner = THIS_MODULE,
	.start = apple_wdt_start,
	.stop = apple_wdt_stop,
	.ping = apple_wdt_ping,
	.set_timeout = apple_wdt_set_timeout,
	.get_timeleft = apple_wdt_get_timeleft,
	.restart = apple_wdt_restart,
};

/*
 * WD0 sits in the always-on domain and its 32-bit counter keeps running across
 * CPU power-down and suspend-to-idle (~179 s range at 24 MHz). Multiplex its
 * bark interrupt between the tick-broadcast clockevent (which wakes CPUs from
 * deep idle states where the per-CPU arch timer stops) and the optional
 * alarm-only RTC device.
 */
static void apple_wdt_wd0_program_locked(struct apple_wdt *wdt, u32 ce_ticks)
{
	bool arm = false;
	u64 ticks = U32_MAX;

	writel_relaxed(APPLE_WDT_CTRL_IRQ_STATUS, wdt->regs + APPLE_WDT_WD0_CTRL);

#ifdef CONFIG_GENERIC_CLOCKEVENTS
	if (ce_ticks && !wdt->alarm_enabled) {
		writel_relaxed(ce_ticks, wdt->regs + APPLE_WDT_WD0_BARK_TIME);
		writel_relaxed(0, wdt->regs + APPLE_WDT_WD0_CUR_TIME);
		writel(APPLE_WDT_CTRL_IRQ_EN | APPLE_WDT_CTRL_IRQ_STATUS,
		       wdt->regs + APPLE_WDT_WD0_CTRL);
		return;
	}

	if (wdt->ce_armed) {
		u64 t;

		if (ce_ticks) {
			t = ce_ticks;
		} else {
			u64 now = ktime_get_mono_fast_ns();
			u64 left_ns = wdt->ce_deadline_ns > now ?
				      wdt->ce_deadline_ns - now : 0;

			t = left_ns ?
			    mul_u64_u32_div(left_ns, wdt->clk_rate, NSEC_PER_SEC) : 1;
		}
		ticks = min_t(u64, ticks, clamp_t(u64, t, 1, U32_MAX));
		arm = true;
	}
#endif

	if (wdt->alarm_enabled) {
		s64 left_ns = wdt->alarm_time * NSEC_PER_SEC - ktime_get_real_fast_ns();
		u64 t = left_ns > 0 ?
			mul_u64_u32_div(left_ns, wdt->clk_rate, NSEC_PER_SEC) : 1;

		ticks = min_t(u64, ticks, clamp_t(u64, t, 1, U32_MAX));
		arm = true;
	}

	if (!arm)
		return;

	writel_relaxed(ticks, wdt->regs + APPLE_WDT_WD0_BARK_TIME);
	writel_relaxed(0, wdt->regs + APPLE_WDT_WD0_CUR_TIME);
	writel(APPLE_WDT_CTRL_IRQ_EN | APPLE_WDT_CTRL_IRQ_STATUS,
	       wdt->regs + APPLE_WDT_WD0_CTRL);
}

#ifdef CONFIG_GENERIC_CLOCKEVENTS
static int apple_wdt_ce_set_next_event(unsigned long delta,
				       struct clock_event_device *ce)
{
	struct apple_wdt *wdt = container_of(ce, struct apple_wdt, ce);
	u32 ticks = clamp_t(unsigned long, delta, 1, U32_MAX);
	unsigned long flags;

	raw_spin_lock_irqsave(&wdt->wd0_lock, flags);
	wdt->ce_armed = true;
	wdt->ce_deadline_ns = ktime_get_mono_fast_ns() +
			      mul_u64_u32_div(ticks, NSEC_PER_SEC, wdt->clk_rate);
	apple_wdt_wd0_program_locked(wdt, ticks);
	raw_spin_unlock_irqrestore(&wdt->wd0_lock, flags);

	return 0;
}

static int apple_wdt_ce_shutdown(struct clock_event_device *ce)
{
	struct apple_wdt *wdt = container_of(ce, struct apple_wdt, ce);
	unsigned long flags;

	raw_spin_lock_irqsave(&wdt->wd0_lock, flags);
	wdt->ce_armed = false;
	apple_wdt_wd0_program_locked(wdt, 0);
	raw_spin_unlock_irqrestore(&wdt->wd0_lock, flags);

	return 0;
}
#endif

static irqreturn_t apple_wdt_wd0_irq(int irq, void *data)
{
	struct apple_wdt *wdt = data;
	unsigned long flags;
	bool ce_fired = false;
	bool alarm_fired = false;

	raw_spin_lock_irqsave(&wdt->wd0_lock, flags);
	if (!(readl_relaxed(wdt->regs + APPLE_WDT_WD0_CTRL) & APPLE_WDT_CTRL_IRQ_STATUS)) {
		raw_spin_unlock_irqrestore(&wdt->wd0_lock, flags);
		return IRQ_NONE;
	}

	/* Clear status and mask IRQ before deciding what needs re-arming. */
	writel_relaxed(APPLE_WDT_CTRL_IRQ_STATUS, wdt->regs + APPLE_WDT_WD0_CTRL);

#ifdef CONFIG_GENERIC_CLOCKEVENTS
	if (wdt->ce_armed) {
		if (!wdt->alarm_enabled ||
		    ktime_get_mono_fast_ns() >= wdt->ce_deadline_ns) {
			wdt->ce_armed = false;
			ce_fired = true;
		}
	}
#endif

	if (wdt->alarm_enabled &&
	    ktime_get_real_fast_ns() >= wdt->alarm_time * NSEC_PER_SEC) {
		wdt->alarm_enabled = false;
		alarm_fired = true;
	}

	if (
#ifdef CONFIG_GENERIC_CLOCKEVENTS
	    wdt->ce_armed ||
#endif
	    wdt->alarm_enabled)
		apple_wdt_wd0_program_locked(wdt, 0);

	raw_spin_unlock_irqrestore(&wdt->wd0_lock, flags);

#ifdef CONFIG_GENERIC_CLOCKEVENTS
	if (ce_fired && wdt->ce.event_handler)
		wdt->ce.event_handler(&wdt->ce);
#endif

#if IS_ENABLED(CONFIG_RTC_CLASS)
	if (alarm_fired && wdt->rtc) {
		rtc_update_irq(wdt->rtc, 1, RTC_AF | RTC_IRQF);
		pm_wakeup_hard_event(wdt->dev);
	}
#endif

	return IRQ_HANDLED;
}

#if IS_ENABLED(CONFIG_RTC_CLASS)
static int apple_wdt_rtc_read_time(struct device *dev, struct rtc_time *tm)
{
	rtc_time64_to_tm(ktime_get_real_seconds(), tm);
	return 0;
}

static int apple_wdt_rtc_read_alarm(struct device *dev, struct rtc_wkalrm *alrm)
{
	struct apple_wdt *wdt = dev_get_drvdata(dev);
	unsigned long flags;

	raw_spin_lock_irqsave(&wdt->wd0_lock, flags);
	rtc_time64_to_tm(wdt->alarm_time, &alrm->time);
	alrm->enabled = wdt->alarm_enabled;
	raw_spin_unlock_irqrestore(&wdt->wd0_lock, flags);

	return 0;
}

static int apple_wdt_rtc_set_alarm(struct device *dev, struct rtc_wkalrm *alrm)
{
	struct apple_wdt *wdt = dev_get_drvdata(dev);
	unsigned long flags;

	raw_spin_lock_irqsave(&wdt->wd0_lock, flags);
	wdt->alarm_time = rtc_tm_to_time64(&alrm->time);
	wdt->alarm_enabled = alrm->enabled;
	apple_wdt_wd0_program_locked(wdt, 0);
	raw_spin_unlock_irqrestore(&wdt->wd0_lock, flags);

	return 0;
}

static int apple_wdt_rtc_alarm_irq_enable(struct device *dev, unsigned int enabled)
{
	struct apple_wdt *wdt = dev_get_drvdata(dev);
	unsigned long flags;

	raw_spin_lock_irqsave(&wdt->wd0_lock, flags);
	wdt->alarm_enabled = enabled;
	apple_wdt_wd0_program_locked(wdt, 0);
	raw_spin_unlock_irqrestore(&wdt->wd0_lock, flags);

	return 0;
}

static const struct rtc_class_ops apple_wdt_rtc_ops = {
	.read_time = apple_wdt_rtc_read_time,
	.read_alarm = apple_wdt_rtc_read_alarm,
	.set_alarm = apple_wdt_rtc_set_alarm,
	.alarm_irq_enable = apple_wdt_rtc_alarm_irq_enable,
};

static int apple_wdt_rtc_register(struct apple_wdt *wdt, struct device *dev)
{
	int ret;

	/*
	 * Only with an rtc alias: the alarm device then gets a fixed number
	 * and never takes rtc0 from the RTC that holds the time of day.
	 */
	if (of_alias_get_id(dev->of_node, "rtc") < 0)
		return 0;

	wdt->rtc = devm_rtc_allocate_device(dev);
	if (IS_ERR(wdt->rtc))
		return PTR_ERR(wdt->rtc);
	wdt->rtc->ops = &apple_wdt_rtc_ops;
	/* Alarm times are compared in nanoseconds of CLOCK_REALTIME. */
	wdt->rtc->range_max = KTIME_SEC_MAX - 1;
	clear_bit(RTC_FEATURE_UPDATE_INTERRUPT, wdt->rtc->features);

	ret = devm_device_init_wakeup(dev);
	if (ret)
		return ret;

	return devm_rtc_register_device(wdt->rtc);
}
#else
static int apple_wdt_rtc_register(struct apple_wdt *wdt, struct device *dev)
{
	return 0;
}
#endif

static int apple_wdt_wd0_init(struct apple_wdt *wdt, struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	int irq, ret;

	irq = platform_get_irq_optional(pdev, 0);
	if (irq < 0)
		return 0;

	if (readl_relaxed(wdt->regs + APPLE_WDT_WD0_CTRL) & APPLE_WDT_CTRL_RESET_EN) {
		dev_info(dev, "WD0 armed to reset, skipping broadcast timer and wake alarm\n");
		return 0;
	}

	raw_spin_lock_init(&wdt->wd0_lock);
	writel(APPLE_WDT_CTRL_IRQ_STATUS, wdt->regs + APPLE_WDT_WD0_CTRL);

	/*
	 * Kept enabled through suspend: needed for always-on tick broadcast
	 * and wake alarm handling.
	 */
	ret = devm_request_irq(dev, irq, apple_wdt_wd0_irq,
			       IRQF_TIMER | IRQF_NOBALANCING | IRQF_NO_SUSPEND,
			       dev_name(dev), wdt);
	if (ret)
		return ret;

#ifdef CONFIG_GENERIC_CLOCKEVENTS
	/*
	 * Do not set CLOCK_EVT_FEAT_DYNIRQ: Apple AIC does not implement
	 * .irq_set_affinity(). Pin module while a clockevent is registered
	 * because clockevents cannot be unregistered.
	 */
	if (try_module_get(THIS_MODULE)) {
		wdt->ce.name = "apple-wdt";
		wdt->ce.features = CLOCK_EVT_FEAT_ONESHOT;
		wdt->ce.rating = 350;
		wdt->ce.cpumask = cpu_possible_mask;
		wdt->ce.irq = irq;
		wdt->ce.set_next_event = apple_wdt_ce_set_next_event;
		wdt->ce.set_state_shutdown = apple_wdt_ce_shutdown;
		wdt->ce.set_state_oneshot_stopped = apple_wdt_ce_shutdown;
		clockevents_config_and_register(&wdt->ce, wdt->clk_rate,
						0x100, U32_MAX);
	}
#endif

	ret = apple_wdt_rtc_register(wdt, dev);
	if (ret)
		dev_warn(dev, "no wake alarm: %d\n", ret);

	return 0;
}

static const struct watchdog_info apple_wdt_info = {
	.identity = "Apple SoC Watchdog",
	.options = WDIOF_MAGICCLOSE | WDIOF_KEEPALIVEPING | WDIOF_SETTIMEOUT,
};

static int apple_wdt_probe(struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	struct apple_wdt *wdt;
	struct clk *clk;
	u32 wdt_ctrl;
	int ret;

	wdt = devm_kzalloc(dev, sizeof(*wdt), GFP_KERNEL);
	if (!wdt)
		return -ENOMEM;

	wdt->regs = devm_platform_ioremap_resource(pdev, 0);
	if (IS_ERR(wdt->regs))
		return PTR_ERR(wdt->regs);

	clk = devm_clk_get_enabled(dev, NULL);
	if (IS_ERR(clk))
		return PTR_ERR(clk);
	wdt->clk_rate = clk_get_rate(clk);
	if (!wdt->clk_rate)
		return -EINVAL;

	platform_set_drvdata(pdev, wdt);
	wdt->dev = dev;

	wdt->wdd.ops = &apple_wdt_ops;
	wdt->wdd.info = &apple_wdt_info;
	wdt->wdd.max_hw_heartbeat_ms = U32_MAX / wdt->clk_rate * 1000;
	wdt->wdd.timeout = APPLE_WDT_TIMEOUT_DEFAULT;

	wdt_ctrl = readl_relaxed(wdt->regs + APPLE_WDT_WD1_CTRL);
	if (wdt_ctrl & APPLE_WDT_CTRL_RESET_EN)
		set_bit(WDOG_HW_RUNNING, &wdt->wdd.status);

	watchdog_init_timeout(&wdt->wdd, 0, dev);
	apple_wdt_set_timeout(&wdt->wdd, wdt->wdd.timeout);
	watchdog_stop_on_unregister(&wdt->wdd);
	watchdog_set_restart_priority(&wdt->wdd, 128);

	ret = devm_watchdog_register_device(dev, &wdt->wdd);
	if (ret)
		return ret;

	ret = apple_wdt_wd0_init(wdt, pdev);
	if (ret)
		dev_warn(dev, "no WD0 timer/alarm: %d\n", ret);

	return 0;
}

static int apple_wdt_resume(struct device *dev)
{
	struct apple_wdt *wdt = dev_get_drvdata(dev);

	if (watchdog_active(&wdt->wdd) || watchdog_hw_running(&wdt->wdd))
		apple_wdt_start(&wdt->wdd);

	return 0;
}

static int apple_wdt_suspend(struct device *dev)
{
	struct apple_wdt *wdt = dev_get_drvdata(dev);

	if (watchdog_active(&wdt->wdd) || watchdog_hw_running(&wdt->wdd))
		apple_wdt_stop(&wdt->wdd);

	return 0;
}

static DEFINE_SIMPLE_DEV_PM_OPS(apple_wdt_pm_ops, apple_wdt_suspend, apple_wdt_resume);

static const struct of_device_id apple_wdt_of_match[] = {
	{ .compatible = "apple,t8103-wdt" },
	{ .compatible = "apple,wdt" },
	{},
};
MODULE_DEVICE_TABLE(of, apple_wdt_of_match);

static struct platform_driver apple_wdt_driver = {
	.driver = {
		.name = "apple-watchdog",
		.of_match_table = apple_wdt_of_match,
		.pm = pm_sleep_ptr(&apple_wdt_pm_ops),
		.suppress_bind_attrs = true,
	},
	.probe = apple_wdt_probe,
};
module_platform_driver(apple_wdt_driver);

MODULE_DESCRIPTION("Apple SoC watchdog driver");
MODULE_AUTHOR("Sven Peter <sven@svenpeter.dev>");
MODULE_LICENSE("Dual MIT/GPL");
