// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2020 MediaTek Inc. */

#include <linux/devcoredump.h>
#include <linux/etherdevice.h>
#include <linux/timekeeping.h>
#include "mt7932.h"
#include "../dma.h"
#include "../mt76_connac2_mac.h"
#include "mcu.h"

bool mt7932_rx_check(struct mt76_dev *mdev, void *data, int len)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	__le32 *rxd = (__le32 *)data;
	__le32 *end;
	enum rx_pkt_type type;

	if (len < (int)sizeof(*rxd))
		return false;
	end = rxd + len / sizeof(*rxd);

	type = le32_get_bits(rxd[0], MT_RXD0_PKT_TYPE);

	switch (type) {
	case PKT_TYPE_TXRX_NOTIFY:

		mt792x_connac2_mac_tx_free(dev, data, len);
		if (!READ_ONCE(mdev->token_count))
			wake_up(&mdev->tx_wait);
		return false;
	case PKT_TYPE_TXS:

		for (rxd += 2; rxd + 8 <= end; rxd += 8)
			mt792x_connac2_mac_add_txs(dev, rxd, MT7932_WTBL_SIZE);
		return false;
	default:
		return true;
	}
}

void mt7932_queue_rx_skb(struct mt76_dev *mdev, enum mt76_rxq_id q,
			 struct sk_buff *skb, u32 *info)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	__le32 *rxd, *end;
	enum rx_pkt_type type;
	u16 flag;
	int ret;

	if (!pskb_may_pull(skb, 24)) {
		dev_kfree_skb(skb);
		return;
	}
	rxd = (__le32 *)skb->data;
	end = (__le32 *)skb_tail_pointer(skb);

	type = le32_get_bits(rxd[0], MT_RXD0_PKT_TYPE);
	flag = le32_get_bits(rxd[0], MT_RXD0_PKT_FLAG);

	if (type == PKT_TYPE_RX_EVENT &&
	    (flag == 0x1 || rxd[4] & cpu_to_le32(MT_RXD4_NORMAL_OFLD) ||
	     rxd[2] & cpu_to_le32(MT_RXD2_NORMAL_HDR_TRANS)))
		type = PKT_TYPE_NORMAL_MCU;

	switch (type) {
	case PKT_TYPE_TXRX_NOTIFY:

		mt792x_connac2_mac_tx_free(dev, skb->data, skb->len);
		if (!READ_ONCE(mdev->token_count))
			wake_up(&mdev->tx_wait);
		napi_consume_skb(skb, 1);
		break;
	case PKT_TYPE_RX_EVENT:
		mt7932_mcu_rx_event(dev, skb);
		break;
	case PKT_TYPE_TXS:
		if (!pskb_may_pull(skb, skb->len)) {
			dev_kfree_skb(skb);
			break;
		}
		rxd = (__le32 *)skb->data;
		end = (__le32 *)skb_tail_pointer(skb);
		for (rxd += 2; rxd + 8 <= end; rxd += 8)
			mt792x_connac2_mac_add_txs(dev, rxd, MT7932_WTBL_SIZE);
		dev_kfree_skb(skb);
		break;
	case PKT_TYPE_NORMAL_MCU:
	case PKT_TYPE_NORMAL: {
		u8 chfreq = FIELD_GET(MT_RXD3_NORMAL_CH_FREQ,
				      le32_to_cpu(rxd[3]));

		ret = mt792x_connac2_mac_fill_rx(dev, skb);

		if (!ret) {
			struct mt76_rx_status *status =
				(struct mt76_rx_status *)skb->cb;
			struct ieee80211_channel *cur =
				READ_ONCE(dev->mphy.chandef.chan);

			if (status->flag & RX_FLAG_8023) {
				dev_kfree_skb(skb);
				return;
			}

			/* RXD v2 chfreq > 180 decodes 6 GHz ch 1..233 and has
			 * no distinct codepoint for 5 GHz ch 181 or 6 GHz ch 2.
			 * Disambiguate using the active operating channel.
			 */
			if (cur) {
				if (cur->band == NL80211_BAND_5GHZ &&
				    cur->hw_value == 181 && chfreq == 181) {
					status->band = NL80211_BAND_5GHZ;
					status->freq = cur->center_freq;
				} else if (cur->band == NL80211_BAND_6GHZ &&
					   cur->hw_value == 2 &&
					   (chfreq == 15 || chfreq == 2)) {
					status->band = NL80211_BAND_6GHZ;
					status->freq = cur->center_freq;
				}
			}

			/* Drain on the NAPI instance servicing this hardware RX ring. */

			mt76_rx(&dev->mt76, q, skb);
			return;
		}

		fallthrough;
	}
	default:
		dev_kfree_skb(skb);
		break;
	}
}

static void mt7932_vif_connect_iter(void *priv, u8 *mac,
				    struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	struct mt792x_dev *dev = mvif->phy->dev;

	if (vif->type == NL80211_IFTYPE_STATION)
		ieee80211_disconnect(vif, true);

	mt7932_mcu_add_interface(dev, vif, mvif, true);
	mt7932_mcu_set_tx(dev, vif);
}

/* system error recovery */
void mt7932_mac_reset_work(struct work_struct *work)
{
	struct mt792x_dev *dev =
		container_of(work, struct mt792x_dev, reset_work);
	struct ieee80211_hw *hw = mt76_hw(dev);
	struct mt76_connac_pm *pm = &dev->pm;
	int i, ret;

	dev_dbg(dev->mt76.dev, "chip reset\n");
	set_bit(MT76_RESET, &dev->mphy.state);
	dev->hw_full_reset = true;
	ieee80211_stop_queues(hw);
	mt7932_host_reset_prepare(dev);

	mt7932_host_cancel_calibration(dev);
	mt7932_host_abort_scan(dev);
	cancel_delayed_work_sync(&dev->mphy.mac_work);
	cancel_delayed_work_sync(&pm->ps_work);
	cancel_work_sync(&pm->wake_work);

	for (i = 0; i < 10; i++) {
		if (atomic_read(&dev->mt76.bus_hung))
			return;

		mutex_lock(&dev->mt76.mutex);
		ret = mt792x_dev_reset(dev);
		mutex_unlock(&dev->mt76.mutex);

		if (!ret)
			break;
	}

	if (i == 10)
		dev_err(dev->mt76.dev, "chip reset failed\n");

	if (test_and_clear_bit(MT76_HW_SCANNING, &dev->mphy.state)) {
		struct cfg80211_scan_info info = {
			.aborted = true,
		};

		ieee80211_scan_completed(dev->mphy.hw, &info);
	}

	dev->hw_full_reset = false;
	pm->suspended = false;
	clear_bit(MT76_RESET, &dev->mphy.state);
	if (!ret)
		ret = mt7932_host_start(dev);
	if (ret) {
		mt7932_host_fail(dev);
		return;
	}
	ieee80211_wake_queues(hw);
	ieee80211_iterate_active_interfaces(hw, IEEE80211_IFACE_ITER_RESUME_ALL,
					    mt7932_vif_connect_iter, NULL);
	mt76_connac_power_save_sched(&dev->mt76.phy, pm);

	/* The host calibration worker already restored its effective domain
	 * and SAR limits. Preserve them through the shared reconnect callback.
	 */
}

void mt7932_coredump_work(struct work_struct *work)
{
	struct mt792x_dev *dev;
	char *dump, *data;
	unsigned long timeout;

	dev = (struct mt792x_dev *)container_of(work, struct mt792x_dev,
						coredump.work.work);

	timeout = 5 * HZ;
	if (time_is_after_jiffies(dev->coredump.last_activity + timeout)) {
		queue_delayed_work(dev->mt76.wq, &dev->coredump.work,
				   MT76_CONNAC_COREDUMP_TIMEOUT);
		return;
	}

	dump = vzalloc(MT76_CONNAC_COREDUMP_SZ);
	data = dump;

	while (true) {
		struct sk_buff *skb;

		spin_lock_bh(&dev->mt76.lock);
		skb = __skb_dequeue(&dev->coredump.msg_list);
		spin_unlock_bh(&dev->mt76.lock);

		if (!skb)
			break;

		skb_pull(skb, sizeof(struct mt76_connac2_mcu_rxd));
		if (!dump || data + skb->len - dump > MT76_CONNAC_COREDUMP_SZ) {
			dev_kfree_skb(skb);
			continue;
		}

		memcpy(data, skb->data, skb->len);
		data += skb->len;

		dev_kfree_skb(skb);
	}

	if (dump)
		dev_coredumpv(dev->mt76.dev, dump, MT76_CONNAC_COREDUMP_SZ,
			      GFP_KERNEL);

	mt792x_reset(&dev->mt76);
}
