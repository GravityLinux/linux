// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * Shared USB2 PHY, PIPE handler, and DWC3 reset helpers for Apple Type-C PHYs
 * (CIO3 / ATCPHY and CIO4).
 *
 * Copyright (C) The Asahi Linux Contributors
 * Copyright (C) Gravity Linux Contributors
 */

#include <linux/bitfield.h>
#include <linux/delay.h>
#include <linux/device.h>
#include <linux/iopoll.h>
#include <linux/module.h>

#include "atc-pipe.h"

static u32 apple_atc_pipe_lock_timeout_us(const struct apple_atc_pipe *pipe)
{
	return pipe->lock_timeout_us ?: PIPEHANDLER_LOCK_ACK_TIMEOUT_US;
}

int apple_atc_pipe_lock(struct apple_atc_pipe *pipe)
{
	u32 reg;
	int ret;

	if (readl(pipe->pipehandler + PIPEHANDLER_LOCK_REQ) & PIPEHANDLER_LOCK_EN) {
		dev_warn(pipe->dev, "Pipehandler already locked\n");
		return 0;
	}

	set32(pipe->pipehandler + PIPEHANDLER_LOCK_REQ, PIPEHANDLER_LOCK_EN);

	ret = readl_poll_timeout(pipe->pipehandler + PIPEHANDLER_LOCK_ACK, reg,
				 reg & PIPEHANDLER_LOCK_EN, 10,
				 apple_atc_pipe_lock_timeout_us(pipe));
	if (ret) {
		clear32(pipe->pipehandler + PIPEHANDLER_LOCK_REQ, PIPEHANDLER_LOCK_EN);
		dev_warn(pipe->dev, "Pipehandler lock not acked.\n");
	}

	return ret;
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_lock);

int apple_atc_pipe_unlock(struct apple_atc_pipe *pipe)
{
	u32 reg;
	int ret;

	clear32(pipe->pipehandler + PIPEHANDLER_LOCK_REQ, PIPEHANDLER_LOCK_EN);
	ret = readl_poll_timeout(pipe->pipehandler + PIPEHANDLER_LOCK_ACK, reg,
				 !(reg & PIPEHANDLER_LOCK_EN), 10,
				 apple_atc_pipe_lock_timeout_us(pipe));
	if (ret)
		dev_warn(pipe->dev, "Pipehandler lock release not acked.\n");

	return ret;
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_unlock);

int apple_atc_pipe_check(struct apple_atc_pipe *pipe)
{
	int ret;

	if (readl(pipe->pipehandler + PIPEHANDLER_LOCK_ACK) & PIPEHANDLER_LOCK_EN) {
		dev_warn(pipe->dev, "Pipehandler already locked\n");

		ret = apple_atc_pipe_unlock(pipe);
		if (ret) {
			dev_err(pipe->dev, "Failed to unlock pipehandler\n");
			return ret;
		}
	}

	return 0;
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_check);

void apple_atc_pipe_set_mux(struct apple_atc_pipe *pipe, u32 data, u32 clk)
{
	u32 clk_shift = pipe->clk_shift ?: 3;
	u32 clk_mask = 0x7 << clk_shift;

	mask32(pipe->pipehandler + PIPEHANDLER_MUX_CTRL, clk_mask,
	       PIPEHANDLER_MUX_CTRL_CLK_OFF << clk_shift);
	udelay(10);
	mask32(pipe->pipehandler + PIPEHANDLER_MUX_CTRL, PIPEHANDLER_MUX_CTRL_DATA,
	       FIELD_PREP(PIPEHANDLER_MUX_CTRL_DATA, data));
	udelay(10);
	mask32(pipe->pipehandler + PIPEHANDLER_MUX_CTRL, clk_mask,
	       clk << clk_shift);
	udelay(10);
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_set_mux);

void apple_atc_pipe_clear_nonselected_reset(struct apple_atc_pipe *pipe)
{
	mask32(pipe->pipehandler + PIPEHANDLER_NONSELECTED_OVERRIDE,
	       PIPEHANDLER_NATIVE_POWER_DOWN, FIELD_PREP(PIPEHANDLER_NATIVE_POWER_DOWN, 3));
	clear32(pipe->pipehandler + PIPEHANDLER_NONSELECTED_OVERRIDE,
		PIPEHANDLER_NATIVE_RESET);
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_clear_nonselected_reset);

void apple_atc_pipe_setup(struct apple_atc_pipe *pipe)
{
	if (pipe->dummy_phy_en)
		set32(pipe->pipehandler + PIPEHANDLER_NONSELECTED_OVERRIDE,
		      PIPEHANDLER_DUMMY_PHY_EN);

	apple_atc_pipe_set_mux(pipe, PIPEHANDLER_MUX_CTRL_DATA_DUMMY,
			       PIPEHANDLER_MUX_CTRL_CLK_DUMMY);
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_setup);

int apple_atc_pipe_configure_dummy(struct apple_atc_pipe *pipe, bool teardown)
{
	u32 old_override, old_values;
	int ret;

	ret = apple_atc_pipe_check(pipe);
	if (ret)
		return ret;

	old_override = readl(pipe->pipehandler + PIPEHANDLER_OVERRIDE);
	old_values = readl(pipe->pipehandler + PIPEHANDLER_OVERRIDE_VALUES);

	/* Force disable link detection */
	clear32(pipe->pipehandler + PIPEHANDLER_OVERRIDE_VALUES,
		PIPEHANDLER_OVERRIDE_VAL_RXDETECT0 | PIPEHANDLER_OVERRIDE_VAL_RXDETECT1);
	set32(pipe->pipehandler + PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_RXVALID);
	set32(pipe->pipehandler + PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_RXDETECT);

	ret = apple_atc_pipe_lock(pipe);
	if (ret) {
		if (!teardown) {
			writel(old_values, pipe->pipehandler + PIPEHANDLER_OVERRIDE_VALUES);
			writel(old_override, pipe->pipehandler + PIPEHANDLER_OVERRIDE);
		}
		dev_warn(pipe->dev, "Failed to lock pipehandler");
		if (!teardown)
			return ret;
	}

	/* Switch to dummy PHY */
	apple_atc_pipe_set_mux(pipe, PIPEHANDLER_MUX_CTRL_DATA_DUMMY,
			       PIPEHANDLER_MUX_CTRL_CLK_DUMMY);

	ret = apple_atc_pipe_unlock(pipe);
	if (ret) {
		dev_warn(pipe->dev, "Failed to unlock pipehandler");
		if (!teardown)
			return ret;
	}

	mask32(pipe->pipehandler + PIPEHANDLER_NONSELECTED_OVERRIDE,
	       PIPEHANDLER_NATIVE_POWER_DOWN, FIELD_PREP(PIPEHANDLER_NATIVE_POWER_DOWN, 2));
	set32(pipe->pipehandler + PIPEHANDLER_NONSELECTED_OVERRIDE,
	      PIPEHANDLER_NATIVE_RESET);

	return 0;
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_configure_dummy);

int apple_atc_pipe_configure_usb4(struct apple_atc_pipe *pipe)
{
	int ret;

	ret = apple_atc_pipe_check(pipe);
	if (ret)
		return ret;

	/* Force disable link detection */
	clear32(pipe->pipehandler + PIPEHANDLER_OVERRIDE_VALUES,
		PIPEHANDLER_OVERRIDE_VAL_RXDETECT0 | PIPEHANDLER_OVERRIDE_VAL_RXDETECT1);
	set32(pipe->pipehandler + PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_RXVALID);
	set32(pipe->pipehandler + PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_RXDETECT);

	ret = apple_atc_pipe_lock(pipe);
	if (ret) {
		dev_err(pipe->dev, "Failed to lock pipehandler\n");
		return ret;
	}

	/* Switch to USB4 PHY */
	apple_atc_pipe_set_mux(pipe, PIPEHANDLER_MUX_CTRL_DATA_USB4,
			       PIPEHANDLER_MUX_CTRL_CLK_USB4);

	/* Re-enable link detection */
	clear32(pipe->pipehandler + PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_RXVALID);
	clear32(pipe->pipehandler + PIPEHANDLER_OVERRIDE, PIPEHANDLER_OVERRIDE_RXDETECT);

	ret = apple_atc_pipe_unlock(pipe);
	if (ret)
		dev_warn(pipe->dev, "Failed to unlock pipehandler\n");

	return 0;
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_configure_usb4);

void apple_atc_pipe_dwc3_reset_assert_hw(struct apple_atc_pipe *pipe)
{
	clear32(pipe->pipehandler + PIPEHANDLER_AON_GEN, PIPEHANDLER_AON_GEN_DWC3_RESET_N);
	set32(pipe->pipehandler + PIPEHANDLER_AON_GEN,
	      PIPEHANDLER_AON_GEN_DWC3_FORCE_CLAMP_EN);
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_dwc3_reset_assert_hw);

void apple_atc_pipe_dwc3_reset_deassert_hw(struct apple_atc_pipe *pipe)
{
	clear32(pipe->pipehandler + PIPEHANDLER_AON_GEN,
		PIPEHANDLER_AON_GEN_DWC3_FORCE_CLAMP_EN);
	set32(pipe->pipehandler + PIPEHANDLER_AON_GEN, PIPEHANDLER_AON_GEN_DWC3_RESET_N);
	if (pipe->set_default_bit)
		set32(pipe->pipehandler + PIPEHANDLER_DEFAULT, PIPEHANDLER_DEFAULT_UNK2);
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_dwc3_reset_deassert_hw);

void apple_atc_pipe_ungate_clocks(void __iomem *pipe_clocks)
{
	clear32(pipe_clocks + PIPE_CLK_GATE0, PIPE_CLK_GATE_BIT);
	clear32(pipe_clocks + PIPE_CLK_GATE1, PIPE_CLK_GATE_BIT);
	clear32(pipe_clocks + PIPE_CLK_GATE2, PIPE_CLK_GATE_BIT);
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_ungate_clocks);

static int apple_atc_pipe_reset_xlate(struct reset_controller_dev *rcdev,
				      const struct of_phandle_args *reset_spec)
{
	return 0;
}

int apple_atc_pipe_register_reset(struct apple_atc_pipe *pipe, struct module *owner,
				  const struct reset_control_ops *ops)
{
	pipe->rcdev.owner = owner;
	pipe->rcdev.nr_resets = 1;
	pipe->rcdev.ops = ops;
	pipe->rcdev.of_node = pipe->dev->of_node;
	pipe->rcdev.of_reset_n_cells = 0;
	pipe->rcdev.of_xlate = apple_atc_pipe_reset_xlate;

	return devm_reset_controller_register(pipe->dev, &pipe->rcdev);
}
EXPORT_SYMBOL_GPL(apple_atc_pipe_register_reset);

void apple_atc_usb2_power_on(struct apple_atc_pipe *pipe)
{
	if (pipe->usb2_up)
		return;
	pipe->usb2_up = true;

	if (pipe->cio4_usb2_sig)
		mask32(pipe->usb2phy + USB2PHY_SIG,
		       USB2PHY_SIG_HOST | USB2PHY_SIG_VBUSDET_FORCE_VAL |
			       USB2PHY_SIG_VBUSDET_FORCE_EN,
		       USB2PHY_SIG_VBUSDET_FORCE_VAL | USB2PHY_SIG_VBUSDET_FORCE_EN);

	set32(pipe->usb2phy + USB2PHY_SIG,
	      USB2PHY_SIG_VBUSDET_FORCE_VAL | USB2PHY_SIG_VBUSDET_FORCE_EN |
		      USB2PHY_SIG_VBUSVLDEXT_FORCE_VAL | USB2PHY_SIG_VBUSVLDEXT_FORCE_EN);
	udelay(10);

	/* Take the PHY out of its low power state */
	clear32(pipe->usb2phy + USB2PHY_CTL, USB2PHY_CTL_SIDDQ);
	udelay(10);

	/* Release reset */
	clear32(pipe->usb2phy + USB2PHY_CTL, USB2PHY_CTL_RESET);
	udelay(10);
	clear32(pipe->usb2phy + USB2PHY_CTL, USB2PHY_CTL_PORT_RESET);
	udelay(10);

	if (pipe->usb2_post_port_reset)
		pipe->usb2_post_port_reset(pipe);

	set32(pipe->usb2phy + USB2PHY_CTL, USB2PHY_CTL_APB_RESET_N);
	udelay(10);
	clear32(pipe->usb2phy + USB2PHY_MISCTUNE, USB2PHY_MISCTUNE_APBCLK_GATE_OFF);
	clear32(pipe->usb2phy + USB2PHY_MISCTUNE, USB2PHY_MISCTUNE_REFCLK_GATE_OFF);

	/* Enable the PHY */
	writel(USB2PHY_USBCTL_RUN, pipe->usb2phy + USB2PHY_USBCTL);
}
EXPORT_SYMBOL_GPL(apple_atc_usb2_power_on);

void apple_atc_usb2_power_off(struct apple_atc_pipe *pipe)
{
	pipe->usb2_up = false;

	/* Disable the PHY, this clears USB2PHY_USBCTL_RUN */
	mask32(pipe->usb2phy + USB2PHY_USBCTL, USB2PHY_USBCTL_USB_MODE,
	       USB2PHY_USBCTL_ISOLATION);
	udelay(10);

	/* Switch the PHY to low power mode */
	set32(pipe->usb2phy + USB2PHY_CTL, USB2PHY_CTL_SIDDQ);
	udelay(10);

	/* Enable all resets */
	set32(pipe->usb2phy + USB2PHY_CTL, USB2PHY_CTL_PORT_RESET);
	udelay(10);
	set32(pipe->usb2phy + USB2PHY_CTL, USB2PHY_CTL_RESET);
	udelay(10);
	clear32(pipe->usb2phy + USB2PHY_CTL, USB2PHY_CTL_APB_RESET_N);
	udelay(10);
	set32(pipe->usb2phy + USB2PHY_MISCTUNE, USB2PHY_MISCTUNE_APBCLK_GATE_OFF);
	set32(pipe->usb2phy + USB2PHY_MISCTUNE, USB2PHY_MISCTUNE_REFCLK_GATE_OFF);
}
EXPORT_SYMBOL_GPL(apple_atc_usb2_power_off);

int apple_atc_usb2_set_mode(struct apple_atc_pipe *pipe, enum phy_mode mode)
{
	switch (mode) {
	case PHY_MODE_USB_HOST:
		if (pipe->cio4_usb2_sig)
			mask32(pipe->usb2phy + USB2PHY_SIG,
			       USB2PHY_SIG_HOST | USB2PHY_SIG_VBUSDET_FORCE_VAL |
				       USB2PHY_SIG_VBUSDET_FORCE_EN,
			       USB2PHY_SIG_VBUSDET_FORCE_VAL | USB2PHY_SIG_VBUSDET_FORCE_EN);
		set32(pipe->usb2phy + USB2PHY_SIG, USB2PHY_SIG_HOST);
		break;
	case PHY_MODE_USB_DEVICE:
		if (pipe->cio4_usb2_sig)
			set32(pipe->usb2phy + USB2PHY_SIG,
			      USB2PHY_SIG_HOST | USB2PHY_SIG_VBUSDET_FORCE_VAL |
				      USB2PHY_SIG_VBUSDET_FORCE_EN);
		clear32(pipe->usb2phy + USB2PHY_SIG, USB2PHY_SIG_HOST);
		break;
	default:
		return -EINVAL;
	}

	return 0;
}
EXPORT_SYMBOL_GPL(apple_atc_usb2_set_mode);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Apple Type-C PHY shared USB2/PIPE helper library");
