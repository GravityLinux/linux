// SPDX-License-Identifier: GPL-2.0-only OR MIT
/*
 * Apple SMC RTC driver
 * Copyright The Asahi Linux Contributors
 */

#include <linux/bitops.h>
#include <linux/mfd/macsmc.h>
#include <linux/module.h>
#include <linux/nvmem-consumer.h>
#include <linux/of.h>
#include <linux/platform_device.h>
#include <linux/rtc.h>
#include <linux/slab.h>
#include <linux/unaligned.h>

/* 48-bit RTC */
#define RTC_BYTES 6
#define RTC_BITS (8 * RTC_BYTES)

/* 32768 Hz clock */
#define RTC_SEC_SHIFT 15

#define ABBEY_RTC_CTRL_ENABLE      BIT(0)
#define ABBEY_RTC_CTRL_ALARM_EVENT BIT(1)
#define ABBEY_RTC_CTRL_ALARM_EN    BIT(6)

struct macsmc_rtc {
	struct device *dev;
	struct apple_smc *smc;
	struct rtc_device *rtc_dev;
	struct nvmem_cell *rtc_offset;
	struct nvmem_cell *rtc_ctrl;
	struct nvmem_cell *rtc_counter;
	struct nvmem_cell *rtc_alarm;
};

static int macsmc_rtc_get_time(struct device *dev, struct rtc_time *tm)
{
	struct macsmc_rtc *rtc = dev_get_drvdata(dev);
	u64 ctr = 0, off = 0;
	time64_t now;
	void *p_off;
	size_t len;
	int ret;

	ret = apple_smc_read(rtc->smc, SMC_KEY(CLKM), &ctr, RTC_BYTES);
	if (ret < 0)
		return ret;
	if (ret != RTC_BYTES)
		return -EIO;

	p_off = nvmem_cell_read(rtc->rtc_offset, &len);
	if (IS_ERR(p_off))
		return PTR_ERR(p_off);
	if (len < RTC_BYTES) {
		kfree(p_off);
		return -EIO;
	}

	memcpy(&off, p_off, RTC_BYTES);
	kfree(p_off);

	/* Sign extend from 48 to 64 bits, then arithmetic shift right 15 bits to get seconds */
	now = sign_extend64(ctr + off, RTC_BITS - 1) >> RTC_SEC_SHIFT;
	rtc_time64_to_tm(now, tm);

	return ret;
}

static int macsmc_rtc_set_time(struct device *dev, struct rtc_time *tm)
{
	struct macsmc_rtc *rtc = dev_get_drvdata(dev);
	u64 ctr = 0, off = 0;
	int ret;

	ret = apple_smc_read(rtc->smc, SMC_KEY(CLKM), &ctr, RTC_BYTES);
	if (ret < 0)
		return ret;
	if (ret != RTC_BYTES)
		return -EIO;

	/* This sets the offset such that the set second begins now */
	off = (rtc_tm_to_time64(tm) << RTC_SEC_SHIFT) - ctr;
	ret = nvmem_cell_write(rtc->rtc_offset, &off, RTC_BYTES);
	if (ret < 0)
		return ret;
	if (ret != RTC_BYTES)
		return -EIO;

	return 0;
}

static int macsmc_abbey_read_secs(struct macsmc_rtc *rtc, u32 *secs)
{
	void *buf;
	size_t len;

	/* Reading starting at 0x2002 latches the 4-byte seconds field at 0x2004..0x2007. */
	buf = nvmem_cell_read(rtc->rtc_counter, &len);
	if (IS_ERR(buf))
		return PTR_ERR(buf);
	if (len < 6) {
		kfree(buf);
		return -EIO;
	}
	*secs = get_unaligned_le32((u8 *)buf + 2);
	kfree(buf);
	return 0;
}

static int macsmc_rtc_read_alarm(struct device *dev, struct rtc_wkalrm *alrm)
{
	struct macsmc_rtc *rtc = dev_get_drvdata(dev);
	struct rtc_time now_tm;
	time64_t now_epoch;
	u32 abbey_now = 0, abbey_cmp;
	void *buf;
	size_t len;
	u8 ctrl;
	int ret;

	if (!rtc->rtc_ctrl || !rtc->rtc_counter || !rtc->rtc_alarm)
		return -EOPNOTSUPP;

	ret = macsmc_rtc_get_time(dev, &now_tm);
	if (ret < 0)
		return ret;
	now_epoch = rtc_tm_to_time64(&now_tm);

	ret = macsmc_abbey_read_secs(rtc, &abbey_now);
	if (ret < 0)
		return ret;

	buf = nvmem_cell_read(rtc->rtc_alarm, &len);
	if (IS_ERR(buf))
		return PTR_ERR(buf);
	if (len < 4) {
		kfree(buf);
		return -EIO;
	}
	abbey_cmp = get_unaligned_le32(buf);
	kfree(buf);

	buf = nvmem_cell_read(rtc->rtc_ctrl, &len);
	if (IS_ERR(buf))
		return PTR_ERR(buf);
	ctrl = len ? *(u8 *)buf : 0;
	kfree(buf);

	rtc_time64_to_tm(now_epoch + (s64)(s32)(abbey_cmp - abbey_now), &alrm->time);
	alrm->enabled = !!(ctrl & ABBEY_RTC_CTRL_ALARM_EN);
	alrm->pending = !!(ctrl & ABBEY_RTC_CTRL_ALARM_EVENT);
	return 0;
}

static int macsmc_rtc_alarm_irq_enable(struct device *dev, unsigned int enabled)
{
	struct macsmc_rtc *rtc = dev_get_drvdata(dev);
	u8 ctrl;
	int ret;

	if (!rtc->rtc_ctrl)
		return -EOPNOTSUPP;

	ctrl = enabled ? (ABBEY_RTC_CTRL_ENABLE | ABBEY_RTC_CTRL_ALARM_EN)
		       : (ABBEY_RTC_CTRL_ENABLE | ABBEY_RTC_CTRL_ALARM_EVENT);
	ret = nvmem_cell_write(rtc->rtc_ctrl, &ctrl, 1);
	return ret < 0 ? ret : 0;
}

static int macsmc_rtc_set_alarm(struct device *dev, struct rtc_wkalrm *alrm)
{
	struct macsmc_rtc *rtc = dev_get_drvdata(dev);
	struct rtc_time now_tm;
	time64_t now_epoch, target_epoch, delta;
	u32 abbey_now = 0, target_secs;
	u8 clr = ABBEY_RTC_CTRL_ALARM_EVENT;
	u8 abuf[7] = { 0 };
	int ret;

	if (!rtc->rtc_ctrl || !rtc->rtc_counter || !rtc->rtc_alarm)
		return -EOPNOTSUPP;

	ret = macsmc_rtc_get_time(dev, &now_tm);
	if (ret < 0)
		return ret;
	now_epoch = rtc_tm_to_time64(&now_tm);
	target_epoch = rtc_tm_to_time64(&alrm->time);

	ret = macsmc_abbey_read_secs(rtc, &abbey_now);
	if (ret < 0)
		return ret;

	delta = target_epoch - now_epoch;
	if (delta < 1)
		delta = 1;
	target_secs = abbey_now + (u32)delta;

	ret = nvmem_cell_write(rtc->rtc_ctrl, &clr, 1);
	if (ret < 0)
		return ret;

	put_unaligned_le32(target_secs, abuf);
	ret = nvmem_cell_write(rtc->rtc_alarm, abuf, sizeof(abuf));
	if (ret < 0)
		return ret;

	return macsmc_rtc_alarm_irq_enable(dev, alrm->enabled);
}

static const struct rtc_class_ops macsmc_rtc_ops = {
	.read_time = macsmc_rtc_get_time,
	.set_time = macsmc_rtc_set_time,
};

static const struct rtc_class_ops macsmc_rtc_alarm_ops = {
	.read_time = macsmc_rtc_get_time,
	.set_time = macsmc_rtc_set_time,
	.read_alarm = macsmc_rtc_read_alarm,
	.set_alarm = macsmc_rtc_set_alarm,
	.alarm_irq_enable = macsmc_rtc_alarm_irq_enable,
};

static int macsmc_rtc_probe(struct platform_device *pdev)
{
	struct apple_smc *smc = dev_get_drvdata(pdev->dev.parent);
	struct macsmc_rtc *rtc;

	/*
	 * MFD will probe this device even without a node in the device tree,
	 * thus bail out early if the SMC on the current machines does not
	 * support RTC and has no node in the device tree.
	 */
	if (!pdev->dev.of_node)
		return -ENODEV;

	rtc = devm_kzalloc(&pdev->dev, sizeof(*rtc), GFP_KERNEL);
	if (!rtc)
		return -ENOMEM;

	rtc->dev = &pdev->dev;
	rtc->smc = smc;

	rtc->rtc_offset = devm_nvmem_cell_get(&pdev->dev, "rtc_offset");
	if (IS_ERR(rtc->rtc_offset))
		return dev_err_probe(&pdev->dev, PTR_ERR(rtc->rtc_offset),
				     "Failed to get rtc_offset NVMEM cell\n");

	rtc->rtc_ctrl = devm_nvmem_cell_get(&pdev->dev, "rtc_ctrl");
	if (IS_ERR(rtc->rtc_ctrl))
		rtc->rtc_ctrl = NULL;
	rtc->rtc_counter = devm_nvmem_cell_get(&pdev->dev, "rtc_counter");
	if (IS_ERR(rtc->rtc_counter))
		rtc->rtc_counter = NULL;
	rtc->rtc_alarm = devm_nvmem_cell_get(&pdev->dev, "rtc_alarm");
	if (IS_ERR(rtc->rtc_alarm))
		rtc->rtc_alarm = NULL;

	rtc->rtc_dev = devm_rtc_allocate_device(&pdev->dev);
	if (IS_ERR(rtc->rtc_dev))
		return PTR_ERR(rtc->rtc_dev);

	if (rtc->rtc_ctrl && rtc->rtc_counter && rtc->rtc_alarm) {
		rtc->rtc_dev->ops = &macsmc_rtc_alarm_ops;
		device_init_wakeup(&pdev->dev, true);
	} else {
		rtc->rtc_dev->ops = &macsmc_rtc_ops;
	}
	rtc->rtc_dev->range_min = S64_MIN >> (RTC_SEC_SHIFT + (64 - RTC_BITS));
	rtc->rtc_dev->range_max = S64_MAX >> (RTC_SEC_SHIFT + (64 - RTC_BITS));

	platform_set_drvdata(pdev, rtc);

	return devm_rtc_register_device(rtc->rtc_dev);
}

static const struct of_device_id macsmc_rtc_of_table[] = {
	{ .compatible = "apple,smc-rtc", },
	{}
};
MODULE_DEVICE_TABLE(of, macsmc_rtc_of_table);

static struct platform_driver macsmc_rtc_driver = {
	.driver = {
		.name = "macsmc-rtc",
		.of_match_table = macsmc_rtc_of_table,
	},
	.probe = macsmc_rtc_probe,
};
module_platform_driver(macsmc_rtc_driver);

MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("Apple SMC RTC driver");
MODULE_AUTHOR("Hector Martin <marcan@marcan.st>");
