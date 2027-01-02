// SPDX-License-Identifier: GPL-2.0-only OR MIT
/*
 * Apple SMC input event driver
 * Copyright The Asahi Linux Contributors
 *
 * This driver exposes HID events from the SMC as an input device.
 * This includes the lid open/close and power button notifications.
 */

#include <linux/device.h>
#include <linux/devm-helpers.h>
#include <linux/input.h>
#include <linux/jiffies.h>
#include <linux/mfd/core.h>
#include <linux/mfd/macsmc.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/reboot.h>
#include <linux/workqueue.h>

static unsigned int power_hold_ms = 1500;
module_param(power_hold_ms, uint, 0644);
MODULE_PARM_DESC(power_hold_ms,
		 "Hold duration in milliseconds before reporting KEY_POWER (0 to report immediately)");

/**
 * struct macsmc_input
 * @dev: Underlying struct device for the input sub-device
 * @smc: Pointer to apple_smc struct of the mfd parent
 * @input: Allocated input_dev; devres managed
 * @nb: Notifier block used for incoming events from SMC (e.g. button pressed down)
 * @power_hold_work: Delayed work reporting KEY_POWER once the button is held long enough
 * @lock: Protects power button hold state and wakeup_mode
 * @power_hold_deadline: Target jiffies for the active power button hold
 * @wakeup_mode: Set to true when system is suspended and power button events should wake it
 * @have_lid: Set to true on laptops with an SMC lid sensor (MSLD)
 * @power_pressed: Set to true while a non-wakeup power button press is active
 * @power_reported: Set to true once KEY_POWER press has been reported for the active press
 */
struct macsmc_input {
	struct device *dev;
	struct apple_smc *smc;
	struct input_dev *input;
	struct notifier_block nb;
	struct delayed_work power_hold_work;
	struct mutex lock;
	unsigned long power_hold_deadline;
	bool wakeup_mode;
	bool have_lid;
	bool power_pressed;
	bool power_reported;
};

#define SMC_EV_BTN 0x7201
#define SMC_EV_LID 0x7203

#define BTN_POWER		0x01 /* power button on e.g. Mac Mini chasis pressed */
#define BTN_TOUCHID		0x06 /* combined TouchID / power button on MacBooks pressed */
#define BTN_POWER_HELD_SHORT	0xfe /* power button briefly held down */
#define BTN_POWER_HELD_LONG	0x00 /* power button held down; sent just before forced poweroff */

static void macsmc_input_power_hold_work(struct work_struct *work)
{
	struct macsmc_input *smcin = container_of(to_delayed_work(work),
						  struct macsmc_input,
						  power_hold_work);

	mutex_lock(&smcin->lock);
	if (smcin->power_pressed && !smcin->wakeup_mode &&
	    !smcin->power_reported &&
	    time_after_eq(jiffies, smcin->power_hold_deadline)) {
		smcin->power_reported = true;
		input_report_key(smcin->input, KEY_POWER, 1);
		input_sync(smcin->input);
	}
	mutex_unlock(&smcin->lock);
}

static void macsmc_input_handle_power(struct macsmc_input *smcin, bool state)
{
	unsigned int hold_ms;

	mutex_lock(&smcin->lock);

	pm_wakeup_dev_event(smcin->dev, 0, smcin->wakeup_mode && state);
	/*
	 * Suppress KEY_POWER / KEY_SCREENLOCK reports when suspended to avoid
	 * powering down or locking immediately after waking from s2idle.
	 */
	if (smcin->wakeup_mode) {
		mutex_unlock(&smcin->lock);
		return;
	}

	if (state) {
		hold_ms = READ_ONCE(power_hold_ms);
		if (!hold_ms) {
			smcin->power_pressed = true;
			smcin->power_reported = true;
			input_report_key(smcin->input, KEY_POWER, 1);
			input_sync(smcin->input);
		} else if (!smcin->power_pressed) {
			unsigned long delay = msecs_to_jiffies(hold_ms);

			smcin->power_pressed = true;
			smcin->power_reported = false;
			smcin->power_hold_deadline = jiffies + delay;
			mod_delayed_work(system_wq, &smcin->power_hold_work, delay);
		}
	} else if (smcin->power_pressed) {
		bool reported = smcin->power_reported;

		smcin->power_pressed = false;
		smcin->power_reported = false;
		if (reported) {
			input_report_key(smcin->input, KEY_POWER, 0);
			input_sync(smcin->input);
		} else {
			cancel_delayed_work(&smcin->power_hold_work);
			if (smcin->have_lid) {
				input_report_key(smcin->input, KEY_SCREENLOCK, 1);
				input_sync(smcin->input);
				input_report_key(smcin->input, KEY_SCREENLOCK, 0);
				input_sync(smcin->input);
			}
		}
	}

	mutex_unlock(&smcin->lock);
}

static void macsmc_input_event_button(struct macsmc_input *smcin, unsigned long event)
{
	u8 button = (event >> 8) & 0xff;
	u8 state = !!(event & 0xff);

	switch (button) {
	case BTN_POWER:
	case BTN_TOUCHID:
		macsmc_input_handle_power(smcin, state);
		break;
	case BTN_POWER_HELD_SHORT: /* power button held down; ignore */
		break;
	case BTN_POWER_HELD_LONG:
		/*
		 * If we get here the power button has been held down for a while and
		 * we have about 4 seconds before forced power-off is triggered by SMC.
		 * Try to do an emergency shutdown to make sure the NVMe cache is
		 * flushed. macOS actually does this by panicing (!)...
		 */
		if (state) {
			dev_crit(smcin->dev, "Triggering forced shutdown!\n");
			if (kernel_can_power_off())
				kernel_power_off();
			else /* Missing macsmc-reboot driver? */
				kernel_restart("SMC power button triggered restart");
		}
		break;
	default:
		dev_warn(smcin->dev, "Unknown SMC button event: %04lx\n", event & 0xffff);
	}
}

static void macsmc_input_event_lid(struct macsmc_input *smcin, unsigned long event)
{
	u8 lid_state = !!((event >> 8) & 0xff);

	pm_wakeup_dev_event(smcin->dev, 0, (READ_ONCE(smcin->wakeup_mode) && !lid_state));
	input_report_switch(smcin->input, SW_LID, lid_state);
	input_sync(smcin->input);
}

static int macsmc_input_event(struct notifier_block *nb, unsigned long event, void *data)
{
	struct macsmc_input *smcin = container_of(nb, struct macsmc_input, nb);
	u16 type = event >> 16;

	switch (type) {
	case SMC_EV_BTN:
		macsmc_input_event_button(smcin, event);
		return NOTIFY_OK;
	case SMC_EV_LID:
		macsmc_input_event_lid(smcin, event);
		return NOTIFY_OK;
	default:
		/* SMC event meant for another driver */
		return NOTIFY_DONE;
	}
}

static void macsmc_input_unregister_nb(void *data)
{
	struct macsmc_input *smcin = data;

	blocking_notifier_chain_unregister(&smcin->smc->event_handlers, &smcin->nb);
}

static int macsmc_input_probe(struct platform_device *pdev)
{
	struct apple_smc *smc = dev_get_drvdata(pdev->dev.parent);
	struct macsmc_input *smcin;
	bool have_lid, have_power;
	int error;

	/* Bail early if this SMC neither supports power button nor lid events */
	have_lid = apple_smc_key_exists(smc, SMC_KEY(MSLD));
	have_power = apple_smc_key_exists(smc, SMC_KEY(bHLD));
	if (!have_lid && !have_power)
		return -ENODEV;

	smcin = devm_kzalloc(&pdev->dev, sizeof(*smcin), GFP_KERNEL);
	if (!smcin)
		return -ENOMEM;

	error = devm_mutex_init(&pdev->dev, &smcin->lock);
	if (error)
		return error;

	smcin->dev = &pdev->dev;
	smcin->smc = smc;
	smcin->have_lid = have_lid;
	platform_set_drvdata(pdev, smcin);

	smcin->input = devm_input_allocate_device(&pdev->dev);
	if (!smcin->input)
		return -ENOMEM;

	error = devm_delayed_work_autocancel(&pdev->dev, &smcin->power_hold_work,
					     macsmc_input_power_hold_work);
	if (error)
		return error;

	smcin->input->phys = "macsmc-input (0)";
	smcin->input->name = "Apple SMC power/lid events";

	if (have_lid)
		input_set_capability(smcin->input, EV_SW, SW_LID);
	if (have_power) {
		input_set_capability(smcin->input, EV_KEY, KEY_POWER);
		if (have_lid)
			input_set_capability(smcin->input, EV_KEY, KEY_SCREENLOCK);
	}

	if (have_lid) {
		u8 val;

		error = apple_smc_read_u8(smc, SMC_KEY(MSLD), &val);
		if (error < 0)
			dev_warn(&pdev->dev, "Failed to read initial lid state\n");
		else
			input_report_switch(smcin->input, SW_LID, val);
	}

	if (have_power) {
		u32 val;

		error = apple_smc_read_u32(smc, SMC_KEY(bHLD), &val);
		if (error < 0) {
			dev_warn(&pdev->dev, "Failed to read initial power button state\n");
		} else if (!READ_ONCE(power_hold_ms)) {
			smcin->power_pressed = !!(val & 1);
			smcin->power_reported = smcin->power_pressed;
			input_report_key(smcin->input, KEY_POWER, val & 1);
		}
	}

	error = input_register_device(smcin->input);
	if (error) {
		dev_err(&pdev->dev, "Failed to register input device: %d\n", error);
		return error;
	}

	input_sync(smcin->input);

	smcin->nb.notifier_call = macsmc_input_event;
	blocking_notifier_chain_register(&smc->event_handlers, &smcin->nb);
	error = devm_add_action_or_reset(&pdev->dev, macsmc_input_unregister_nb, smcin);
	if (error)
		return error;

	device_init_wakeup(&pdev->dev, true);

	return 0;
}

static int macsmc_input_pm_prepare(struct device *dev)
{
	struct macsmc_input *smcin = dev_get_drvdata(dev);

	mutex_lock(&smcin->lock);
	WRITE_ONCE(smcin->wakeup_mode, true);
	smcin->power_pressed = false;
	if (smcin->power_reported) {
		smcin->power_reported = false;
		input_report_key(smcin->input, KEY_POWER, 0);
		input_sync(smcin->input);
	}
	mutex_unlock(&smcin->lock);

	cancel_delayed_work_sync(&smcin->power_hold_work);
	return 0;
}

static void macsmc_input_pm_complete(struct device *dev)
{
	struct macsmc_input *smcin = dev_get_drvdata(dev);

	mutex_lock(&smcin->lock);
	WRITE_ONCE(smcin->wakeup_mode, false);
	mutex_unlock(&smcin->lock);
}

static const struct dev_pm_ops macsmc_input_pm_ops = {
	.prepare = macsmc_input_pm_prepare,
	.complete = macsmc_input_pm_complete,
};

static struct platform_driver macsmc_input_driver = {
	.driver = {
		.name = "macsmc-input",
		.pm = &macsmc_input_pm_ops,
	},
	.probe = macsmc_input_probe,
};
module_platform_driver(macsmc_input_driver);

MODULE_AUTHOR("Hector Martin <marcan@marcan.st>");
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("Apple SMC input driver");
MODULE_ALIAS("platform:macsmc-input");
