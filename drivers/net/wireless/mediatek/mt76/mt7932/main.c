// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2020 MediaTek Inc. */

#include <linux/etherdevice.h>
#include <linux/platform_device.h>
#include <linux/pci.h>
#include <linux/module.h>
#include "mt7932.h"
#include "mcu.h"

static int mt7932_start(struct ieee80211_hw *hw)
{
	struct mt792x_phy *phy = mt792x_hw_phy(hw);

	return mt7932_host_start(phy->dev);
}

static void mt7932_stop(struct ieee80211_hw *hw, bool suspend)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);

	mt7932_host_stop(dev);
}

static int mt7932_add_interface(struct ieee80211_hw *hw,
				struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	struct mt792x_phy *phy = mt792x_hw_phy(hw);
	struct mt76_txq *mtxq;
	int idx, ret = 0;

	if (vif->type != NL80211_IFTYPE_STATION)
		return -EOPNOTSUPP;
	mt792x_mutex_acquire(dev);

	mvif->bss_conf.mt76.idx = MT7932_HOST_BSS;
	if (dev->mt76.vif_mask & BIT_ULL(mvif->bss_conf.mt76.idx)) {
		ret = -ENOSPC;
		goto out;
	}

	mvif->bss_conf.mt76.omac_idx = mvif->bss_conf.mt76.idx;
	mvif->phy = phy;
	mvif->bss_conf.vif = mvif;
	mvif->bss_conf.mt76.band_idx = 0;
	mvif->bss_conf.mt76.wmm_idx =
		mvif->bss_conf.mt76.idx % MT76_CONNAC_MAX_WMM_SETS;

	ret = mt7932_mcu_add_interface(dev, vif, mvif, true);
	if (ret)
		goto out;

	dev->mt76.vif_mask |= BIT_ULL(mvif->bss_conf.mt76.idx);
	phy->omac_mask |= BIT_ULL(mvif->bss_conf.mt76.omac_idx);

	idx = MT7932_BMC_WCID;

	INIT_LIST_HEAD(&mvif->sta.deflink.wcid.poll_list);
	mvif->sta.deflink.wcid.idx = idx;
	mvif->sta.deflink.wcid.tx_info |= MT_WCID_TX_INFO_SET;
	mt76_wcid_init(&mvif->sta.deflink.wcid, mvif->bss_conf.mt76.band_idx);

	mt792x_connac2_mac_wtbl_update(dev, idx,
				       MT_WTBL_UPDATE_ADM_COUNT_CLEAR);

	ewma_rssi_init(&mvif->bss_conf.rssi);

	rcu_assign_pointer(dev->mt76.wcid[idx], &mvif->sta.deflink.wcid);
	if (vif->txq) {
		mtxq = (struct mt76_txq *)vif->txq->drv_priv;
		mtxq->wcid = idx;
	}

	if (phy->chip_cap & MT792x_CHIP_CAP_RSSI_NOTIFY_EVT_EN)
		vif->driver_flags |= IEEE80211_VIF_SUPPORTS_CQM_RSSI;

	INIT_WORK(&mvif->csa_work, mt7932_csa_work);
	timer_setup(&mvif->csa_timer, mt792x_csa_timer, 0);
out:
	mt792x_mutex_release(dev);

	return ret;
}

static void mt7932_roc_iter(void *priv, u8 *mac, struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	struct mt792x_phy *phy = priv;

	mt7932_mcu_abort_roc(phy, mvif, phy->roc_token_id);
}

void mt7932_roc_abort_sync(struct mt792x_dev *dev)
{
	struct mt792x_phy *phy = &dev->phy;

	if (!test_and_clear_bit(MT76_STATE_ROC, &phy->mt76->state))
		return;

	timer_delete_sync(&phy->roc_timer);
	cancel_work(&phy->roc_work);

	ieee80211_iterate_interfaces(mt76_hw(dev),
				     IEEE80211_IFACE_ITER_RESUME_ALL,
				     mt7932_roc_iter, (void *)phy);
}

void mt7932_roc_work(struct work_struct *work)
{
	struct mt792x_phy *phy;
	bool scan;

	phy = (struct mt792x_phy *)container_of(work, struct mt792x_phy,
						roc_work);

	mt792x_mutex_acquire(phy->dev);
	if (!test_and_clear_bit(MT76_STATE_ROC, &phy->mt76->state)) {
		mt792x_mutex_release(phy->dev);
		return;
	}
	scan = test_bit(MT76_SCANNING, &phy->mt76->state);
	ieee80211_iterate_active_interfaces(phy->mt76->hw,
					    IEEE80211_IFACE_ITER_RESUME_ALL,
					    mt7932_roc_iter, phy);
	mt792x_mutex_release(phy->dev);
	if (!scan)
		ieee80211_remain_on_channel_expired(phy->mt76->hw);
}

static int mt7932_abort_roc(struct mt792x_phy *phy, struct mt792x_vif *vif)
{
	int err = 0;

	timer_delete_sync(&phy->roc_timer);
	cancel_work_sync(&phy->roc_work);

	mt792x_mutex_acquire(phy->dev);
	if (test_and_clear_bit(MT76_STATE_ROC, &phy->mt76->state))
		err = mt7932_mcu_abort_roc(phy, vif, phy->roc_token_id);
	mt792x_mutex_release(phy->dev);

	return err;
}

static int mt7932_set_roc(struct mt792x_phy *phy, struct mt792x_vif *vif,
			  struct ieee80211_channel *chan, int duration,
			  enum mt7932_roc_req type)
{
	int err;

	if (test_and_set_bit(MT76_STATE_ROC, &phy->mt76->state))
		return -EBUSY;

	phy->roc_grant = false;

	err = mt7932_mcu_set_roc(phy, vif, chan, duration, type,
				 ++phy->roc_token_id);
	if (err < 0) {
		clear_bit(MT76_STATE_ROC, &phy->mt76->state);
		goto out;
	}

	if (!wait_event_timeout(phy->roc_wait, phy->roc_grant, HZ)) {
		mt7932_mcu_abort_roc(phy, vif, phy->roc_token_id);
		clear_bit(MT76_STATE_ROC, &phy->mt76->state);
		err = -ETIMEDOUT;
	}

out:
	return err;
}

int mt7932_release_channel(struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (void *)vif->drv_priv;

	return mt7932_abort_roc(mvif->phy, mvif);
}

int mt7932_request_channel(struct ieee80211_vif *vif, enum mt7932_roc_req type)
{
	struct mt792x_vif *mvif = (void *)vif->drv_priv;
	struct mt792x_phy *phy = mvif->phy;
	int ret;

	/* Abort outside the mutex: the ROC worker also acquires it. */
	ret = mt7932_abort_roc(phy, mvif);
	if (ret)
		return ret;
	mt792x_mutex_acquire(phy->dev);
	ret = mt7932_set_roc(phy, mvif, phy->mt76->chandef.chan,
			     jiffies_to_msecs(HZ), type);
	mt792x_mutex_release(phy->dev);
	return ret;
}

int mt7932_set_channel(struct mt76_phy *mphy)
{
	return mt7932_host_tune(mphy->priv);
}

static int mt7932_config(struct ieee80211_hw *hw, int radio_idx, u32 changed)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	struct mt792x_phy *phy = mt792x_hw_phy(hw);
	int ret = 0;

	if (changed & IEEE80211_CONF_CHANGE_CHANNEL) {
		ret = mt7932_host_scan_prepare(dev);
		if (ret)
			return ret;
		ret = mt76_update_channel(phy->mt76);
		if (ret)
			return ret;
		/* The channel setter has released its reset/TX barrier before
		 * the native grant event is admitted by the host frontend.
		 */
		ret = mt7932_host_scan_switch(dev);
		if (ret)
			return ret;
		ieee80211_queue_delayed_work(hw, &dev->mphy.mac_work,
					     MT792x_WATCHDOG_TIME);
	}

	mt792x_mutex_acquire(dev);

	if (changed & IEEE80211_CONF_CHANGE_POWER)
		ret = mt7932_set_tx_sar_pwr(hw, NULL);

	mt792x_mutex_release(dev);

	return ret;
}

static void mt7932_configure_filter(struct ieee80211_hw *hw,
				    unsigned int changed_flags,
				    unsigned int *total_flags, u64 multicast)
{
#define MT7932_FILTER_FCSFAIL BIT(2)
#define MT7932_FILTER_CONTROL BIT(5)
#define MT7932_FILTER_OTHER_BSS BIT(6)
#define MT7932_FILTER_ENABLE BIT(31)

	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	u32 flags = MT7932_FILTER_ENABLE;

#define MT7932_FILTER(_fif, _type)                      \
	do {                                            \
		if (*total_flags & (_fif))              \
			flags |= MT7932_FILTER_##_type; \
	} while (0)

	MT7932_FILTER(FIF_FCSFAIL, FCSFAIL);
	MT7932_FILTER(FIF_CONTROL, CONTROL);
	MT7932_FILTER(FIF_OTHER_BSS, OTHER_BSS);

	mt792x_mutex_acquire(dev);
	mt7932_mcu_set_rxfilter(dev, flags, 0, 0);
	mt792x_mutex_release(dev);

	*total_flags &= (FIF_OTHER_BSS | FIF_FCSFAIL | FIF_CONTROL);
}

static void mt7932_bss_info_changed(struct ieee80211_hw *hw,
				    struct ieee80211_vif *vif,
				    struct ieee80211_bss_conf *info,
				    u64 changed)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	int ret;

	mt792x_mutex_acquire(dev);
	/* Emulated contexts keep the operating chandef on the PHY. */
	ret = mt7932_bss_update(dev, vif, vif->cfg.assoc);

	if (!ret && ((changed & BSS_CHANGED_ASSOC) ||
		     (vif->cfg.assoc && changed & (BSS_CHANGED_BEACON_INFO |
						   BSS_CHANGED_BEACON_INT))))
		ret = mt7932_mcu_set_bss_pm(dev, vif, vif->cfg.assoc);

	if (ret) {
		dev_err(dev->mt76.dev, "MT7932 BSS update failed: %d\n", ret);
		mt7932_host_fail(dev);
	}
	/* Firmware owns the doze state even with a host SME. Association
	 * must initialize it when mac80211's policy has not changed (for
	 * example, an interface that starts with power save disabled).
	 */
	if (!ret && changed & (BSS_CHANGED_PS | BSS_CHANGED_ASSOC))
		mt7932_host_update_ps(dev, vif);
	mt792x_mutex_release(dev);
}

int mt7932_mac_sta_add(struct mt76_dev *mdev, struct ieee80211_vif *vif,
		       struct ieee80211_sta *sta)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	struct mt792x_sta *msta = (struct mt792x_sta *)sta->drv_priv;
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	int ret, idx;

	if (sta->aid > MT7932_MAX_AID)
		return -ENOENT;

	idx = mt76_wcid_alloc(dev->mt76.wcid_mask, 13);
	if (idx < 0)
		return -ENOSPC;

	INIT_LIST_HEAD(&msta->deflink.wcid.poll_list);
	msta->vif = mvif;
	msta->deflink.wcid.sta = 1;
	msta->deflink.wcid.idx = idx;
	msta->deflink.wcid.phy_idx = mvif->bss_conf.mt76.band_idx;
	msta->deflink.wcid.tx_info |= MT_WCID_TX_INFO_SET;
	msta->deflink.last_txs = jiffies;
	msta->deflink.sta = msta;

	if (sta->tdls)
		set_bit(MT_WCID_FLAG_TDLS_PEER, &msta->deflink.wcid.flags);

	ret = mt76_connac_pm_wake(&dev->mphy, &dev->pm);
	if (ret)
		goto free_wcid;

	if (vif->type == NL80211_IFTYPE_STATION)
		mvif->wep_sta = msta;

	mt792x_connac2_mac_wtbl_update(dev, idx,
				       MT_WTBL_UPDATE_ADM_COUNT_CLEAR);

	ret = mt7932_mcu_sta_update(dev, sta, vif, true,
				    MT76_STA_INFO_STATE_NONE);
	if (ret && mvif->wep_sta == msta)
		mvif->wep_sta = NULL;

	mt76_connac_power_save_sched(&dev->mphy, &dev->pm);
	if (!ret)
		return 0;

free_wcid:
	mt76_wcid_mask_clear(dev->mt76.wcid_mask, idx);
	return ret;
}

int mt7932_mac_sta_event(struct mt76_dev *mdev, struct ieee80211_vif *vif,
			 struct ieee80211_sta *sta, enum mt76_sta_event ev)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	struct mt792x_sta *msta = (struct mt792x_sta *)sta->drv_priv;
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	int ret;

	if (sta->aid > MT7932_MAX_AID)
		return -ENOENT;

	if (mt7932_vif_priv(mvif)->roc_join_held && !sta->tdls &&
	    (ev == MT76_STA_EVENT_AUTHORIZE || ev == MT76_STA_EVENT_DISASSOC)) {
		mt7932_vif_priv(mvif)->roc_join_held = false;
		mt7932_abort_roc(mvif->phy, mvif);
	}

	if (ev != MT76_STA_EVENT_ASSOC)
		return 0;

	mt792x_mutex_acquire(dev);

	/* mac80211 publishes vif->cfg.assoc after the STA_ASSOC callback.
	 * The firmware peer must already see a connected BSS and its RLM.
	 */
	ret = mt7932_bss_update(dev, vif, true);
	if (ret)
		goto out;

	ewma_avg_signal_init(&msta->deflink.avg_ack_signal);

	mt792x_connac2_mac_wtbl_update(dev, msta->deflink.wcid.idx,
				       MT_WTBL_UPDATE_ADM_COUNT_CLEAR);
	memset(msta->deflink.airtime_ac, 0, sizeof(msta->deflink.airtime_ac));

	ret = mt7932_mcu_sta_update(dev, sta, vif, true,
				    MT76_STA_INFO_STATE_ASSOC);
out:
	if (ret)
		mt7932_host_fail(dev);

	mt792x_mutex_release(dev);

	return ret;
}

void mt7932_mac_sta_remove(struct mt76_dev *mdev, struct ieee80211_vif *vif,
			   struct ieee80211_sta *sta)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	struct mt792x_sta *msta = (struct mt792x_sta *)sta->drv_priv;

	mt7932_roc_abort_sync(dev);
	mt76_connac_free_pending_tx_skbs(&dev->pm, &msta->deflink.wcid);
	mt76_connac_pm_wake(&dev->mphy, &dev->pm);

	mt7932_mcu_sta_update(dev, sta, vif, false, MT76_STA_INFO_STATE_NONE);
	mt792x_connac2_mac_wtbl_update(dev, msta->deflink.wcid.idx,
				       MT_WTBL_UPDATE_ADM_COUNT_CLEAR);

	if (vif->type == NL80211_IFTYPE_STATION) {
		struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;

		mvif->wep_sta = NULL;
		mt7932_vif_priv(mvif)->roc_join_held = false;
		ewma_rssi_init(&mvif->bss_conf.rssi);
		mt7932_bss_update(dev, vif, false);
	}

	spin_lock_bh(&dev->mt76.sta_poll_lock);
	if (!list_empty(&msta->deflink.wcid.poll_list))
		list_del_init(&msta->deflink.wcid.poll_list);
	spin_unlock_bh(&dev->mt76.sta_poll_lock);

	mt76_connac_power_save_sched(&dev->mphy, &dev->pm);
}

static int mt7932_set_rts_threshold(struct ieee80211_hw *hw, int radio_idx,
				    u32 val)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	int ret;

	mt792x_mutex_acquire(dev);
	ret = mt76_connac_mcu_set_rts_thresh(&dev->mt76, val, 0);
	mt792x_mutex_release(dev);

	return ret;
}

static int mt7932_ampdu_action(struct ieee80211_hw *hw,
			       struct ieee80211_vif *vif,
			       struct ieee80211_ampdu_params *params)
{
	enum ieee80211_ampdu_mlme_action action = params->action;
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	struct ieee80211_sta *sta = params->sta;
	struct ieee80211_txq *txq = sta->txq[params->tid];
	struct mt792x_sta *msta = (struct mt792x_sta *)sta->drv_priv;
	u16 tid = params->tid;
	u16 ssn = params->ssn;
	struct mt76_txq *mtxq;

	int fw_ret;
	int ret = 0;

	if (!txq)
		return -EINVAL;

	mtxq = (struct mt76_txq *)txq->drv_priv;

	mt792x_mutex_acquire(dev);
	if (!mt7932_host_ready(dev) &&
	    (action == IEEE80211_AMPDU_RX_START ||
	     action == IEEE80211_AMPDU_TX_START ||
	     action == IEEE80211_AMPDU_TX_OPERATIONAL)) {
		ret = -ESHUTDOWN;
		goto out;
	}
	switch (action) {
	case IEEE80211_AMPDU_RX_START:
		fw_ret = mt76_rx_aggr_start(&dev->mt76, &msta->deflink.wcid,
					    tid, ssn, params->buf_size);
		if (fw_ret) {
			ret = fw_ret;
			break;
		}
		fw_ret = mt7932_mcu_set_rx_ba(dev, params, true);
		if (fw_ret) {
			mt76_rx_aggr_stop(&dev->mt76, &msta->deflink.wcid, tid);
			ret = fw_ret;
		}
		break;
	case IEEE80211_AMPDU_RX_STOP:
		mt76_rx_aggr_stop(&dev->mt76, &msta->deflink.wcid, tid);
		mt7932_mcu_set_rx_ba(dev, params, false);
		break;
	case IEEE80211_AMPDU_TX_OPERATIONAL:
		mtxq->aggr = true;
		mtxq->send_bar = false;
		fw_ret = mt7932_mcu_set_tx_ba(dev, params, true);
		if (fw_ret) {
			mtxq->aggr = false;
			ret = fw_ret;
		}
		break;
	case IEEE80211_AMPDU_TX_STOP_FLUSH:
	case IEEE80211_AMPDU_TX_STOP_FLUSH_CONT:
		mtxq->aggr = false;
		clear_bit(tid, &msta->deflink.wcid.ampdu_state);
		mt7932_mcu_set_tx_ba(dev, params, false);
		break;
	case IEEE80211_AMPDU_TX_START:
		set_bit(tid, &msta->deflink.wcid.ampdu_state);
		ret = IEEE80211_AMPDU_TX_START_IMMEDIATE;
		break;
	case IEEE80211_AMPDU_TX_STOP_CONT:
		mtxq->aggr = false;
		clear_bit(tid, &msta->deflink.wcid.ampdu_state);
		mt7932_mcu_set_tx_ba(dev, params, false);
		ieee80211_stop_tx_ba_cb_irqsafe(vif, sta->addr, tid);
		break;
	}
out:
	mt792x_mutex_release(dev);

	/* mac80211 ignores the TX_OPERATIONAL return value. */
	if (ret && action == IEEE80211_AMPDU_TX_OPERATIONAL)
		ieee80211_stop_tx_ba_session(sta, tid);

	return ret;
}

static int mt7932_sta_state(struct ieee80211_hw *hw, struct ieee80211_vif *vif,
			    struct ieee80211_sta *sta,
			    enum ieee80211_sta_state old_state,
			    enum ieee80211_sta_state new_state)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);

	if (dev->pm.ds_enable) {
		mt792x_mutex_acquire(dev);
		mt76_connac_sta_state_dp(&dev->mt76, old_state, new_state);
		mt792x_mutex_release(dev);
	}

	return mt76_sta_state(hw, vif, sta, old_state, new_state);
}

static int mt7932_set_antenna(struct ieee80211_hw *hw, int radio_idx,
			      u32 tx_ant, u32 rx_ant)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	struct mt792x_phy *phy = mt792x_hw_phy(hw);
	int max_nss = hweight8(hw->wiphy->available_antennas_tx);

	if (!tx_ant || tx_ant != rx_ant || ffs(tx_ant) > max_nss)
		return -EINVAL;

	if ((BIT(hweight8(tx_ant)) - 1) != tx_ant)
		return -EINVAL;

	mt792x_mutex_acquire(dev);

	phy->mt76->antenna_mask = tx_ant;
	phy->mt76->chainmask = tx_ant;

	mt76_set_stream_caps(phy->mt76, true);
	mt792x_connac2_set_stream_he_caps(phy, true);

	mt792x_mutex_release(dev);

	return 0;
}

int mt7932_set_tx_sar_pwr(struct ieee80211_hw *hw,
			  const struct cfg80211_sar_specs *sar)
{
	struct mt76_phy *mphy = hw->priv;

	if (sar) {
		int err = mt76_init_sar_power(hw, sar);

		if (err)
			return err;
	}
	mt792x_init_acpi_sar_power(mt792x_hw_phy(hw), !sar);

	return mt76_connac_mcu_set_rate_txpower(mphy);
}

static int mt7932_set_sar_specs(struct ieee80211_hw *hw,
				const struct cfg80211_sar_specs *sar)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	int ret;

	mt792x_mutex_acquire(dev);
	ret = mt7932_set_tx_sar_pwr(hw, sar);
	mt792x_mutex_release(dev);

	return ret;
}

static void mt7932_mgd_prepare_tx(struct ieee80211_hw *hw,
				  struct ieee80211_vif *vif,
				  struct ieee80211_prep_tx_info *info)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	const struct cfg80211_chan_def *ch =
		mvif->bss_conf.mt76.ctx ? &mvif->bss_conf.mt76.ctx->def :
					  &mvif->phy->mt76->chandef;
	u16 duration = info->duration ? info->duration : jiffies_to_msecs(HZ);

	if (!mt7932_host_ready(dev) || !mt7932_host_channel(ch) ||
	    !mt7932_host_mgmt_subtype(info->subtype)) {
		mt7932_host_fail(dev);
		return;
	}
	mt792x_mutex_acquire(dev);
	mt7932_set_roc(mvif->phy, mvif, ch->chan, duration,
		       MT7932_ROC_REQ_JOIN);
	mt792x_mutex_release(dev);
}

static void mt7932_mgd_complete_tx(struct ieee80211_hw *hw,
				   struct ieee80211_vif *vif,
				   struct ieee80211_prep_tx_info *info)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;

	/* Keep the join ROC until the station is authorized, so that it
	 * covers the 4-way handshake. mt7932_mac_sta_event() releases it.
	 */
	if (vif->type == NL80211_IFTYPE_STATION && info->success &&
	    (info->subtype == IEEE80211_STYPE_ASSOC_REQ ||
	     info->subtype == IEEE80211_STYPE_REASSOC_REQ)) {
		mt7932_vif_priv(mvif)->roc_join_held = true;
		return;
	}

	mt7932_abort_roc(mvif->phy, mvif);
}

void mt7932_csa_work(struct work_struct *work)
{
	struct mt792x_vif *mvif;
	struct mt792x_dev *dev;
	struct ieee80211_vif *vif;
	int ret;

	mvif = (struct mt792x_vif *)container_of(work, struct mt792x_vif,
						 csa_work);
	dev = mvif->phy->dev;
	vif = container_of((void *)mvif, struct ieee80211_vif, drv_priv);

	mt792x_mutex_acquire(dev);
	ret = mt76_connac_mcu_uni_set_chctx(mvif->phy->mt76,
					    &mvif->bss_conf.mt76, dev->new_ctx);
	mt792x_mutex_release(dev);

	ieee80211_chswitch_done(vif, !ret, 0);
}

static void mt7932_remove_interface(struct ieee80211_hw *hw,
				    struct ieee80211_vif *vif)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	struct mt792x_vif *mvif = (void *)vif->drv_priv;
	struct mt792x_bss_conf *mconf = &mvif->bss_conf;
	struct mt792x_link_sta *mlink = &mvif->sta.deflink;
	int idx = mlink->wcid.idx;

	mt792x_mutex_acquire(dev);
	mt76_connac_free_pending_tx_skbs(&dev->pm, &mlink->wcid);
	if (idx == MT7932_BMC_WCID &&
	    (dev->mt76.wcid_mask[0] & BIT(MT7932_BMC_WCID)) &&
	    (dev->mt76.vif_mask & BIT_ULL(mconf->mt76.idx)) &&
	    rcu_dereference_protected(dev->mt76.wcid[idx],
				      lockdep_is_held(&dev->mt76.mutex)) ==
		    &mlink->wcid &&
	    !dev->fw_assert && !dev->pm.suspended &&
	    !test_bit(MT76_RESET, &dev->mphy.state) &&
	    !test_bit(MT76_REMOVED, &dev->mphy.state))
		mt7932_mcu_add_interface(dev, vif, mvif, false);
	mt792x_mac_link_bss_cleanup(dev, mconf, mlink);
	mt792x_mutex_release(dev);
}

const struct ieee80211_ops mt7932_ops = {
	.tx = mt792x_tx,
	.start = mt7932_start,
	.stop = mt7932_stop,
	.add_interface = mt7932_add_interface,
	.remove_interface = mt7932_remove_interface,
	.config = mt7932_config,
	.conf_tx = mt792x_conf_tx,
	.configure_filter = mt7932_configure_filter,
	.bss_info_changed = mt7932_bss_info_changed,
	.sta_state = mt7932_sta_state,
	.sta_pre_rcu_remove = mt76_sta_pre_rcu_remove,
	.set_key = mt7932_host_set_key,
	.ampdu_action = mt7932_ampdu_action,
	.set_rts_threshold = mt7932_set_rts_threshold,
	.wake_tx_queue = mt76_wake_tx_queue,
	.release_buffered_frames = mt76_release_buffered_frames,
	.get_txpower = mt792x_get_txpower,
	.get_stats = mt792x_get_stats,
	.get_et_sset_count = mt792x_get_et_sset_count,
	.get_et_strings = mt792x_get_et_strings,
	.get_et_stats = mt792x_get_et_stats,
	.get_tsf = mt792x_get_tsf,
	.set_tsf = mt792x_set_tsf,
	.get_survey = mt76_get_survey,
	.get_antenna = mt76_get_antenna,
	.set_antenna = mt7932_set_antenna,
	.set_coverage_class = mt792x_set_coverage_class,
	.sta_statistics = mt792x_sta_statistics,
	.flush = mt792x_flush,
	.set_sar_specs = mt7932_set_sar_specs,
	.add_chanctx = ieee80211_emulate_add_chanctx,
	.remove_chanctx = ieee80211_emulate_remove_chanctx,
	.change_chanctx = ieee80211_emulate_change_chanctx,
	.mgd_prepare_tx = mt7932_mgd_prepare_tx,
	.mgd_complete_tx = mt7932_mgd_complete_tx,
	.switch_vif_chanctx = ieee80211_emulate_switch_vif_chanctx,
	.sw_scan_start = mt7932_host_sw_scan,
	.sw_scan_complete = mt7932_host_sw_scan_complete,
};
