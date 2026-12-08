// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2021 MediaTek Inc. */

#include "mt7932.h"
#include "../dma.h"
#include "../mt76_connac2_mac.h"

int mt7932e_tx_prepare_skb(struct mt76_dev *mdev, void *txwi_ptr,
			   enum mt76_txq_id qid, struct mt76_wcid *wcid,
			   struct ieee80211_sta *sta,
			   struct mt76_tx_info *tx_info)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	struct ieee80211_hdr *hdr = (void *)tx_info->skb->data;
	bool nullfunc = ieee80211_is_nullfunc(hdr->frame_control) ||
			ieee80211_is_qos_nullfunc(hdr->frame_control);
	__le32 *txwi = txwi_ptr;
	int ret;

	if (!mt7932_host_tx_allowed(dev, tx_info->skb) &&
	    !mt7932_host_data_allowed(dev, tx_info->skb, wcid))
		return -EACCES;

	/* Pairwise keys set IEEE80211_KEY_FLAG_SW_MGMT_TX, so mac80211
	 * software-encrypts robust management frames and clears control.hw_key.
	 * Submitting them on the encrypted peer WCID causes the LMAC to drop
	 * or corrupt them; transmit them via the plaintext global WCID.
	 */
	if (ieee80211_is_mgmt(hdr->frame_control) &&
	    ieee80211_has_protected(hdr->frame_control) &&
	    !IEEE80211_SKB_CB(tx_info->skb)->control.hw_key) {
		wcid = &mdev->global_wcid;
		sta = NULL;
	}

	ret = mt792x_connac2_tx_prepare_skb(mdev, txwi_ptr, qid, wcid, sta,
					    tx_info);
	/* mac80211 brackets a software scan with nullfunc PM=1/0 frames.
	 * These must retain the supplied PM bit instead of the firmware's
	 * automatic power-save state used for ordinary data frames.
	 */
	if (!ret && nullfunc)
		txwi[3] |= cpu_to_le32(MT_TXD3_SW_POWER_MGMT);
	return ret;
}

int mt7932e_mac_reset(struct mt792x_dev *dev)
{
	bool dma_ready;
	int i, err;

	err = mt792xe_mcu_drv_pmctrl(dev);
	if (err)
		return err;

	mt76_connac_free_pending_tx_skbs(&dev->pm, NULL);

	mt76_wr(dev, dev->irq_map->host_irq_enable, 0);
	mt76_wr(dev, MT_PCIE_MAC_INT_ENABLE, 0x0);

	set_bit(MT76_MCU_RESET, &dev->mphy.state);
	mt7932_cal_ack_abort(dev);
	wake_up(&dev->mt76.mcu.wait);
	skb_queue_purge(&dev->mt76.mcu.res_q);

	if (test_bit(MT76_STATE_REGISTERED, &dev->mphy.state))
		mt76_txq_schedule_all(&dev->mphy);
	mt76_worker_disable(&dev->mt76.tx_worker);
	tasklet_disable(&dev->mt76.irq_tasklet);
	mt76_wr(dev, dev->irq_map->host_irq_enable, 0);
	mt76_for_each_q_rx(&dev->mt76, i) {
		napi_disable(&dev->mt76.napi[i]);
	}
	napi_disable(&dev->mt76.tx_napi);

	mt76_connac2_tx_token_put(&dev->mt76);
	idr_init(&dev->mt76.token);

	err = mt792x_wpdma_reset(dev, true);
	mutex_lock(&dev->mt76.mcu.mutex);
	skb_queue_purge(&dev->mt76.mcu.res_q);
	if (!err)
		err = mt7932_cal_ack_new_epoch(dev);
	mutex_unlock(&dev->mt76.mcu.mutex);
	dma_ready = !err;
	if (err)
		mt76_set_irq_mask(&dev->mt76, dev->irq_map->host_irq_enable, ~0,
				  0);
	tasklet_enable(&dev->mt76.irq_tasklet);

	mt76_for_each_q_rx(&dev->mt76, i) {
		napi_enable(&dev->mt76.napi[i]);
	}
	/* Balance NAPI/worker lifetimes for a retry or removal, but keep the
	 * failed transport masked and MCU_RESET set. Do not reload firmware or
	 * schedule polls on queues that DMA reset did not initialize.
	 */
	if (err)
		goto out;

	local_bh_disable();
	mt76_for_each_q_rx(&dev->mt76, i) {
		napi_schedule(&dev->mt76.napi[i]);
	}
	local_bh_enable();

	dev->fw_assert = false;
	clear_bit(MT76_MCU_RESET, &dev->mphy.state);

	/* Preserve any source already masked for a queued RX poll, using the
	 * current shadow under irq_lock.
	 */
	mt76_set_irq_mask(&dev->mt76, dev->irq_map->host_irq_enable, 0, 0);
	mt76_wr(dev, MT_PCIE_MAC_INT_ENABLE, mt792x_pcie_mac_irq_mask(dev));

	err = mt7932e_driver_own(dev);
	if (err)
		goto out;

	err = mt7932_run_firmware(dev);
	if (err)
		goto out;

	err = mt7932_mcu_set_eeprom(dev);
	if (err)
		goto out;

	err = mt7932_mac_init(dev);
	if (err)
		goto out;

	err = mt7932_mcu_start(&dev->phy);
out:

	napi_enable(&dev->mt76.tx_napi);
	if (dma_ready) {
		local_bh_disable();
		napi_schedule(&dev->mt76.tx_napi);
		local_bh_enable();
	}

	mt76_worker_enable(&dev->mt76.tx_worker);

	return err;
}
