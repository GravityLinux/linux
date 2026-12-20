// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2020 MediaTek Inc. */

#include <linux/etherdevice.h>
#include <linux/hwmon.h>
#include <linux/hwmon-sysfs.h>
#include <linux/thermal.h>
#include <linux/firmware.h>
#include "mt7932.h"
#include "../mt76_connac2_mac.h"
#include "mcu.h"

int mt7932_mac_init(struct mt792x_dev *dev)
{
	int i;

	mt76_rmw_field(dev, MT_MDP_DCR1, MT_MDP_DCR1_MAX_RX_LEN, 1536);
	/* Deaggregation is independent of Ethernet header translation. */
	mt76_set(dev, MT_MDP_DCR0, MT_MDP_DCR0_DAMSDU_EN);
	mt76_clear(dev, MT_MDP_DCR0, MT_MDP_DCR0_RX_HDR_TRANS_EN);

	for (i = 0; i < MT792x_WTBL_SIZE; i++)
		mt792x_connac2_mac_wtbl_update(dev, i,
					       MT_WTBL_UPDATE_ADM_COUNT_CLEAR);

	return 0;
}

static int __mt7932_init_hardware(struct mt792x_dev *dev)
{
	int ret;

	ret = mt792x_mcu_init(dev);
	if (ret) {
		dev_err(dev->mt76.dev, "MCU initialization failed: %d\n", ret);
		goto out;
	}

	ret = mt76_eeprom_override(&dev->mphy);
	if (ret) {
		dev_err(dev->mt76.dev, "EEPROM override failed: %d\n", ret);
		goto out;
	}

	ret = mt7932_mcu_set_eeprom(dev);
	if (ret) {
		dev_err(dev->mt76.dev, "EEPROM initialization failed: %d\n",
			ret);
		goto out;
	}

	ret = mt7932_mac_init(dev);
out:
	return ret;
}

static int mt7932_init_hardware(struct mt792x_dev *dev)
{
	int ret, i;

	set_bit(MT76_STATE_INITIALIZED, &dev->mphy.state);

	for (i = 0; i < MT792x_MCU_INIT_RETRY_COUNT; i++) {
		int reset_ret;

		ret = __mt7932_init_hardware(dev);
		if (!ret)
			break;

		reset_ret = mt792x_init_reset(dev);
		if (reset_ret) {
			dev_err(dev->mt76.dev,
				"hardware init attempt %d failed: %d; reset failed: %d\n",
				i + 1, ret, reset_ret);
			return reset_ret;
		}
	}

	if (i == MT792x_MCU_INIT_RETRY_COUNT) {
		dev_err(dev->mt76.dev, "hardware init failed\n");
		return ret;
	}

	return 0;
}

void mt7932_set_stream_he_caps(struct mt792x_phy *phy)
{
	static const enum nl80211_band bands[] = {
		NL80211_BAND_2GHZ,
		NL80211_BAND_5GHZ,
		NL80211_BAND_6GHZ,
	};
	unsigned int b, i;

	mt792x_connac2_set_stream_he_caps(phy, true);

	/* MT7932 does not configure PFMU / explicit HE TxBF state on peers
	 * (pfmu_id = 0xffff). Do not advertise HE beamformee or sounding
	 * feedback capabilities that invite AP HE NDPA sounding loops.
	 */
	for (b = 0; b < ARRAY_SIZE(bands); b++) {
		struct ieee80211_sband_iftype_data *data = phy->iftype[bands[b]];

		for (i = 0; i < NUM_NL80211_IFTYPES; i++) {
			u8 *phy_cap = data[i].he_cap.he_cap_elem.phy_cap_info;

			/* MT7932 disables HE STBC TX/RX; byte 2 advertises
			 * UL_MU_FULL_MU_MIMO | UL_MU_PARTIAL_MU_MIMO (0xC0).
			 */
			phy_cap[2] &= ~(IEEE80211_HE_PHY_CAP2_NDP_4x_LTF_AND_3_2US |
					IEEE80211_HE_PHY_CAP2_STBC_TX_UNDER_80MHZ |
					IEEE80211_HE_PHY_CAP2_STBC_RX_UNDER_80MHZ);
			phy_cap[7] &= ~(IEEE80211_HE_PHY_CAP7_STBC_TX_ABOVE_80MHZ |
					IEEE80211_HE_PHY_CAP7_STBC_RX_ABOVE_80MHZ);
			phy_cap[4] &= ~(IEEE80211_HE_PHY_CAP4_SU_BEAMFORMEE |
					IEEE80211_HE_PHY_CAP4_BEAMFORMEE_MAX_STS_UNDER_80MHZ_MASK |
					IEEE80211_HE_PHY_CAP4_BEAMFORMEE_MAX_STS_ABOVE_80MHZ_MASK);
			phy_cap[5] &= ~(IEEE80211_HE_PHY_CAP5_NG16_SU_FEEDBACK |
					IEEE80211_HE_PHY_CAP5_NG16_MU_FEEDBACK);
			phy_cap[6] &= ~(IEEE80211_HE_PHY_CAP6_CODEBOOK_SIZE_42_SU |
					IEEE80211_HE_PHY_CAP6_CODEBOOK_SIZE_75_MU |
					IEEE80211_HE_PHY_CAP6_TRIG_SU_BEAMFORMING_FB |
					IEEE80211_HE_PHY_CAP6_TRIG_MU_BEAMFORMING_PARTIAL_BW_FB |
					IEEE80211_HE_PHY_CAP6_TRIG_CQI_FB);
			phy_cap[9] &= ~IEEE80211_HE_PHY_CAP9_NON_TRIGGERED_CQI_FEEDBACK;

			if (bands[b] == NL80211_BAND_6GHZ) {
				u16 cap_6g =
					IEEE80211_HE_6GHZ_CAP_MAX_AMPDU_LEN_EXP |
					u16_encode_bits(
						IEEE80211_VHT_CAP_MAX_MPDU_LENGTH_3895,
						IEEE80211_HE_6GHZ_CAP_MAX_MPDU_LEN) |
					IEEE80211_HE_6GHZ_CAP_TX_ANTPAT_CONS |
					IEEE80211_HE_6GHZ_CAP_RX_ANTPAT_CONS;

				data[i].he_6ghz_capa.capa = cpu_to_le16(cap_6g);
			}
		}
	}
}

static void mt7932_init_work(struct work_struct *work)
{
	struct mt792x_dev *dev =
		container_of(work, struct mt792x_dev, init_work);
	int ret;

	ret = mt7932_init_hardware(dev);
	if (ret)
		return;

	mt76_set_stream_caps(&dev->mphy, true);
	mt7932_set_stream_he_caps(&dev->phy);
	mt792x_config_mac_addr_list(dev);

	ret = mt76_register_device(&dev->mt76, true, mt76_rates,
				   ARRAY_SIZE(mt76_rates));
	if (ret) {
		dev_err(dev->mt76.dev, "register device failed\n");
		return;
	}

	dev->hw_init_done = true;
}

int mt7932_register_device(struct mt792x_dev *dev)
{
	struct ieee80211_hw *hw = mt76_hw(dev);
	int ret;

	dev->phy.dev = dev;
	dev->phy.mt76 = &dev->mt76.phy;
	dev->mt76.phy.priv = &dev->phy;
	dev->mt76.tx_worker.fn = mt792x_tx_worker;
	mt7932_priv(dev)->pwr_mode_6g = MT7932_PWR_MODE_LPI;
	memset(mt7932_priv(dev)->tpe_max_eirp_half_dbm, MT7932_POWER_UNSET,
	       sizeof(mt7932_priv(dev)->tpe_max_eirp_half_dbm));
	mt7932_priv(dev)->rx_filter = MT7932_RXFILTER_POLICY_DEFAULT |
				      MT7932_RXFILTER_LOW_MASK;

	INIT_DELAYED_WORK(&dev->pm.ps_work, mt792x_pm_power_save_work);
	INIT_WORK(&dev->pm.wake_work, mt792x_pm_wake_work);
	spin_lock_init(&dev->pm.wake.lock);
	mutex_init(&dev->pm.mutex);
	init_waitqueue_head(&dev->pm.wait);
	init_waitqueue_head(&dev->wait);

	spin_lock_init(&dev->pm.txq_lock);
	INIT_DELAYED_WORK(&dev->mphy.mac_work, mt792x_mac_work);
	INIT_DELAYED_WORK(&dev->coredump.work, mt7932_coredump_work);
	skb_queue_head_init(&dev->phy.scan_event_list);
	skb_queue_head_init(&dev->coredump.msg_list);

	INIT_WORK(&dev->reset_work, mt7932_mac_reset_work);
	INIT_WORK(&dev->init_work, mt7932_init_work);

	INIT_WORK(&dev->phy.roc_work, mt7932_roc_work);
	timer_setup(&dev->phy.roc_timer, mt792x_roc_timer, 0);
	init_waitqueue_head(&dev->phy.roc_wait);

	dev->pm.idle_timeout = MT792x_PM_TIMEOUT;
	dev->pm.stats.last_wake_event = jiffies;
	dev->pm.stats.last_doze_event = jiffies;

	dev->mt76.wcid_mask[MT7932_MGMT_WCID / 32] |=
		BIT(MT7932_MGMT_WCID % 32);
	dev->mt76.wcid_mask[0] |= BIT(MT7932_BMC_WCID);
	dev->mt76.global_wcid.idx = MT7932_MGMT_WCID;
	dev->mt76.global_wcid.hw_key_idx = -1;
	dev->mt76.global_wcid.tx_info |= MT_WCID_TX_INFO_SET;
	rcu_assign_pointer(dev->mt76.wcid[MT7932_MGMT_WCID],
			   &dev->mt76.global_wcid);

	ret = mt792x_init_wiphy(hw);
	if (ret)
		return ret;

	dev->mphy.sband_2g.sband.ht_cap.cap |= IEEE80211_HT_CAP_LDPC_CODING |
					       IEEE80211_HT_CAP_MAX_AMSDU;
	dev->mphy.sband_5g.sband.ht_cap.cap |= IEEE80211_HT_CAP_LDPC_CODING |
					       IEEE80211_HT_CAP_MAX_AMSDU;
	dev->mphy.sband_5g.sband.vht_cap.cap &= ~IEEE80211_VHT_CAP_MAX_MPDU_MASK;
	dev->mphy.sband_5g.sband.vht_cap.cap |=
		IEEE80211_VHT_CAP_MAX_MPDU_LENGTH_3895 |
		IEEE80211_VHT_CAP_MAX_A_MPDU_LENGTH_EXPONENT_MASK |
		IEEE80211_VHT_CAP_TX_ANTENNA_PATTERN |
		IEEE80211_VHT_CAP_RX_ANTENNA_PATTERN |
		IEEE80211_VHT_CAP_SU_BEAMFORMEE_CAPABLE |
		IEEE80211_VHT_CAP_MU_BEAMFORMEE_CAPABLE |
		(3 << IEEE80211_VHT_CAP_BEAMFORMEE_STS_SHIFT);
	dev->mphy.sband_5g.sband.vht_cap.cap |=
		IEEE80211_VHT_CAP_SUPP_CHAN_WIDTH_160MHZ |
		IEEE80211_VHT_CAP_SHORT_GI_160;

	dev->mphy.hw->wiphy->available_antennas_rx = dev->mphy.chainmask;
	dev->mphy.hw->wiphy->available_antennas_tx = dev->mphy.chainmask;

	queue_work(system_percpu_wq, &dev->init_work);

	return 0;
}
