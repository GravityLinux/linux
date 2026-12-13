/* SPDX-License-Identifier: BSD-3-Clause-Clear */
/* Copyright (C) 2020-2021 MediaTek Inc. */
#ifndef __MT792x_CONNAC2_H
#define __MT792x_CONNAC2_H

#include "mt792x.h"
#include "mt792x_connac2_regs.h"

#define mt792x_connac2_rssi(field, rxv) ((FIELD_GET(field, rxv) - 220) / 2)

void mt792x_connac2_mac_sta_poll(struct mt792x_dev *dev);
bool mt792x_connac2_mac_wtbl_update(struct mt792x_dev *dev, int idx, u32 mask);
int mt792x_connac2_mac_fill_rx(struct mt792x_dev *dev, struct sk_buff *skb);
void mt792x_connac2_mac_add_txs(struct mt792x_dev *dev, void *data,
				unsigned int wtbl_size);
void mt792x_connac2_mac_tx_free(struct mt792x_dev *dev, void *data, int len);
int mt792x_connac2_tx_prepare_skb(struct mt76_dev *mdev, void *txwi_ptr,
				  enum mt76_txq_id qid, struct mt76_wcid *wcid,
				  struct ieee80211_sta *sta,
				  struct mt76_tx_info *tx_info);

void mt792x_connac2_set_stream_he_caps(struct mt792x_phy *phy, bool bw160);

#endif
