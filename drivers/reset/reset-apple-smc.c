// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) 2026 The Gravity Linux Contributors
/* Peripheral reset commands provided by the SMC pcIO interface. */
#include <linux/bitfield.h>
#include <linux/mfd/macsmc.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/platform_device.h>
#include <linux/reset-controller.h>
#include <linux/slab.h>

#define SMC_PCIO_KEY _SMC_KEY("pcIO")
#define SMC_PCIO_CONTROL BIT(16)
#define SMC_PCIO_ASSERT BIT(0)
#define SMC_PCIO_PIN GENMASK(31, 16)

struct apple_smc_reset {
	struct reset_controller_dev rcdev;
	struct apple_smc *smc;
};

static int apple_smc_reset_set(struct reset_controller_dev *rcdev,
			       unsigned long id, bool assert)
{
	struct apple_smc_reset *reset = container_of(rcdev, struct apple_smc_reset,
						    rcdev);
	__le32 command[] = {
		cpu_to_le32(SMC_PCIO_CONTROL | (assert ? SMC_PCIO_ASSERT : 0)),
		cpu_to_le32(FIELD_PREP(SMC_PCIO_PIN, id)),
	};

	return apple_smc_write(reset->smc, SMC_PCIO_KEY, command, sizeof(command));
}

static int apple_smc_reset_assert(struct reset_controller_dev *rcdev,
				  unsigned long id)
{
	return apple_smc_reset_set(rcdev, id, true);
}

static int apple_smc_reset_deassert(struct reset_controller_dev *rcdev,
				    unsigned long id)
{
	return apple_smc_reset_set(rcdev, id, false);
}

static const struct reset_control_ops apple_smc_reset_ops = {
	.assert = apple_smc_reset_assert,
	.deassert = apple_smc_reset_deassert,
};

static int apple_smc_reset_probe(struct platform_device *pdev)
{
	struct apple_smc *smc = dev_get_drvdata(pdev->dev.parent);
	struct apple_smc_key_info info;
	struct apple_smc_reset *reset;
	int ret;

	/* Older SMCs use the GPIO-key interface instead. */
	if (!pdev->dev.of_node)
		return -ENODEV;

	ret = apple_smc_get_key_info(smc, SMC_PCIO_KEY, &info);
	if (ret)
		return dev_err_probe(&pdev->dev, ret, "Failed to query pcIO key\n");
	if (info.size != 2 * sizeof(__le32) || !(info.flags & APPLE_SMC_WRITABLE))
		return -ENODEV;

	reset = devm_kzalloc(&pdev->dev, sizeof(*reset), GFP_KERNEL);
	if (!reset)
		return -ENOMEM;

	reset->smc = smc;
	reset->rcdev.owner = THIS_MODULE;
	reset->rcdev.dev = &pdev->dev;
	reset->rcdev.of_node = pdev->dev.of_node;
	reset->rcdev.ops = &apple_smc_reset_ops;
	reset->rcdev.nr_resets = FIELD_MAX(SMC_PCIO_PIN) + 1;

	return devm_reset_controller_register(&pdev->dev, &reset->rcdev);
}

static const struct of_device_id apple_smc_reset_of_match[] = {
	{ .compatible = "apple,smc-pcio-reset" },
	{},
};
MODULE_DEVICE_TABLE(of, apple_smc_reset_of_match);

static struct platform_driver apple_smc_reset_driver = {
	.probe = apple_smc_reset_probe,
	.driver = {
		.name = "macsmc-reset",
		.of_match_table = apple_smc_reset_of_match,
	},
};
module_platform_driver(apple_smc_reset_driver);

MODULE_AUTHOR("Cody Ho");
MODULE_DESCRIPTION("Apple SMC peripheral reset outputs");
MODULE_LICENSE("GPL");
