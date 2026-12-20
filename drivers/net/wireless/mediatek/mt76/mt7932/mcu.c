// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2020 MediaTek Inc. */

#include <linux/fs.h>
#include <linux/firmware.h>
#include "mt7932.h"
#include "mcu.h"
#include "../mt76_connac2_mac.h"
#include "../mt792x_trace.h"

static int mt7932_mcu_read_eeprom(struct mt792x_dev *dev, u32 offset, u8 *val)
{
	struct mt7932_mcu_eeprom_info *res, req = {
		.addr = cpu_to_le32(
			round_down(offset, MT7932_EEPROM_BLOCK_SIZE)),
	};
	struct sk_buff *skb;
	int ret;

	ret = mt76_mcu_send_and_get_msg(&dev->mt76, MCU_EXT_QUERY(EFUSE_ACCESS),
					&req, sizeof(req), true, &skb);
	if (ret)
		return ret;

	if (skb->len < sizeof(*res)) {
		dev_kfree_skb(skb);
		return -EINVAL;
	}
	res = (struct mt7932_mcu_eeprom_info *)skb->data;

	*val = res->data[offset % MT7932_EEPROM_BLOCK_SIZE];
	dev_kfree_skb(skb);

	return 0;
}

static void mt7932_mcu_connection_loss_iter(void *priv, u8 *mac,
					    struct ieee80211_vif *vif)
{
	struct mt76_vif_link *mvif = (struct mt76_vif_link *)vif->drv_priv;
	struct mt76_connac_beacon_loss_event *event = priv;

	if (mvif->idx != event->bss_idx)
		return;

	if (!(vif->driver_flags & IEEE80211_VIF_BEACON_FILTER) ||
	    vif->type != NL80211_IFTYPE_STATION)
		return;

	ieee80211_connection_loss(vif);
}

static void mt7932_mcu_connection_loss_event(struct mt792x_dev *dev,
					     struct sk_buff *skb)
{
	struct mt76_connac_beacon_loss_event *event;
	struct mt76_phy *mphy = &dev->mt76.phy;

	skb_pull(skb, sizeof(struct mt76_connac2_mcu_rxd));
	event = (struct mt76_connac_beacon_loss_event *)skb->data;

	ieee80211_iterate_active_interfaces_atomic(
		mphy->hw, IEEE80211_IFACE_ITER_RESUME_ALL,
		mt7932_mcu_connection_loss_iter, event);
}

static void mt7932_mcu_low_power_event(struct mt792x_dev *dev,
				       struct sk_buff *skb)
{
	struct mt7932_mcu_lp_event {
		u8 state;
		u8 reserved[3];
	} __packed *event;

	skb_pull(skb, sizeof(struct mt76_connac2_mcu_rxd));
	event = (struct mt7932_mcu_lp_event *)skb->data;

	trace_lp_event(dev, event->state);
}

static void mt7932_mcu_tx_done_event(struct mt792x_dev *dev,
				     struct sk_buff *skb)
{
	struct mt7932_mcu_tx_done_event *event;

	skb_pull(skb, sizeof(struct mt76_connac2_mcu_rxd));
	event = (struct mt7932_mcu_tx_done_event *)skb->data;

	mt792x_connac2_mac_add_txs(dev, event->txs, MT792x_WTBL_SIZE);
}

static void mt7932_mcu_rx_unsolicited_event(struct mt792x_dev *dev,
					    struct sk_buff *skb)
{
	struct mt76_connac2_mcu_rxd *rxd;

	rxd = (struct mt76_connac2_mcu_rxd *)skb->data;
	switch (rxd->eid) {
	case 0x10:
		if (skb->len >= 60) {
			u8 *grant = skb->data + 36;
			bool allowed = mt7932_host_grant_allowed(dev, grant,
								 skb->len - 36);

			if (allowed && grant[0] < 4 &&
			    grant[1] == dev->phy.roc_token_id && !grant[2]) {
				dev->phy.roc_grant = true;
				wake_up(&dev->phy.roc_wait);
				if (grant[9] == MT7932_ROC_REQ_ROC &&
				    !test_bit(MT76_SCANNING, &dev->mphy.state))
					ieee80211_ready_on_channel(
						dev->mphy.hw);
				mod_timer(&dev->phy.roc_timer,
					  jiffies +
						  msecs_to_jiffies(
							  get_unaligned_le32(
								  grant + 12)));
			}
		}
		break;
	case MCU_EVENT_BSS_BEACON_LOSS:
		mt7932_mcu_connection_loss_event(dev, skb);
		break;
	case MCU_EVENT_DBG_MSG:
		/* Compressed firmware index records have no host-side decoder. */
		break;
	case MCU_EVENT_COREDUMP:
		if (!dev->fw_assert)
			mt76_wr(dev, 0x11484, 0x800);
		dev->fw_assert = true;
		wake_up(&dev->mt76.tx_wait);
		mt76_connac_mcu_coredump_event(&dev->mt76, skb, &dev->coredump);
		return;
	case MCU_EVENT_LP_INFO:
		mt7932_mcu_low_power_event(dev, skb);
		break;
	case MCU_EVENT_TX_DONE:
		mt7932_mcu_tx_done_event(dev, skb);
		break;
	default:
		break;
	}
	dev_kfree_skb(skb);
}

void mt7932_mcu_rx_event(struct mt792x_dev *dev, struct sk_buff *skb)
{
	struct mt76_connac2_mcu_rxd *rxd;

	if (skb_linearize(skb)) {
		dev_kfree_skb(skb);
		return;
	}

	/* Tap intrinsic APPLY errors before generic sequence filtering, even
	 * during firmware startup. Other chips are unchanged.
	 */
	if (mt7932_cal_ack_rx(dev, skb))
		return;
	if (skb->len < sizeof(*rxd)) {
		/* ROM replies use the separate short header consumed by the waiter. */
		if (skb->len >= MT7932_BOOT_HEADER_SIZE)
			mt76_mcu_rx_event(&dev->mt76, skb);
		else
			dev_kfree_skb(skb);
		return;
	}
	rxd = (struct mt76_connac2_mcu_rxd *)skb->data;
	mt7932_host_event(dev, skb);
	if (rxd->eid == MT7932_EVENT_RX_ADDBA ||
	    rxd->eid == MT7932_EVENT_RX_DELBA) {
		mt7932_ba_event(dev, skb);
		dev_kfree_skb(skb);
		return;
	}
	/* D7/D9 are unsolicited calibration events even with a nonzero
	 * sequence. Never let them satisfy an unrelated MCU waiter.
	 */
	if (skb->len >= sizeof(*rxd) &&
	    (rxd->eid == MT7932_EVENT_PRECAL_REQUEST ||
	     rxd->eid == MT7932_EVENT_PRECAL_DONE)) {
		dev_kfree_skb(skb);
		return;
	}

	if (skb->len >= 32 && get_unaligned_le16(skb->data + 26) == 0xe000) {
		mt76_mcu_rx_event(&dev->mt76, skb);
		return;
	}

	if (rxd->eid == 0x6) {
		mt76_mcu_rx_event(&dev->mt76, skb);
		return;
	}

	if (rxd->eid == 0x10 || rxd->ext_eid == MCU_EXT_EVENT_RATE_REPORT ||
	    rxd->eid == MCU_EVENT_BSS_BEACON_LOSS ||
	    rxd->eid == MCU_EVENT_TX_DONE ||
	    rxd->eid == MCU_EVENT_DBG_MSG || rxd->eid == MCU_EVENT_COREDUMP ||
	    rxd->eid == MCU_EVENT_LP_INFO || !rxd->seq)
		mt7932_mcu_rx_unsolicited_event(dev, skb);
	else
		mt76_mcu_rx_event(&dev->mt76, skb);
}

struct mt7932_phy_cap {
	u8 ht;
	u8 vht;
	u8 _5g;
	u8 max_bw;
	u8 nss;
	u8 dbdc;
	u8 tx_ldpc;
	u8 rx_ldpc;
	u8 tx_stbc;
	u8 rx_stbc;
	u8 hw_path;
	u8 he;
} __packed;

struct mt7932_nic_caps {
	const struct mt7932_phy_cap *phy;
	const u8 *mac;
	const u8 *has_6ghz;
};

/* Validate all declared elements before changing any live capability. Unknown
 * tags and trailing bytes retain the existing forward-compatible behavior.
 */
static int mt7932_mcu_parse_nic_caps(const u8 *data, size_t size,
				     struct mt7932_nic_caps *caps)
{
	struct mt7932_cap_header {
		__le16 count;
		u8 reserved[2];
	} __packed;
	struct mt7932_cap_tlv {
		__le32 type;
		__le32 len;
	} __packed;
	const struct mt7932_cap_header *header = (const void *)data;
	size_t pos = sizeof(*header);
	unsigned int i, count;

	memset(caps, 0, sizeof(*caps));
	if (size < sizeof(*header))
		return -EINVAL;
	count = le16_to_cpu(header->count);
	if (count > (size - pos) / sizeof(struct mt7932_cap_tlv))
		return -EINVAL;
	for (i = 0; i < count; i++) {
		const struct mt7932_cap_tlv *tlv;
		const u8 *body;
		size_t len;

		if (size - pos < sizeof(*tlv))
			return -EINVAL;
		tlv = (const void *)(data + pos);
		pos += sizeof(*tlv);
		len = le32_to_cpu(tlv->len);
		if (len > size - pos)
			return -EINVAL;
		body = data + pos;
		switch (le32_to_cpu(tlv->type)) {
		case MT_NIC_CAP_6G:
			if (caps->has_6ghz || !len)
				return -EINVAL;
			caps->has_6ghz = body;
			break;
		case MT_NIC_CAP_MAC_ADDR:
			if (caps->mac || len < ETH_ALEN)
				return -EINVAL;
			caps->mac = body;
			break;
		case MT_NIC_CAP_PHY:
			if (caps->phy || len < sizeof(*caps->phy))
				return -EINVAL;
			caps->phy = (const void *)body;
			/* antenna_mask is eight bits; never shift by firmware data
			 * without validating its range first.
			 */
			if (!caps->phy->nss || caps->phy->nss > BITS_PER_BYTE)
				return -EINVAL;
			break;
		/* MT7932 tag 0x20 describes roaming, not MT7921 chip flags.
		 * SDIO resource quotas are not used by this PCIe driver.
		 */
		default:
			break;
		}
		pos += len;
	}
	return 0;
}

static void mt7932_mcu_parse_phy_cap(struct mt76_dev *dev,
				     const struct mt7932_phy_cap *cap)
{
	enum { WF0_24G, WF0_5G };

	dev->phy.antenna_mask = BIT(cap->nss) - 1;
	dev->phy.chainmask = dev->phy.antenna_mask;
	dev->phy.cap.has_2ghz = cap->hw_path & BIT(WF0_24G);
	dev->phy.cap.has_5ghz = cap->hw_path & BIT(WF0_5G);
}

static int mt7932_mcu_get_nic_capability(struct mt792x_phy *mphy)
{
	struct mt76_phy *phy = mphy->mt76;
	struct mt7932_nic_caps caps;
	struct sk_buff *skb;

	int ret;

	ret = mt76_mcu_send_and_get_msg(phy->dev, MCU_CE_CMD(GET_NIC_CAPAB),
					NULL, 0, true, &skb);
	if (ret)
		return ret;
	ret = mt7932_mcu_parse_nic_caps(skb->data, skb->len, &caps);
	if (ret)
		goto out;
	if (caps.has_6ghz)
		phy->cap.has_6ghz = caps.has_6ghz[0];
	if (caps.mac && is_valid_ether_addr(caps.mac))
		memcpy(phy->macaddr, caps.mac, ETH_ALEN);
	if (caps.phy)
		mt7932_mcu_parse_phy_cap(phy->dev, caps.phy);
out:
	dev_kfree_skb(skb);

	return ret;
}

int mt7932_run_firmware(struct mt792x_dev *dev)
{
	int err;

	err = mt7932_load_firmware(dev);
	if (err)
		return err;

	err = mt7932_mcu_get_nic_capability(&dev->phy);
	if (err)
		return err;

	set_bit(MT76_STATE_MCU_RUNNING, &dev->mphy.state);

	return 0;
}

int mt7932_mcu_set_tx(struct mt792x_dev *dev, struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	struct mt7932_vif *mvif_priv = mt7932_vif_priv(mvif);
	struct edca {
		__le16 cw_min;
		__le16 cw_max;
		__le16 txop;
		__le16 aifs;
		u8 guardtime;
		u8 acm;
	} __packed;
	struct mt7932_mcu_tx {
		struct edca edca[IEEE80211_NUM_ACS];
		u8 bss_idx;
		u8 qos;
		u8 wmm_idx;
		u8 pad;
	} __packed req = {
		.bss_idx = mvif->bss_conf.mt76.idx,
		.qos = vif->bss_conf.qos,
		.wmm_idx = mvif->bss_conf.mt76.wmm_idx,
	};
	struct mu_edca {
		u8 cw_min;
		u8 cw_max;
		u8 aifsn;
		u8 acm;
		u8 timer;
		u8 padding[3];
	};
	struct mt7932_mcu_mu_tx {
		u8 ver;
		u8 pad0;
		__le16 len;
		u8 bss_idx;
		u8 qos;
		u8 wmm_idx;
		u8 pad1;
		struct mu_edca edca[IEEE80211_NUM_ACS];
		u8 pad3[32];
	} __packed req_mu = {
		.ver = 2,
		.len = cpu_to_le16(sizeof(req_mu)),
		.bss_idx = mvif->bss_conf.mt76.idx,
		.qos = vif->bss_conf.qos,
		.wmm_idx = mvif->bss_conf.mt76.wmm_idx,
	};
	static const int to_aci[] = { 1, 0, 2, 3 };
	bool has_mu_edca = false;
	int ac, ret;

	for (ac = 0; ac < IEEE80211_NUM_ACS; ac++) {
		struct ieee80211_tx_queue_params *q =
			&mvif->bss_conf.queue_params[ac];
		struct edca *e = &req.edca[to_aci[ac]];

		e->aifs = cpu_to_le16(q->aifs);
		e->txop = cpu_to_le16(q->txop);
		e->acm = q->acm;
		/* CMD 0x1D takes raw contention window values (2^ECW - 1). */
		e->cw_min = cpu_to_le16(q->cw_min ?: 15);
		e->cw_max = cpu_to_le16(q->cw_max ?: 1023);
	}

	ret = mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(SET_EDCA_PARMS), &req,
				sizeof(req), false);
	if (ret)
		return ret;

	if (!vif->bss_conf.he_support && !mvif_priv->mu_edca_active)
		return 0;

	/* Inactive/reset MU-EDCA ACs use {15, 15, aifsn=0, acm=0, timer=255}. */
	for (ac = 0; ac < IEEE80211_NUM_ACS; ac++) {
		req_mu.edca[ac].cw_min = 15;
		req_mu.edca[ac].cw_max = 15;
		req_mu.edca[ac].aifsn = 0;
		req_mu.edca[ac].acm = 0;
		req_mu.edca[ac].timer = 255;
	}

	if (vif->bss_conf.he_support) {
		for (ac = 0; ac < IEEE80211_NUM_ACS; ac++) {
			struct ieee80211_he_mu_edca_param_ac_rec *q;
			struct mu_edca *e;

			if (!mvif->bss_conf.queue_params[ac].mu_edca)
				continue;

			has_mu_edca = true;
			q = &mvif->bss_conf.queue_params[ac].mu_edca_param_rec;
			e = &req_mu.edca[to_aci[ac]];

			e->cw_min = q->ecw_min_max & 0x0f;
			e->cw_max = (q->ecw_min_max >> 4) & 0x0f;
			/* q->aifsn is the 802.11ax ACI/AIFSN octet:
			 * bits [3:0] = AIFSN, bit 4 = ACM, bits [6:5] = ACI.
			 */
			e->aifsn = q->aifsn & 0x0f;
			e->acm = (q->aifsn >> 4) & 0x01;
			e->timer = q->mu_edca_timer;
		}
	}

	if (!has_mu_edca && !mvif_priv->mu_edca_active)
		return 0;

	ret = mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(SET_MU_EDCA_PARMS),
				&req_mu, sizeof(req_mu), false);
	if (!ret)
		mvif_priv->mu_edca_active = has_mu_edca;
	return ret;
}

int mt7932_mcu_set_sr_params(struct mt792x_dev *dev, struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	const struct ieee80211_he_obss_pd *obss_pd = &vif->bss_conf.he_obss_pd;
	struct mt7932_sr_params req = {
		.bss_idx = mvif->bss_conf.mt76.idx,
	};

	if (vif->cfg.assoc && vif->bss_conf.he_support) {
		req.sr_control = obss_pd->sr_ctrl;
		if (obss_pd->sr_ctrl & IEEE80211_HE_SPR_NON_SRG_OFFSET_PRESENT)
			req.non_srg_obss_pd_max_offset =
				obss_pd->non_srg_max_offset;
		if (obss_pd->sr_ctrl &
		    IEEE80211_HE_SPR_SRG_INFORMATION_PRESENT) {
			req.srg_obss_pd_min_offset = obss_pd->min_offset;
			req.srg_obss_pd_max_offset = obss_pd->max_offset;
			memcpy(req.srg_bss_color_bitmap,
			       obss_pd->bss_color_bitmap,
			       sizeof(req.srg_bss_color_bitmap));
			memcpy(req.srg_partial_bssid_bitmap,
			       obss_pd->partial_bssid_bitmap,
			       sizeof(req.srg_partial_bssid_bitmap));
		}
	}

	return mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_SET_SR_PARAMS, &req,
				 sizeof(req), false);
}

static void mt7932_power_alpha2(struct mt76_dev *mdev, u8 alpha2[4])
{
	memset(alpha2, 0, 4);
	if (mdev->alpha2[0] == '0' && mdev->alpha2[1] == '0') {
		alpha2[0] = 'X';
		alpha2[1] = 'Z';
	} else {
		alpha2[0] = mdev->alpha2[0];
		alpha2[1] = mdev->alpha2[1];
	}
}

static void mt7932_power_chan_span(enum nl80211_band band, u8 ch, u8 *first,
				   u8 *last)
{
	*first = ch;
	*last = ch;

	if (band == NL80211_BAND_6GHZ) {
		if (ch == 2 || (ch % 4) == 1)
			return;
		if ((ch % 32) == 15) {
			*first = ch - 14;
			*last = ch + 14;
		} else if ((ch % 16) == 7) {
			*first = ch - 6;
			*last = ch + 6;
		} else if ((ch % 4) == 3) {
			*first = ch - 2;
			*last = ch + 2;
		}
		return;
	}

	if (band == NL80211_BAND_5GHZ) {
		switch (ch) {
		case 50:
		case 114:
		case 163:
			*first = ch - 14;
			*last = ch + 14;
			break;
		case 42:
		case 58:
		case 106:
		case 122:
		case 138:
		case 155:
		case 171:
			*first = ch - 6;
			*last = ch + 6;
			break;
		case 38:
		case 46:
		case 54:
		case 62:
		case 102:
		case 110:
		case 118:
		case 126:
		case 134:
		case 142:
		case 151:
		case 159:
		case 167:
		case 175:
			*first = ch - 2;
			*last = ch + 2;
			break;
		default:
			break;
		}
	}
}

static s8 mt7932_clamp_half_dbm(int val)
{
	return clamp_t(int, val, MT7932_POWER_MIN_HALF_DBM,
		       MT7932_POWER_MAX_HALF_DBM);
}

static void mt7932_fill_rate_group(s8 *dst, int limit_half_dbm, bool is_6ghz)
{
	/* 3 antenna configs (SISO, CDD, MIMO) x 3 MCS groups (L, M, H).
	 * On 6 GHz apply the per-chain EIRP split (MIMO -3 dB, CDD -6 dB).
	 */
	s8 siso = mt7932_clamp_half_dbm(limit_half_dbm);
	s8 cdd = mt7932_clamp_half_dbm(limit_half_dbm - (is_6ghz ? 12 : 6));
	s8 mimo = mt7932_clamp_half_dbm(limit_half_dbm - 6);
	int i;

	for (i = 0; i < 3; i++) {
		dst[i] = siso;
		dst[3 + i] = cdd;
		dst[6 + i] = mimo;
	}
}

static void mt7932_build_power_channel(struct mt792x_dev *dev,
				       enum nl80211_band band, u8 ch_num,
				       bool vlp,
				       struct mt7932_power_channel *out,
				       s8 *ofdm_limit_out)
{
	struct mt76_phy *mphy = &dev->mphy;
	struct mt7932_dev *priv = mt7932_priv(dev);
	struct ieee80211_supported_band *sband;
	u8 first, last;
	int tx_pwr, reg_limit = MT7932_POWER_MAX_HALF_DBM;
	int min_psd = 127, i;
	bool has_psd = false, found_enabled = false;
	/* RU26..RU996x2 10*log10(BW_MHz) offsets in dB for PSD-limited 6 GHz */
	static const int ru_psd_offset_db[7] = { 3, 6, 9, 13, 16, 19, 22 };
	/* Map RU group index -> TPE BW index (0=20, 1=40, 2=80, 3=160 MHz) */
	static const u8 ru_to_tpe_bw[7] = { 0, 0, 0, 0, 1, 2, 3 };
	int ofdm_lim;

	switch (band) {
	case NL80211_BAND_2GHZ:
		sband = &mphy->sband_2g.sband;
		break;
	case NL80211_BAND_5GHZ:
		sband = &mphy->sband_5g.sband;
		break;
	default:
		sband = &mphy->sband_6g.sband;
		break;
	}

	tx_pwr = mphy->hw->conf.power_level > 0 ?
			 2 * mphy->hw->conf.power_level :
			 MT7932_POWER_MAX_HALF_DBM;
	reg_limit = min(reg_limit, tx_pwr);

	mt7932_power_chan_span(band, ch_num, &first, &last);
	for (i = 0; i < sband->n_channels; i++) {
		struct ieee80211_channel *c = &sband->channels[i];
		int ch_lim;

		if (c->hw_value < first || c->hw_value > last)
			continue;
		if (c->flags & IEEE80211_CHAN_DISABLED)
			continue;
		found_enabled = true;
		ch_lim = 2 * c->max_reg_power;
		ch_lim = mt76_get_sar_power(mphy, c, ch_lim);
		reg_limit = min(reg_limit, ch_lim);
		if (band == NL80211_BAND_6GHZ &&
		    (c->flags & IEEE80211_CHAN_PSD)) {
			has_psd = true;
			min_psd = min_t(int, min_psd, c->psd);
		}
	}

	if (!found_enabled)
		reg_limit = min(reg_limit, 20);
	if (vlp)
		reg_limit = min(reg_limit, MT7932_POWER_VLP_MAX_HALF_DBM);

	out->channel = ch_num;
	memset(out->rate_limit, MT7932_POWER_UNSET, sizeof(out->rate_limit));

	if (band == NL80211_BAND_2GHZ) {
		s8 lim = mt7932_clamp_half_dbm(reg_limit);

		out->rate_limit[0] = lim; /* CCK */
		memset(&out->rate_limit[1], lim, 3); /* OFDM */
		/* HT20, HT40 */
		mt7932_fill_rate_group(&out->rate_limit[4], reg_limit, false);
		mt7932_fill_rate_group(&out->rate_limit[13], reg_limit, false);
		/* RU26..RU484 */
		for (i = 0; i < 5; i++)
			mt7932_fill_rate_group(&out->rate_limit[58 + i * 9],
					       reg_limit, false);
		ofdm_lim = reg_limit;
	} else if (band == NL80211_BAND_5GHZ) {
		s8 lim = mt7932_clamp_half_dbm(reg_limit);

		memset(&out->rate_limit[1], lim, 3); /* OFDM */
		/* HT20, HT40, VHT20..VHT160, RU26..RU996x2 (13 groups) */
		for (i = 0; i < 13; i++)
			mt7932_fill_rate_group(&out->rate_limit[4 + i * 9],
					       reg_limit, false);
		ofdm_lim = reg_limit;
	} else {
		/* 6 GHz: OFDM + RU26..RU996x2 only; CCK/HT/VHT stay UNSET. */
		int lim_20 = reg_limit;

		if (has_psd)
			lim_20 = min(lim_20, 2 * (min_psd + 13));
		if (!vlp && priv->tpe_max_eirp_half_dbm[0] != MT7932_POWER_UNSET)
			lim_20 = min_t(int, lim_20,
				       priv->tpe_max_eirp_half_dbm[0]);

		memset(&out->rate_limit[1], mt7932_clamp_half_dbm(lim_20), 3);
		for (i = 0; i < 7; i++) {
			int ru_lim = reg_limit;
			s8 tpe_cap = priv->tpe_max_eirp_half_dbm[ru_to_tpe_bw[i]];

			if (has_psd)
				ru_lim = min(ru_lim,
					     2 * (min_psd + ru_psd_offset_db[i]));
			if (!vlp && tpe_cap != MT7932_POWER_UNSET)
				ru_lim = min_t(int, ru_lim, tpe_cap);

			mt7932_fill_rate_group(&out->rate_limit[58 + i * 9],
					       ru_lim, true);
		}
		ofdm_lim = lim_20;
	}

	if (ofdm_limit_out)
		*ofdm_limit_out = mt7932_clamp_half_dbm(ofdm_lim);

	if (!vlp && mphy->chandef.chan &&
	    mphy->chandef.chan->band == band &&
	    mphy->chandef.chan->hw_value == ch_num)
		mt76_connac_set_txpower_cur(mphy,
					    mt7932_clamp_half_dbm(ofdm_lim));
}

static int mt7932_mcu_send_power_band(struct mt792x_dev *dev,
				      enum nl80211_band band,
				      const u8 *ch_list, size_t n_chan,
				      u8 fw_band, u8 flags, bool vlp)
{
	size_t i, batch_count = DIV_ROUND_UP(n_chan, MT7932_POWER_MAX_CHANNELS);
	size_t idx = 0;

	for (i = 0; i < batch_count; i++) {
		size_t num_ch = min_t(size_t, MT7932_POWER_MAX_CHANNELS,
				      n_chan - idx);
		size_t len = sizeof(struct mt7932_power_limit_hdr) +
			     num_ch * sizeof(struct mt7932_power_channel);
		struct mt7932_power_limit_hdr *hdr;
		struct mt7932_power_channel *chans;
		struct sk_buff *skb;
		size_t j;
		int ret;

		skb = mt76_mcu_msg_alloc(&dev->mt76, NULL, len);
		if (!skb)
			return -ENOMEM;

		hdr = skb_put_zero(skb, len);
		hdr->ver = MT7932_POWER_WIRE_VERSION;
		hdr->flags = flags;
		hdr->len = cpu_to_le16(len);
		hdr->n_chan = num_ch;
		hdr->band = fw_band;
		hdr->last_msg = i == batch_count - 1;
		hdr->sub_table = MT7932_PWR_SUBTABLE_PER_RATE;
		mt7932_power_alpha2(&dev->mt76, hdr->alpha2);

		chans = (void *)(hdr + 1);
		for (j = 0; j < num_ch; j++, idx++)
			mt7932_build_power_channel(dev, band, ch_list[idx], vlp,
						   &chans[j], NULL);

		ret = mt76_mcu_skb_send_msg(&dev->mt76, skb,
					    MCU_CE_CMD(SET_RATE_TX_POWER),
					    false);
		if (ret)
			return ret;
	}

	return 0;
}

static int mt7932_mcu_send_6g_unsupp(struct mt792x_dev *dev)
{
	struct mt7932_power_6g_unsupp *req;
	int ret;

	req = kzalloc(sizeof(*req), GFP_KERNEL);
	if (!req)
		return -ENOMEM;

	req->hdr.ver = MT7932_POWER_WIRE_VERSION;
	req->hdr.len = cpu_to_le16(sizeof(*req));
	req->hdr.band = MT7932_BAND_6GHZ;
	req->hdr.last_msg = 1;
	req->hdr.sub_table = MT7932_PWR_SUBTABLE_6G_UNSUPP;
	mt7932_power_alpha2(&dev->mt76, req->hdr.alpha2);

	ret = mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(SET_RATE_TX_POWER), req,
				sizeof(*req), false);
	kfree(req);
	return ret;
}

static int mt7932_mcu_send_6g_legacy_power(struct mt792x_dev *dev,
					   const u8 *ch_list, size_t n_chan)
{
	size_t i, batch_count = DIV_ROUND_UP(n_chan, MT7932_POWER_MAX_CHANNELS);
	size_t idx = 0;

	for (i = 0; i < batch_count; i++) {
		size_t num_ch = min_t(size_t, MT7932_POWER_MAX_CHANNELS,
				      n_chan - idx);
		size_t len = sizeof(struct mt7932_power_limit_hdr) +
			     num_ch * sizeof(struct mt7932_power_legacy_channel);
		struct mt7932_power_limit_hdr *hdr;
		struct mt7932_power_legacy_channel *chans;
		struct sk_buff *skb;
		size_t j;
		int ret;

		skb = mt76_mcu_msg_alloc(&dev->mt76, NULL, len);
		if (!skb)
			return -ENOMEM;

		hdr = skb_put_zero(skb, len);
		hdr->ver = MT7932_POWER_WIRE_VERSION;
		hdr->flags = MT7932_PWR_FLAG_PER_RATE |
			     FIELD_PREP(MT7932_PWR_MODE_MASK,
					mt7932_priv(dev)->pwr_mode_6g);
		hdr->len = cpu_to_le16(len);
		hdr->n_chan = num_ch;
		hdr->band = MT7932_BAND_6GHZ;
		hdr->last_msg = i == batch_count - 1;
		mt7932_power_alpha2(&dev->mt76, hdr->alpha2);

		chans = (void *)(hdr + 1);
		for (j = 0; j < num_ch; j++, idx++) {
			struct mt7932_power_channel tmp;
			s8 ofdm_lim;

			mt7932_build_power_channel(dev, NL80211_BAND_6GHZ,
						   ch_list[idx], false, &tmp,
						   &ofdm_lim);
			chans[j].channel = ch_list[idx];
			memset(chans[j].rate_limit, ofdm_lim,
			       sizeof(chans[j].rate_limit));
		}

		ret = mt76_mcu_skb_send_msg(&dev->mt76, skb,
					    MT7932_CMD_SET_6G_LEGACY_PWR,
					    false);
		if (ret)
			return ret;
	}

	return 0;
}

int mt7932_mcu_set_rate_txpower(struct mt792x_dev *dev)
{
	static const u8 ch_list_2g[] = {
		1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14
	};
	/* All 29 primary 20 MHz channels (incl. ch 181) + 24 wide-BW centers */
	static const u8 ch_list_5g[] = {
		36,  38,  40,  42,  44,  46,  48,  50,  52,  54,  56,
		58,  60,  62,  64,  100, 102, 104, 106, 108, 110, 112,
		114, 116, 118, 120, 122, 124, 126, 128, 132, 134, 136,
		138, 140, 142, 144, 149, 151, 153, 155, 157, 159, 161,
		163, 165, 167, 169, 171, 173, 175, 177, 181
	};
	/* All 110 6 GHz channels: ch 2 + 59 primary + 50 wide-BW centers */
	static const u8 ch_list_6g[] = {
		2,   1,   3,   5,   7,   9,   11,  13,  15,  17,  19,
		21,  23,  25,  27,  29,  33,  35,  37,  39,  41,  43,
		45,  47,  49,  51,  53,  55,  57,  59,  61,  65,  67,
		69,  71,  73,  75,  77,  79,  81,  83,  85,  87,  89,
		91,  93,  97,  99,  101, 103, 105, 107, 109, 111, 113,
		115, 117, 119, 121, 123, 125, 129, 131, 133, 135, 137,
		139, 141, 143, 145, 147, 149, 151, 153, 155, 157, 161,
		163, 165, 167, 169, 171, 173, 175, 177, 179, 181, 183,
		185, 187, 189, 193, 195, 197, 199, 201, 203, 205, 207,
		209, 211, 213, 215, 217, 219, 221, 225, 227, 229, 233
	};
	struct mt76_phy *mphy = &dev->mphy;
	struct mt7932_dev *priv = mt7932_priv(dev);
	int ret;

	static_assert(ARRAY_SIZE(ch_list_2g) == 14);
	static_assert(ARRAY_SIZE(ch_list_5g) == 53);
	static_assert(ARRAY_SIZE(ch_list_6g) == 110);

	if (mphy->cap.has_2ghz) {
		ret = mt7932_mcu_send_power_band(dev, NL80211_BAND_2GHZ,
						 ch_list_2g,
						 ARRAY_SIZE(ch_list_2g),
						 MT7932_BAND_2GHZ,
						 MT7932_PWR_FLAG_PER_RATE,
						 false);
		if (ret)
			return ret;
	}

	if (mphy->cap.has_5ghz) {
		ret = mt7932_mcu_send_power_band(dev, NL80211_BAND_5GHZ,
						 ch_list_5g,
						 ARRAY_SIZE(ch_list_5g),
						 MT7932_BAND_5GHZ,
						 MT7932_PWR_FLAG_PER_RATE,
						 false);
		if (ret)
			return ret;
	}

	if (mphy->cap.has_6ghz) {
		u8 flags_6g = MT7932_PWR_FLAG_PER_RATE |
			      FIELD_PREP(MT7932_PWR_MODE_MASK,
					 priv->pwr_mode_6g);
		u8 flags_vlp = MT7932_PWR_FLAG_PER_RATE |
			       MT7932_PWR_FLAG_VLP |
			       FIELD_PREP(MT7932_PWR_MODE_MASK,
					  MT7932_PWR_MODE_VLP);

		ret = mt7932_mcu_send_6g_unsupp(dev);
		if (ret)
			return ret;

		ret = mt7932_mcu_send_power_band(dev, NL80211_BAND_6GHZ,
						 ch_list_6g,
						 ARRAY_SIZE(ch_list_6g),
						 MT7932_BAND_6GHZ, flags_6g,
						 false);
		if (ret)
			return ret;

		ret = mt7932_mcu_send_power_band(dev, NL80211_BAND_6GHZ,
						 ch_list_6g,
						 ARRAY_SIZE(ch_list_6g),
						 MT7932_BAND_6GHZ, flags_vlp,
						 true);
		if (ret)
			return ret;

		ret = mt7932_mcu_send_6g_legacy_power(dev, ch_list_6g,
						      ARRAY_SIZE(ch_list_6g));
		if (ret)
			return ret;
	}

	return 0;
}

int mt7932_mcu_set_ap_power_limit(struct mt792x_dev *dev, bool enable,
				  int max_pwr_half_dbm)
{
	struct mt7932_ap_constraint_pwr req = {
		.ver = 1,
		.enable = enable ? 1 : 0,
		.max_pwr = enable ? clamp_t(int, max_pwr_half_dbm, 16, 40) : 0,
		.mode = 0x10,
	};

	return mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_SET_AP_CONSTRAINT_PWR,
				 &req, sizeof(req), false);
}

bool mt7932_update_6g_power_state(struct mt792x_dev *dev,
				  struct ieee80211_bss_conf *info, bool assoc)
{
	struct mt7932_dev *priv = mt7932_priv(dev);
	u8 mode = MT7932_PWR_MODE_LPI;
	s8 tpe[4];
	int i;
	bool changed;

	memset(tpe, MT7932_POWER_UNSET, sizeof(tpe));

	if (assoc) {
		const struct ieee80211_parsed_tpe *ptpe = &info->tpe;
		const struct ieee80211_parsed_tpe_eirp *eirp[2] = {
			&ptpe->max_local[0],
			&ptpe->max_reg_client[0],
		};
		const struct ieee80211_parsed_tpe_psd *psd[2] = {
			&ptpe->psd_local[0],
			&ptpe->psd_reg_client[0],
		};
		static const int bw_psd_offset_half_db[4] = { 26, 32, 38, 44 };
		int k;

		switch (info->power_type) {
		case IEEE80211_REG_SP_AP:
			mode = MT7932_PWR_MODE_SP;
			break;
		case IEEE80211_REG_VLP_AP:
			mode = MT7932_PWR_MODE_VLP;
			break;
		case IEEE80211_REG_LPI_AP:
		case IEEE80211_REG_UNSET_AP:
		default:
			mode = MT7932_PWR_MODE_LPI;
			break;
		}

		for (k = 0; k < 2; k++) {
			if (!eirp[k]->valid || !eirp[k]->count)
				continue;
			for (i = 0; i < 4; i++) {
				u8 idx = min_t(u8, i, eirp[k]->count - 1);
				s8 val = eirp[k]->power[idx];

				if (val == MT7932_POWER_UNSET)
					continue;
				if (tpe[i] == MT7932_POWER_UNSET || val < tpe[i])
					tpe[i] = val;
			}
		}

		for (k = 0; k < 2; k++) {
			s8 min_psd_half = MT7932_POWER_UNSET;

			if (!psd[k]->valid || !psd[k]->count)
				continue;
			for (i = 0; i < psd[k]->count; i++) {
				s8 val = psd[k]->power[i];

				if (val == MT7932_POWER_UNSET)
					continue;
				if (min_psd_half == MT7932_POWER_UNSET ||
				    val < min_psd_half)
					min_psd_half = val;
			}
			if (min_psd_half == MT7932_POWER_UNSET)
				continue;
			for (i = 0; i < 4; i++) {
				s8 val = mt7932_clamp_half_dbm(
					(int)min_psd_half +
					bw_psd_offset_half_db[i]);

				if (tpe[i] == MT7932_POWER_UNSET || val < tpe[i])
					tpe[i] = val;
			}
		}
	}

	changed = priv->pwr_mode_6g != mode ||
		  memcmp(priv->tpe_max_eirp_half_dbm, tpe, sizeof(tpe));
	priv->pwr_mode_6g = mode;
	memcpy(priv->tpe_max_eirp_half_dbm, tpe, sizeof(tpe));
	return changed;
}

int mt7932_mcu_set_roc(struct mt792x_phy *phy, struct mt792x_vif *vif,
		       struct ieee80211_channel *chan, int duration,
		       enum mt7932_roc_req type, u8 token_id)
{
	int center_ch = ieee80211_frequency_to_channel(chan->center_freq);
	struct mt792x_dev *dev = phy->dev;
	struct mt7932_host_channel_request request = {
		.bss_index = vif->bss_conf.mt76.idx,
		.token = token_id,
		.primary_channel = chan->hw_value,
		.band = chan->band == NL80211_BAND_2GHZ ? 1 :
			chan->band == NL80211_BAND_5GHZ ? 2 :
							  3,
		.channel_s1 = center_ch,
		.request_type = type,
		.duration_ms = cpu_to_le32(duration),
	};

	static_assert(sizeof(request) == 24);
	if (phy->mt76->chandef.chan == chan) {
		int ret = mt7932_fill_channel_request(phy, &request);

		if (ret)
			return ret;
	}
	mt7932_host_roc_request(dev, &request);
	return mt76_mcu_send_msg(&dev->mt76, 0x1c, &request, sizeof(request),
				 false);
}

int mt7932_mcu_abort_roc(struct mt792x_phy *phy, struct mt792x_vif *vif,
			 u8 token_id)
{
	struct mt792x_dev *dev = phy->dev;
	struct mt7932_host_channel_request request = {
		.bss_index = vif->bss_conf.mt76.idx,
		.token = token_id,
		.action = 1,
	};

	return mt76_mcu_send_msg(&dev->mt76, 0x1c, &request, sizeof(request),
				 false);
}

int mt7932_mcu_set_eeprom(struct mt792x_dev *dev)
{
	struct mt7932_eeprom_header req = {
		.buffer_mode = EE_MODE_EFUSE,
		.format = EE_FORMAT_WHOLE,
	};
	const struct firmware *fw;
	u8 version, power;
	const char *name;
	int ret, offset;
	struct mt7932_eeprom_upload upload;

	ret = mt7932_mcu_read_eeprom(dev, 0x7a, &version);
	if (ret)
		return ret;
	ret = mt7932_mcu_read_eeprom(dev, 0x164, &power);
	if (ret)
		return ret;
	if ((version & 15) && power)
		return mt76_mcu_send_msg(&dev->mt76,
					 MCU_EXT_CMD(EFUSE_BUFFER_MODE), &req,
					 sizeof(req), true);
	name = version & 15 ? "mediatek/PPR_MT7932.bin" :
			      "mediatek/EEPROM_MT7932_1.bin";
	ret = request_firmware(&fw, name, dev->mt76.dev);
	if (ret)
		return ret;
	if ((version & 15) ? fw->size != 412 :
			     fw->size != 2560 ||
				     get_unaligned_le16(fw->data) != 0x7932) {
		ret = -EINVAL;
		goto release;
	}
	for (offset = 0; offset < fw->size; offset += 1024) {
		int size = min_t(size_t, 1024, fw->size - offset);

		upload.hdr.buffer_mode = version & 15 ? 2 : 1;
		upload.hdr.format =
			version & 15 ? 0 : 0x41 | ((offset / 1024) << 2);
		upload.hdr.len = cpu_to_le16(size);
		memcpy(upload.data, fw->data + offset, size);
		ret = mt76_mcu_send_msg(&dev->mt76,
					MCU_EXT_QUERY(EFUSE_BUFFER_MODE),
					&upload, sizeof(upload.hdr) + size,
					true);
		if (ret)
			break;
	}
release:
	release_firmware(fw);
	if (!ret && (version & 15))
		ret = mt7932_load_calibration(dev);
	return ret;
}

int mt7932_mcu_set_bss_pm(struct mt792x_dev *dev, struct ieee80211_vif *vif,
			  bool enable)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	struct {
		u8 bss_idx;
		u8 dtim_period;
		__le16 aid;
		__le16 bcn_interval;
		__le16 atim_window;
		u8 uapsd;
		u8 bmc_delivered_ac;
		u8 bmc_triggered_ac;
		u8 pad;
	} req = {
		.bss_idx = mvif->bss_conf.mt76.idx,
		.aid = cpu_to_le16(vif->cfg.aid),
		.dtim_period = vif->bss_conf.dtim_period,
		.bcn_interval = cpu_to_le16(vif->bss_conf.beacon_int),
	};
	struct {
		u8 bss_idx;
		u8 pad[3];
	} req_hdr = {
		.bss_idx = mvif->bss_conf.mt76.idx,
	};
	int err;

	err = mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(SET_BSS_ABORT), &req_hdr,
				sizeof(req_hdr), false);
	if (err < 0 || !enable)
		return err;

	return mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(SET_BSS_CONNECTED),
				 &req, sizeof(req), false);
}

int mt7932_mcu_sta_update(struct mt792x_dev *dev, struct ieee80211_sta *sta,
			  struct ieee80211_vif *vif, bool enable,
			  enum mt76_sta_info_state state)
{
	return mt7932_sta_update(dev, sta, vif, enable, state);
}

int mt7932_mcu_set_rxfilter(struct mt792x_dev *dev, u32 fif, u8 bit_op,
			    u32 bit_map)
{
	struct mt7932_dev *priv = mt7932_priv(dev);
	u32 policy = priv->rx_filter & MT7932_RXFILTER_POLICY_MASK;
	u32 low = fif ? (fif & MT7932_RXFILTER_LOW_MASK) :
			(priv->rx_filter & MT7932_RXFILTER_LOW_MASK);
	struct mt7932_rx_filter filter = {};

	if (!policy)
		policy = MT7932_RXFILTER_POLICY_DEFAULT;
	if (!low)
		low = MT7932_RXFILTER_LOW_MASK;

	priv->rx_filter = policy | low;
	filter.filter = cpu_to_le32(priv->rx_filter);

	return mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_SET_RX_FILTER, &filter,
				 sizeof(filter), false);
}

/* Public gen4m EVENT_RX_ADDBA/EVENT_RX_DELBA, not ED25 station TLVs. */
void mt7932_ba_event(struct mt792x_dev *dev, struct sk_buff *skb)
{
	const struct mt76_connac2_mcu_rxd *rxd = (const void *)skb->data;
	const struct mt7932_rx_addba_event *addba;
	const struct mt7932_rx_delba_event *delba;
	const u8 *body = skb->data + sizeof(*rxd);
	struct ieee80211_vif *vif;
	struct ieee80211_sta *sta;
	struct mt7932_sta *priv;
	struct mt76_wcid *wcid;
	u16 param, size = 0, ssn = 0;
	u8 idx, tid;
	bool add;

	if (rxd->eid != MT7932_EVENT_RX_ADDBA &&
	    rxd->eid != MT7932_EVENT_RX_DELBA)
		return;
	add = rxd->eid == MT7932_EVENT_RX_ADDBA;
	if (skb->len < sizeof(*rxd) + (add ? sizeof(*addba) : sizeof(*delba)) ||
	    body[0] < MT7932_STA_FLAT_FIRST_PEER)
		return;
	idx = body[0] - MT7932_STA_FLAT_FIRST_PEER;
	if (idx >= MT7932_HOST_PEER_LIMIT)
		return;
	if (add) {
		addba = (const void *)body;
		param = le16_to_cpu(addba->ba_parameter);
		tid = FIELD_GET(IEEE80211_ADDBA_PARAM_TID_MASK, param);
		size = FIELD_GET(IEEE80211_ADDBA_PARAM_BUF_SIZE_MASK, param);
		ssn = IEEE80211_SEQ_TO_SN(le16_to_cpu(addba->start_sequence));
		if (!size || size > IEEE80211_MAX_AMPDU_BUF_HE)
			return;
	} else {
		delba = (const void *)body;
		tid = delba->tid;
	}
	if (tid >= IEEE80211_FIRST_TSPEC_TSID)
		return;

	rcu_read_lock();
	wcid = rcu_dereference(dev->mt76.wcid[idx]);
	if (!wcid || !wcid->sta)
		goto out;
	sta = wcid_to_sta(wcid);
	priv = mt7932_sta_priv(sta);
	vif = container_of((void *)priv->mt792x.vif,
			   struct ieee80211_vif, drv_priv);
	spin_lock_bh(&priv->ba_lock);
	priv->rx_ba[tid].ssn = ssn;
	priv->rx_ba[tid].size = size;
	priv->rx_ba[tid].active = add;
	spin_unlock_bh(&priv->ba_lock);
	dev_dbg(dev->mt76.dev, "BA offload: add=%u wcid=%u tid=%u ssn=%u size=%u\n",
		add, idx, tid, ssn, size);
	if (add)
		ieee80211_start_rx_ba_session_offl(vif, sta->addr, tid);
	else
		ieee80211_stop_rx_ba_session_offl(vif, sta->addr, tid);
out:
	rcu_read_unlock();
}
