// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2020 MediaTek Inc. */

#include <linux/fs.h>
#include <linux/firmware.h>
#include "mt7932.h"
#include "mcu.h"
#include "../mt76_connac2_mac.h"
#include "../mt792x_trace.h"

#define MT_STA_BFER BIT(0)
#define MT_STA_BFEE BIT(1)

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

static void mt7932_mcu_rssi_monitor_iter(void *priv, u8 *mac,
					 struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
	struct mt76_connac_rssi_notify_event *event = priv;
	enum nl80211_cqm_rssi_threshold_event nl_event;
	s32 rssi = le32_to_cpu(event->rssi[mvif->bss_conf.mt76.idx]);

	if (!rssi)
		return;

	if (!(vif->driver_flags & IEEE80211_VIF_SUPPORTS_CQM_RSSI))
		return;

	if (rssi > vif->bss_conf.cqm_rssi_thold)
		nl_event = NL80211_CQM_RSSI_THRESHOLD_EVENT_HIGH;
	else
		nl_event = NL80211_CQM_RSSI_THRESHOLD_EVENT_LOW;

	ieee80211_cqm_rssi_notify(vif, nl_event, rssi, GFP_KERNEL);
}

static void mt7932_mcu_rssi_monitor_event(struct mt792x_dev *dev,
					  struct sk_buff *skb)
{
	struct mt76_connac_rssi_notify_event *event;

	skb_pull(skb, sizeof(struct mt76_connac2_mcu_rxd));
	event = (struct mt76_connac_rssi_notify_event *)skb->data;

	ieee80211_iterate_active_interfaces_atomic(
		mt76_hw(dev), IEEE80211_IFACE_ITER_RESUME_ALL,
		mt7932_mcu_rssi_monitor_iter, event);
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
	case MCU_EVENT_SCHED_SCAN_DONE:
	case MCU_EVENT_SCAN_DONE:
		break; /* mac80211 owns scanning. */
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
	case MCU_EVENT_RSSI_NOTIFY:
		mt7932_mcu_rssi_monitor_event(dev, skb);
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
	    rxd->eid == MCU_EVENT_SCHED_SCAN_DONE ||
	    rxd->eid == MCU_EVENT_RSSI_NOTIFY ||
	    rxd->eid == MCU_EVENT_SCAN_DONE || rxd->eid == MCU_EVENT_TX_DONE ||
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

int mt7932_mcu_fw_log_2_host(struct mt792x_dev *dev, u8 ctrl)
{
	struct {
		u8 ctrl_val;
		u8 pad[3];
	} data = { .ctrl_val = ctrl };

	return mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(FWLOG_2_HOST), &data,
				 sizeof(data), false);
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

	return mt7932_mcu_fw_log_2_host(dev, 1);
}

int mt7932_mcu_set_tx(struct mt792x_dev *dev, struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (struct mt792x_vif *)vif->drv_priv;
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

		if (q->cw_min)
			e->cw_min = cpu_to_le16(q->cw_min);
		else
			e->cw_min = cpu_to_le16(5);

		if (q->cw_max)
			e->cw_max = cpu_to_le16(q->cw_max);
		else
			e->cw_max = cpu_to_le16(10);
	}

	ret = mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(SET_EDCA_PARMS), &req,
				sizeof(req), false);
	if (ret)
		return ret;

	if (!vif->bss_conf.he_support)
		return 0;

	for (ac = 0; ac < IEEE80211_NUM_ACS; ac++) {
		struct ieee80211_he_mu_edca_param_ac_rec *q;
		struct mu_edca *e;

		if (!mvif->bss_conf.queue_params[ac].mu_edca)
			continue;

		has_mu_edca = true;
		q = &mvif->bss_conf.queue_params[ac].mu_edca_param_rec;
		e = &(req_mu.edca[to_aci[ac]]);

		e->cw_min = q->ecw_min_max & 0xf;
		e->cw_max = (q->ecw_min_max & 0xf0) >> 4;
		e->aifsn = q->aifsn;
		e->timer = q->mu_edca_timer;
	}
	if (!has_mu_edca)
		return 0;

	return mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(SET_MU_EDCA_PARMS),
				 &req_mu, sizeof(req_mu), false);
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
	struct mt7932_rx_filter filter = {
		.filter = cpu_to_le32(0x6000000f),
	};

	/* Preserve the qualified mask; the high bits remain undecoded. */
	return mt76_mcu_send_msg(&dev->mt76, 0x0a, &filter, sizeof(filter),
				 false);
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
