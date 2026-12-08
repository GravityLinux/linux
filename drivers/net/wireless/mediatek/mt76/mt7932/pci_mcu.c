// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2021 MediaTek Inc. */

#include "mt7932.h"
#include "mcu.h"
#include "regs.h"

int mt7932e_driver_own(struct mt792x_dev *dev)
{
	u32 reg = mt7932_reg_map_l1(dev, MT_TOP_LPCR_HOST_BAND0);
	bool ready;

	mt76_wr(dev, reg, MT_TOP_LPCR_HOST_DRV_OWN);
	ready = mt76_poll_msec(dev, reg, MT_TOP_LPCR_HOST_FW_OWN, 0, 500);
	mt76_wr(dev, MT7932_PCIE_REMAP(0), MT7932_PCIE_REMAP_RUNTIME);
	if (!ready) {
		dev_err(dev->mt76.dev, "Timeout for driver own\n");
		return -EIO;
	}

	return 0;
}

int mt7932e_mcu_init(struct mt792x_dev *dev)
{
	static const struct mt76_mcu_ops mt7932_mcu_ops = {
		.headroom = sizeof(struct mt76_connac2_mcu_txd),
		.mcu_skb_send_msg = mt7932_mcu_send_message,
		.mcu_parse_response = mt7932_mcu_parse_response,
	};

	dev->mt76.mcu_ops = &mt7932_mcu_ops;
	return mt7932_run_firmware(dev);
}
