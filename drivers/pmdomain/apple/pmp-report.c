// SPDX-License-Identifier: GPL-2.0-only OR MIT
/*
 * Apple SoC PMP power state reporting driver
 *
 * Copyright The Asahi Linux Contributors
 */

#include <linux/bitops.h>
#include <linux/iopoll.h>
#include <linux/mfd/syscon.h>
#include <linux/module.h>
#include <linux/overflow.h>
#include <linux/of.h>
#include <linux/of_address.h>
#include <linux/of_platform.h>
#include <linux/platform_device.h>
#include <linux/pm_domain.h>
#include <linux/pm_runtime.h>
#include <linux/regmap.h>
#include <linux/unaligned.h>
#include <linux/workqueue.h>
#include <linux/jiffies.h>
#include <linux/soc/apple/pmp-report.h>

#include "pmp-cpu-vote.h"

#define PMP_REPORT_READY 0x1
#define PMP_READY_WAIT_MS 120000

/* PTD driver version 1 soc-device records, transferred unchanged from ADT. */
#define PMP_SOC_DEVICE_SIZE 0x7c
#define PMP_SOC_DEVICE_FLAGS_OFFSET 8
#define PMP_SOC_DEVICE_ACK BIT(1)

/* PTD read records contain a value and a hardware stamp. The update window
 * packs only the values. These strides are independently visible in the
 * existing T6000/T6020/T8112 layouts below.
 */
#define PMP_PTD_READ_STRIDE 16
#define PMP_PTD_WRITE_STRIDE 8
#define PMP_PTD_WRITE_WINDOW 0x10000

struct apple_pmp_ptd_range {
	__le32 id;
	__le32 start;
	__le32 count;
	__le32 flags;
	char name[16];
};
static_assert(sizeof(struct apple_pmp_ptd_range) == 32);

struct apple_pmp_report_offsets {
	u32 tgt_read;
	u32 tgt_write;
	u32 actual;
	u32 status;
	bool finalize_after_ready;
	bool has_event_config;
};

struct apple_pmp_report {
	struct device *dev;
	const struct apple_pmp_report_offsets *offsets;
	struct apple_pmp_report_offsets ptd_offsets;
	void __iomem *base;
	struct regmap *event_map;
	u32 event_off;
	struct apple_pmp_cpu_vote *cpu_vote;
	struct delayed_work finalize_work;
	struct delayed_work resume_work;
	unsigned long probed;
	unsigned long resume_started;
	spinlock_t lock;
	u64 valid_mask;
	u64 ack_mask;
	u64 saved_tgt;
	bool suspended;
};

static int apple_pmp_report_read_device_flags(struct apple_pmp_report *rep)
{
	struct device *dev = rep->dev;
	struct device_node *pmp;
	const u8 *table, *version;
	unsigned int count, i;
	bool id_mapped;
	int len, ret = 0;

	/* Preserve the established behaviour of trees without this metadata. */
	rep->valid_mask = ~0ULL;
	rep->ack_mask = ~0ULL;
	if (!of_property_present(dev->of_node, "apple,pmp"))
		return 0;

	pmp = of_parse_phandle(dev->of_node, "apple,pmp", 0);
	if (!pmp)
		return dev_err_probe(dev, -EINVAL, "invalid PMP reference\n");
	/* A boot without optional PMP firmware still uses the ready-bit check. */
	if (!of_device_is_available(pmp) &&
	    !of_property_present(pmp, "apple,tunable-soc-device"))
		goto out;

	version = of_get_property(pmp, "apple,tunable-ptd-driver-version", &len);
	if (!version || len != sizeof(u32) || get_unaligned_le32(version) != 1) {
		ret = dev_err_probe(dev, -EINVAL, "unsupported PMP device table version\n");
		goto out;
	}

	table = of_get_property(pmp, "apple,tunable-soc-device", &len);
	if (!table || len <= 0 || len % PMP_SOC_DEVICE_SIZE ||
	    len / PMP_SOC_DEVICE_SIZE > 64) {
		ret = dev_err_probe(dev, -EINVAL, "invalid PMP device table\n");
		goto out;
	}

	/* Only T8132 has been validated with one-based firmware IDs.
	 * Preserve the table-position contract used by other report layouts.
	 */
	id_mapped = of_device_is_compatible(dev->of_node,
					  "apple,t8132-pmp-v2-report");
	count = len / PMP_SOC_DEVICE_SIZE;
	rep->valid_mask = 0;
	rep->ack_mask = 0;
	for (i = 0; i < count; i++) {
		u32 id = id_mapped ?
			get_unaligned_le32(table + i * PMP_SOC_DEVICE_SIZE) : i + 1;
		u32 flags = get_unaligned_le32(table + i * PMP_SOC_DEVICE_SIZE +
					     PMP_SOC_DEVICE_FLAGS_OFFSET);

		/* T8132 records are not ordered by their one-based IDs. */
		if (!id || id > 64 || (rep->valid_mask & BIT_ULL(id - 1))) {
			ret = dev_err_probe(dev, -EINVAL,
					    "invalid PMP device ID %u\n", id);
			goto out;
		}
		rep->valid_mask |= BIT_ULL(id - 1);
		if (flags & PMP_SOC_DEVICE_ACK)
			rep->ack_mask |= BIT_ULL(id - 1);
	}

	dev_dbg(dev, "%u PMP records, acknowledgement mask %#llx\n", count, rep->ack_mask);
out:
	of_node_put(pmp);
	return ret;
}
struct apple_pmp_cpu_vote *apple_pmp_report_cpu_vote(struct device *dev)
{
	struct apple_pmp_report *rep = dev_get_drvdata(dev);

	return rep ? rep->cpu_vote : NULL;
}

int apple_pmp_report_wait_ready(struct device *dev, unsigned long timeout_us)
{
	struct apple_pmp_report *rep = dev_get_drvdata(dev);
	u64 status;

	if (!rep)
		return -EPROBE_DEFER;
	return readq_poll_timeout(rep->base + rep->offsets->status, status,
				 status & PMP_REPORT_READY, 1000, timeout_us);
}
EXPORT_SYMBOL_GPL(apple_pmp_report_wait_ready);

int apple_pmp_report_snapshot(struct device *dev, u64 *target, u64 *actual, u64 *status)
{
	struct apple_pmp_report *rep = dev_get_drvdata(dev);

	if (!rep)
		return -EPROBE_DEFER;
	*target = readq(rep->base + rep->offsets->tgt_read);
	*actual = readq(rep->base + rep->offsets->actual);
	*status = readq(rep->base + rep->offsets->status);
	return 0;
}
EXPORT_SYMBOL_GPL(apple_pmp_report_snapshot);


static void apple_pmp_report_finalize_work(struct work_struct *work)
{
	struct apple_pmp_report *rep =
		container_of(to_delayed_work(work), struct apple_pmp_report,
			     finalize_work);
	u64 actual, status, target;
	unsigned long flags;
	int ret;

	status = readq(rep->base + rep->offsets->status);
	if (!(status & PMP_REPORT_READY)) {
		/* PMP may never start (apple_pmp.enable=0): stop polling. */
		if (time_after(jiffies, rep->probed + msecs_to_jiffies(PMP_READY_WAIT_MS))) {
			dev_warn(rep->dev,
				 "PMP not ready after %u ms; not finalizing (expected with apple_pmp.enable=0)\n",
				 PMP_READY_WAIT_MS);
			return;
		}
		schedule_delayed_work(&rep->finalize_work, msecs_to_jiffies(1));
		return;
	}

	if (!rep->offsets->finalize_after_ready) {
		apple_pmp_cpu_vote_start(rep->cpu_vote);
		return;
	}

	/* Native T8132 stages event channel 5 before asking PMP to enable its
	 * post-ready report bit.  The other three channels are enabled only
	 * after PMP acknowledges the request. */
	if (rep->event_map)
		regmap_update_bits(rep->event_map, rep->event_off + 0x20,
				   BIT(2), BIT(2));

	spin_lock_irqsave(&rep->lock, flags);
	target = readq(rep->base + rep->offsets->tgt_read) | BIT_ULL(12);
	writeq(target, rep->base + rep->offsets->tgt_write);
	spin_unlock_irqrestore(&rep->lock, flags);

	ret = readq_poll_timeout(rep->base + rep->offsets->actual, actual,
				 actual & BIT_ULL(12), 10, 500000);
	dev_info(rep->dev,
		 "post-ready enable bit 12: target=%#llx actual=%#llx ret=%d\n",
		 target, actual, ret);
	if (ret)
		return;

	if (rep->event_map) {
		regmap_update_bits(rep->event_map, rep->event_off + 0x00,
				   BIT(2), BIT(2));
		regmap_update_bits(rep->event_map, rep->event_off + 0x04,
				   BIT(2), BIT(2));
		regmap_update_bits(rep->event_map, rep->event_off + 0x08,
				   BIT(2), BIT(2));
	}

	/* Native 26.6 drops the boot-time bit 18 vote after bit 12 is live. */
	spin_lock_irqsave(&rep->lock, flags);
	target = readq(rep->base + rep->offsets->tgt_read) & ~BIT_ULL(18);
	writeq(target, rep->base + rep->offsets->tgt_write);
	spin_unlock_irqrestore(&rep->lock, flags);

	ret = readq_poll_timeout(rep->base + rep->offsets->actual, actual,
				 !(actual & BIT_ULL(18)), 10, 500000);
	dev_info(rep->dev,
		 "post-ready disable bit 18: target=%#llx actual=%#llx ret=%d\n",
		 target, actual, ret);
	if (rep->event_map)
		regmap_update_bits(rep->event_map, rep->event_off + 0x20,
				   BIT(2), 0);
	if (!ret)
		apple_pmp_cpu_vote_start(rep->cpu_vote);
}

static int apple_pmp_report_ptd_offsets(struct apple_pmp_report *rep,
				       resource_size_t size)
{
	struct device_node *pmp __free(device_node) =
		of_parse_phandle(rep->dev->of_node, "apple,pmp", 0);
	const struct apple_pmp_ptd_range *ranges;
	struct platform_device *supplier;
	struct device_link *link;
	bool status = false, request = false, ack = false;
	int len;

	if (!pmp)
		return dev_err_probe(rep->dev, -EINVAL, "missing apple,pmp supplier\n");
	supplier = of_find_device_by_node(pmp);
	if (!supplier)
		return -EPROBE_DEFER;
	if (!device_is_bound(&supplier->dev)) {
		put_device(&supplier->dev);
		return -EPROBE_DEFER;
	}
	link = device_link_add(rep->dev, &supplier->dev, DL_FLAG_AUTOREMOVE_CONSUMER);
	put_device(&supplier->dev);
	if (!link)
		return -ENOMEM;
	ranges = of_get_property(pmp, "apple,tunable-ptd-range", &len);
	if (!ranges || len <= 0 || len % sizeof(*ranges))
		return dev_err_probe(rep->dev, -EINVAL, "invalid PMP PTD descriptors\n");

	for (int i = 0; i < len / sizeof(*ranges); i++) {
		u32 start = le32_to_cpu(ranges[i].start);
		u32 offset, update;

		if (!le32_to_cpu(ranges[i].count) ||
		    check_mul_overflow(start, PMP_PTD_READ_STRIDE, &offset) ||
		    check_mul_overflow(start, PMP_PTD_WRITE_STRIDE, &update) ||
		    check_add_overflow(update, PMP_PTD_WRITE_WINDOW, &update) ||
		    size < sizeof(u64) || offset > size - sizeof(u64) ||
		    update > size - sizeof(u64))
			return dev_err_probe(rep->dev, -EINVAL, "PTD range outside resource\n");

		if (!strncmp(ranges[i].name, "PMP-STATUS", sizeof(ranges[i].name))) {
			rep->ptd_offsets.status = offset;
			status = true;
		} else if (!strncmp(ranges[i].name, "SOC-DEV-PS-REQ", sizeof(ranges[i].name))) {
			rep->ptd_offsets.tgt_read = offset;
			rep->ptd_offsets.tgt_write = update;
			request = true;
		} else if (!strncmp(ranges[i].name, "SOC-DEV-PS-ACK", sizeof(ranges[i].name))) {
			rep->ptd_offsets.actual = offset;
			ack = true;
		}
	}
	if (!status || !request || !ack)
		return dev_err_probe(rep->dev, -EINVAL, "missing PMP power-state PTD range\n");
	rep->offsets = &rep->ptd_offsets;
	dev_info(rep->dev, "PTD power request %#x/%#x, ack %#x, status %#x\n",
		 rep->offsets->tgt_read, rep->offsets->tgt_write,
		 rep->offsets->actual, rep->offsets->status);
	return 0;
}

static void apple_pmp_report_resume_work(struct work_struct *work);

static int apple_pmp_report_probe(struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	struct device_node *np = dev->of_node;
	struct apple_pmp_report *rep;
	struct resource *res;
	int ret;

	rep = devm_kzalloc(dev, sizeof(*rep), GFP_KERNEL);
	if (!rep)
		return -ENOMEM;

	spin_lock_init(&rep->lock);
	rep->dev = dev;
	rep->probed = jiffies;
	rep->base = devm_platform_get_and_ioremap_resource(pdev, 0, &res);
	if (IS_ERR(rep->base))
		return PTR_ERR(rep->base);
	rep->offsets = of_device_get_match_data(dev);
	if (!rep->offsets) {
		u64 status;

		ret = apple_pmp_report_ptd_offsets(rep, resource_size(res));
		if (ret)
			return ret;
		ret = readq_poll_timeout(rep->base + rep->offsets->status, status,
					status & PMP_REPORT_READY, 100, 10000000);
		if (ret)
			return dev_err_probe(dev, ret, "PMP firmware did not become ready\n");
	}
	if (rep->offsets->has_event_config ||
	    of_property_present(np, "apple,pmgr-events")) {
		rep->event_map = syscon_regmap_lookup_by_phandle_args(
			np, "apple,pmgr-events", 1, &rep->event_off);
		if (IS_ERR(rep->event_map))
			return dev_err_probe(dev, PTR_ERR(rep->event_map),
					     "failed to look up apple,pmgr-events\n");
	}
	ret = apple_pmp_report_read_device_flags(rep);
	if (ret)
		return ret;
	rep->cpu_vote = apple_pmp_cpu_vote_probe(pdev, rep->event_map, rep->event_off);
	if (IS_ERR(rep->cpu_vote))
		return PTR_ERR(rep->cpu_vote);
	dev_set_drvdata(dev, rep);
	ret = of_platform_populate(np, NULL, NULL, dev);
	if (ret)
		return dev_err_probe(dev, ret, "failed to create child devices\n");

	INIT_DELAYED_WORK(&rep->resume_work, apple_pmp_report_resume_work);
	if (rep->offsets->finalize_after_ready || rep->cpu_vote) {
		INIT_DELAYED_WORK(&rep->finalize_work, apple_pmp_report_finalize_work);
		schedule_delayed_work(&rep->finalize_work, 0);
	}

	return 0;
}

static void apple_pmp_report_remove(struct platform_device *pdev)
{
	struct apple_pmp_report *rep = platform_get_drvdata(pdev);

	cancel_delayed_work_sync(&rep->resume_work);
	if (rep->offsets->finalize_after_ready || rep->cpu_vote)
		cancel_delayed_work_sync(&rep->finalize_work);
	apple_pmp_cpu_vote_stop(rep->cpu_vote);
	of_platform_depopulate(&pdev->dev);
}

/* J700 native ptd-range request/ack/status data, not a new PMP protocol. */
static const struct apple_pmp_report_offsets apple_pmp_offsets_t8140 = {
	.tgt_read = 0x1880,
	.tgt_write = 0x10c40,
	.actual = 0x18c0,
	.status = 0x10,
};
static void apple_pmp_report_shutdown(struct platform_device *pdev)
{
	struct apple_pmp_report *rep = platform_get_drvdata(pdev);

	cancel_delayed_work_sync(&rep->resume_work);
	if (rep->offsets->finalize_after_ready || rep->cpu_vote)
		cancel_delayed_work_sync(&rep->finalize_work);
	apple_pmp_cpu_vote_stop(rep->cpu_vote);
}

static const struct apple_pmp_report_offsets apple_pmp_offsets_t600x = {
	.tgt_read = 0xf80,
	.tgt_write = 0x107c0,
	.actual = 0x1000,
	.status = 0x10,
};

static const struct apple_pmp_report_offsets apple_pmp_offsets_t602x = {
	.tgt_read = 0x2000,
	.tgt_write = 0x11000,
	.actual = 0x2080,
	.status = 0x10,
};

static const struct apple_pmp_report_offsets apple_pmp_offsets_t6030 = {
	.tgt_read = 0x1180,
	.tgt_write = 0x108c0,
	.actual = 0x11c0,
	.status = 0x10,
};

static const struct apple_pmp_report_offsets apple_pmp_offsets_t8112 = {
	.tgt_read = 0xa00,
	.tgt_write = 0x10500,
	.actual = 0xa40,
	.status = 0x10,
};

static const struct apple_pmp_report_offsets apple_pmp_offsets_t8122 = {
	.tgt_read = 0x1000,
	.tgt_write = 0x10800,
	.actual = 0x1080,
	.status = 0x10,
};

/* Native T6041 report accesses: the read bank expands each PTD entry
 * to 16 bytes, while the update bank uses 8 bytes per entry.
 */
static const struct apple_pmp_report_offsets apple_pmp_offsets_t6041 = {
	.tgt_read = 0x1e00,
	.tgt_write = 0x10f00,
	.actual = 0x1e80,
	.status = 0x10,
};

static const struct apple_pmp_report_offsets apple_pmp_offsets_t8132 = {
	.tgt_read = 0x1880,
	.tgt_write = 0x10c40,
	.actual = 0x1900,
	.status = 0x10,
	.finalize_after_ready = true,
	.has_event_config = true,
};

static const struct of_device_id apple_pmp_report_of_match[] = {
	{ .compatible = "apple,t6050-pmp-v2-report" },
	{ .compatible = "apple,t8142-pmp-v2-report" },
	{ .compatible = "apple,t8132-pmp-v2-report", .data = &apple_pmp_offsets_t8132 },
	{ .compatible = "apple,t8140-pmp-v2-report", .data = &apple_pmp_offsets_t8140 },
	{ .compatible = "apple,t6041-pmp-v2-report", .data = &apple_pmp_offsets_t6041 },
	{ .compatible = "apple,t6000-pmp-v2-report", .data = &apple_pmp_offsets_t600x },
	{ .compatible = "apple,t6020-pmp-v2-report", .data = &apple_pmp_offsets_t602x },
	{ .compatible = "apple,t6030-pmp-v2-report", .data = &apple_pmp_offsets_t6030 },
	{ .compatible = "apple,t8112-pmp-v2-report", .data = &apple_pmp_offsets_t8112 },
	{ .compatible = "apple,t8122-pmp-v2-report", .data = &apple_pmp_offsets_t8122 },
	{}
};

static void apple_pmp_report_finish_resume(struct apple_pmp_report *rep, bool ready)
{
	u64 tgt, actual = 0, want_ack;
	unsigned long flags;

	spin_lock_irqsave(&rep->lock, flags);
	if (!rep->suspended) {
		spin_unlock_irqrestore(&rep->lock, flags);
		return;
	}
	tgt = rep->saved_tgt;
	rep->suspended = false;
	writeq(tgt, rep->base + rep->offsets->tgt_write);
	spin_unlock_irqrestore(&rep->lock, flags);

	want_ack = tgt & rep->ack_mask;
	if (ready && want_ack) {
		readq_poll_timeout(rep->base + rep->offsets->actual, actual,
				   (actual & want_ack) == want_ack, 1000, 500000);
	}
	apple_pmp_cpu_vote_resume(rep->cpu_vote);
}

static void apple_pmp_report_resume_work(struct work_struct *work)
{
	struct apple_pmp_report *rep =
		container_of(to_delayed_work(work), struct apple_pmp_report,
			     resume_work);
	u64 status = readq(rep->base + rep->offsets->status);

	if (!(status & PMP_REPORT_READY)) {
		if (time_before(jiffies, rep->resume_started + msecs_to_jiffies(5000))) {
			schedule_delayed_work(&rep->resume_work, msecs_to_jiffies(2));
			return;
		}
		dev_warn(rep->dev, "PMP report resume: PMP not ready (status=%#llx)\n",
			 status);
		apple_pmp_report_finish_resume(rep, false);
		return;
	}

	apple_pmp_report_finish_resume(rep, true);
}

static int apple_pmp_report_suspend_late(struct device *dev)
{
	struct apple_pmp_report *rep = dev_get_drvdata(dev);
	unsigned long flags;

	cancel_delayed_work_sync(&rep->resume_work);
	apple_pmp_cpu_vote_suspend(rep->cpu_vote);
	spin_lock_irqsave(&rep->lock, flags);
	if (!rep->suspended) {
		rep->saved_tgt = readq(rep->base + rep->offsets->tgt_read);
		rep->suspended = true;
	}
	spin_unlock_irqrestore(&rep->lock, flags);
	return 0;
}

static int apple_pmp_report_resume_early(struct device *dev)
{
	struct apple_pmp_report *rep = dev_get_drvdata(dev);
	u64 status = readq(rep->base + rep->offsets->status);

	if (status & PMP_REPORT_READY)
		apple_pmp_report_finish_resume(rep, true);

	return 0;
}

static void apple_pmp_report_complete(struct device *dev)
{
	struct apple_pmp_report *rep = dev_get_drvdata(dev);
	unsigned long flags;
	bool pending;

	spin_lock_irqsave(&rep->lock, flags);
	pending = rep->suspended;
	spin_unlock_irqrestore(&rep->lock, flags);
	if (!pending)
		return;

	/*
	 * PMP cold-boot after S2R takes ~960 ms before PMP_REPORT_READY goes
	 * high. Wait until dpm_complete() to restore saved_tgt so PMP never
	 * receives report votes while consumer PMGR domains are still mid-resume.
	 */
	if (readq(rep->base + rep->offsets->status) & PMP_REPORT_READY) {
		apple_pmp_report_finish_resume(rep, true);
		return;
	}

	rep->resume_started = jiffies;
	schedule_delayed_work(&rep->resume_work, msecs_to_jiffies(2));
}

static const struct dev_pm_ops apple_pmp_report_pm_ops = {
	LATE_SYSTEM_SLEEP_PM_OPS(apple_pmp_report_suspend_late,
				 apple_pmp_report_resume_early)
	.complete = pm_sleep_ptr(apple_pmp_report_complete),
};

static struct platform_driver apple_pmp_report_driver = {
	.probe = apple_pmp_report_probe,
	.remove = apple_pmp_report_remove,
	.shutdown = apple_pmp_report_shutdown,
	.driver = {
		.name = "apple-pmp-report",
		.of_match_table = apple_pmp_report_of_match,
		.pm = pm_sleep_ptr(&apple_pmp_report_pm_ops),
	},
};

struct apple_pmp_report_entry {
	struct device *dev;
	struct generic_pm_domain genpd;
	u32 id;
};

#define genpd_to_apple_pmp_report_entry(_genpd) \
	container_of(_genpd, struct apple_pmp_report_entry, genpd)

static int apple_pmp_report_set_state(struct generic_pm_domain *genpd, bool enable)
{
	struct apple_pmp_report_entry *ent = genpd_to_apple_pmp_report_entry(genpd);
	struct apple_pmp_report *rep = dev_get_drvdata(ent->dev->parent);
	u64 bit_val = BIT_ULL(ent->id);
	u64 val, old;
	int ret;
	unsigned long flags;

	spin_lock_irqsave(&rep->lock, flags);
	if (rep->suspended) {
		rep->saved_tgt &= ~bit_val;
		if (enable)
			rep->saved_tgt |= bit_val;
		spin_unlock_irqrestore(&rep->lock, flags);
		return 0;
	}
	old = val = readq(rep->base + rep->offsets->tgt_read);
	val &= ~bit_val;
	if (enable)
		val |= bit_val;
	writeq(val, rep->base + rep->offsets->tgt_write);
	spin_unlock_irqrestore(&rep->lock, flags);
	/* A notification-only record does not promise an acknowledgement. */
	if (!(rep->ack_mask & bit_val))
		return 0;
	val = readq(rep->base + rep->offsets->status);
	if ((val & PMP_REPORT_READY) == 0)
		return 0;
	ret = readq_poll_timeout_atomic(
		rep->base + rep->offsets->actual,
		val,
		!!(val & bit_val) == !!enable,
		100,
		50000);
	if (ret) {
		dev_err(ent->dev,
			"report %u %s timed out: target=%#llx actual=%#llx\n",
			ent->id, enable ? "on" : "off",
			readq(rep->base + rep->offsets->tgt_read), val);
		/* Restore this failed consumer's vote without changing other votes. */
		spin_lock_irqsave(&rep->lock, flags);
		val = readq(rep->base + rep->offsets->tgt_read);
		val = (val & ~bit_val) | (old & bit_val);
		writeq(val, rep->base + rep->offsets->tgt_write);
		spin_unlock_irqrestore(&rep->lock, flags);
	}
	return ret;
}

static int apple_pmp_report_entry_power_on(struct generic_pm_domain *genpd)
{
	return apple_pmp_report_set_state(genpd, true);
}

static int apple_pmp_report_entry_power_off(struct generic_pm_domain *genpd)
{
	return apple_pmp_report_set_state(genpd, false);
}

struct apple_pmp_idle_owner {
	struct apple_pmp_report_entry *entry;
	struct platform_device *pdev;
};

static void apple_pmp_idle_owner_release(void *data)
{
	struct apple_pmp_idle_owner *owner = data;
	struct generic_pm_domain *genpd = &owner->entry->genpd;
	unsigned long flags;

	pm_runtime_resume_and_get(&owner->pdev->dev);
	spin_lock_irqsave(&genpd->slock, flags);
	genpd->flags |= GENPD_FLAG_ALWAYS_ON;
	spin_unlock_irqrestore(&genpd->slock, flags);
	pm_runtime_disable(&owner->pdev->dev);
	pm_genpd_remove_device(&owner->pdev->dev);
	platform_device_unregister(owner->pdev);
}

struct device *devm_apple_pmp_report_idle_owner(struct device *dev,
					     struct device_node *node)
{
	struct apple_pmp_idle_owner *owner;
	struct platform_device *provider;
	struct apple_pmp_report_entry *ent;
	unsigned long flags;
	int ret;

	/* Air's unasserted report needs no new vote; preserve its policy. */
	if (!node || !of_property_read_bool(node, "apple,always-on"))
		return NULL;
	if (!of_device_is_compatible(node, "apple,t6000-pmp-v2-report-entry"))
		return ERR_PTR(-EINVAL);
	provider = of_find_device_by_node(node);
	if (!provider)
		return ERR_PTR(-EPROBE_DEFER);
	ent = platform_get_drvdata(provider);
	put_device(&provider->dev);
	if (!ent)
		return ERR_PTR(-EPROBE_DEFER);
	owner = devm_kzalloc(dev, sizeof(*owner), GFP_KERNEL);
	if (!owner)
		return ERR_PTR(-ENOMEM);
	owner->entry = ent;
	owner->pdev = platform_device_alloc("apple-dcpext-idle-vote", PLATFORM_DEVID_AUTO);
	if (!owner->pdev)
		return ERR_PTR(-ENOMEM);
	owner->pdev->dev.parent = ent->dev;
	ret = platform_device_add(owner->pdev);
	if (ret)
		goto put;
	ret = pm_genpd_add_device(&ent->genpd, &owner->pdev->dev);
	if (ret)
		goto del;
	pm_runtime_get_noresume(&owner->pdev->dev);
	ret = pm_runtime_set_active(&owner->pdev->dev);
	if (ret)
		goto detach;
	pm_runtime_enable(&owner->pdev->dev);
	/* An active registered consumer replaces ALWAYS_ON, under the genpd lock. */
	spin_lock_irqsave(&ent->genpd.slock, flags);
	ent->genpd.flags &= ~GENPD_FLAG_ALWAYS_ON;
	spin_unlock_irqrestore(&ent->genpd.slock, flags);
	ret = devm_add_action_or_reset(dev, apple_pmp_idle_owner_release, owner);
	return ret ? ERR_PTR(ret) : &owner->pdev->dev;
detach:
	pm_runtime_put_noidle(&owner->pdev->dev);
	pm_genpd_remove_device(&owner->pdev->dev);
del:
	platform_device_del(owner->pdev);
put:
	platform_device_put(owner->pdev);
	return ERR_PTR(ret);
}
EXPORT_SYMBOL_GPL(devm_apple_pmp_report_idle_owner);

static int apple_pmp_report_entry_probe(struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	struct device_node *node = dev->of_node;
	struct apple_pmp_report_entry *ent;
	struct apple_pmp_report *rep = dev_get_drvdata(dev->parent);
	int ret;
	const char *name;
	struct of_phandle_iterator it;
	bool always_on, boot_on;

	ent = devm_kzalloc(dev, sizeof(*ent), GFP_KERNEL);
	if (!ent)
		return -ENOMEM;

	ent->dev = dev;
	/* All report accesses use MMIO, a spinlock and atomic polling. This
	 * domain can therefore parent the IRQ-safe PMGR power-state domains.
	 */
	ent->genpd.flags |= GENPD_FLAG_IRQ_SAFE;

	ret = of_property_read_u32(node, "reg", &ent->id);
	if (ret)
		return dev_err_probe(dev, ret, "missing reg property\n");
	if (ent->id >= 64 || !(rep->valid_mask & BIT_ULL(ent->id)))
		return dev_err_probe(dev, -EINVAL, "report index outside PMP device table\n");

	ret = of_property_read_string(node, "label", &name);
	if (ret < 0)
		return dev_err_probe(dev, ret, "missing label property\n");

	always_on = of_property_read_bool(node, "apple,always-on");
	if (always_on)
		ent->genpd.flags |= GENPD_FLAG_ALWAYS_ON;
	/* Honor device_set_awake_path() from retained consumers across s2idle. */
	ent->genpd.flags |= GENPD_FLAG_ACTIVE_WAKEUP;
	/* Parent report domains must start on before adding powered children. */
	boot_on = always_on || of_property_read_bool(node, "apple,boot-on");

	ent->genpd.name = name;
	ent->genpd.power_on = apple_pmp_report_entry_power_on;
	ent->genpd.power_off = apple_pmp_report_entry_power_off;

	ret = pm_genpd_init(&ent->genpd, NULL, !boot_on);
	if (ret)
		return dev_err_probe(dev, ret, "pm_genpd_init failed\n");

	if (boot_on) {
		ret = apple_pmp_report_set_state(&ent->genpd, true);
		if (ret)
			goto err_remove_genpd;
	}

	ret = of_genpd_add_provider_simple(node, &ent->genpd);
	if (ret) {
		dev_err_probe(dev, ret, "of_genpd_add_provider_simple failed\n");
		goto err_remove_genpd;
	}

	of_for_each_phandle(&it, ret, node, "power-domains", "#power-domain-cells", -1) {
		struct of_phandle_args parent, child;

		parent.np = it.node;
		parent.args_count = of_phandle_iterator_args(&it, parent.args, MAX_PHANDLE_ARGS);
		child.np = node;
		child.args_count = 0;
		ret = of_genpd_add_subdomain(&parent, &child);

		if (ret == -EPROBE_DEFER) {
			of_node_put(parent.np);
			goto err_remove;
		} else if (ret < 0) {
			dev_err(dev, "failed to add to parent domain: %d (%s -> %s)\n",
				ret, it.node->name, node->name);
			of_node_put(parent.np);
			goto err_remove;
		}
	}

	pm_genpd_remove_device(dev);
	platform_set_drvdata(pdev, ent);

	return 0;
err_remove:
	of_genpd_del_provider(node);
err_remove_genpd:
	pm_genpd_remove(&ent->genpd);
	return ret;
}

static const struct of_device_id apple_pmp_report_entry_of_match[] = {
	{ .compatible = "apple,t6000-pmp-v2-report-entry" },
	{}
};

static struct platform_driver apple_pmp_report_entry_driver = {
	.probe = apple_pmp_report_entry_probe,
	.driver = {
		.name = "apple-pmp-report-entry",
		.of_match_table = apple_pmp_report_entry_of_match,
	},
};

MODULE_DEVICE_TABLE(of, apple_pmp_report_of_match);
MODULE_DEVICE_TABLE(of, apple_pmp_report_entry_of_match);

static int __init apple_pmp_report_init(void)
{
	platform_driver_register(&apple_pmp_report_entry_driver);
	platform_driver_register(&apple_pmp_report_driver);
	return 0;
}

static void __exit apple_pmp_report_exit(void)
{
	platform_driver_unregister(&apple_pmp_report_entry_driver);
	platform_driver_unregister(&apple_pmp_report_driver);
}

module_init(apple_pmp_report_init);
module_exit(apple_pmp_report_exit);

MODULE_DESCRIPTION("PMP power state reporting driver for Apple SoCs");
MODULE_LICENSE("Dual MIT/GPL");
