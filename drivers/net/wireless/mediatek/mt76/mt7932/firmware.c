// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* MT7932 CONNAC2 boot transport, based on documented hardware behavior. */
#include <linux/firmware.h>
#include <linux/ktime.h>
#include <linux/pci.h>
#include <linux/unaligned.h>
#include "mt7932.h"
#include "mcu.h"
#include "regs.h"
#include "eeprom.h"
#include "../mt76_connac2_mac.h"

struct mt7932_shared_memory {
	void *cpu[3];
	dma_addr_t dma[3];
};

static void mt7932_shared_release(struct device *dev, void *res)
{
	struct mt7932_shared_memory *mem = res;
	int i;

	for (i = 0; i < ARRAY_SIZE(mem->cpu); i++)
		if (mem->cpu[i])
			dma_free_coherent(dev, SZ_16K, mem->cpu[i],
					  mem->dma[i]);
}

static int mt7932_publish_shared_memory(struct mt792x_dev *dev)
{
	struct mt7932_shared_memory *mem;
	struct device *device = dev->mt76.dev;
	int i;

	mem = devres_find(device, mt7932_shared_release, NULL, NULL);
	if (!mem) {
		mem = devres_alloc(mt7932_shared_release, sizeof(*mem),
				   GFP_KERNEL);
		if (!mem)
			return -ENOMEM;
		for (i = 0; i < ARRAY_SIZE(mem->cpu); i++) {
			mem->cpu[i] = dma_alloc_coherent(
				device, SZ_16K, &mem->dma[i], GFP_KERNEL);
			if (!mem->cpu[i] || upper_32_bits(mem->dma[i])) {
				mt7932_shared_release(device, mem);
				devres_free(mem);
				return -ENOMEM;
			}
		}
		devres_add(device, mem);
	}
	for (i = 0; i < ARRAY_SIZE(mem->cpu); i++)
		memset(mem->cpu[i], 0, SZ_16K);
	/* Firmware expects a 0x300-byte status block and 0x320-byte descriptors. */
	dma_wmb();
	mt76_wr(dev, MT7932_HOST_DMA_CONTROL0, MT7932_HOST_DMA_CONTROL0_INIT);
	mt76_wr(dev, MT7932_HOST_DMA_CONTROL1, MT7932_HOST_DMA_CONTROL1_INIT);
	mt76_wr(dev, MT7932_HOST_DMA_ADDR0, lower_32_bits(mem->dma[0]));
	mt76_wr(dev, MT7932_HOST_DMA_ADDR1, lower_32_bits(mem->dma[1]));
	mt76_wr(dev, MT7932_HOST_DMA_ADDR2, lower_32_bits(mem->dma[2]));
	return 0;
}

/* Replay the same two native probe-configuration records. Index39 is
 * inclusive (40 bitmap bytes); extension58 occupies the LAST byte. Their
 * generation/filtering semantics are not established by the public ABI.
 * Repeat before MLME/scan activation after every firmware initialization.
 */
static const u8 mt7932_privacy_ordinary[] = {
	WLAN_EID_SSID,
	WLAN_EID_SUPP_RATES,
	WLAN_EID_DS_PARAMS,
	WLAN_EID_HT_CAPABILITY,
	WLAN_EID_EXT_SUPP_RATES,
	WLAN_EID_BSS_COEX_2040,
	WLAN_EID_INTERWORKING,
	WLAN_EID_ADVERTISEMENT_PROTOCOL,
	WLAN_EID_EXT_CAPABILITY,
	WLAN_EID_VHT_CAPABILITY,
	WLAN_EID_VENDOR_SPECIFIC,
	WLAN_EID_EXTENSION,
};

static const u8 mt7932_privacy_extended[] = {
	WLAN_EID_EXT_HE_CAPABILITY,
	WLAN_EID_EXT_SHORT_SSID_LIST,
};

static int mt7932_probe_privacy(struct mt76_dev *mdev)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	struct mt7932_probe_privacy bitmap = {
		.last_bitmap_byte = sizeof(bitmap.bitmap) - 1,
	};
	struct mt7932_probe_privacy policy = {
		.subcommand = 1,
		.unknown_policy0 = 20,
		.unknown_policy1 = 20,
	};
	struct sk_buff *reply = NULL;
	int ret, i;

	mt7932_priv(dev)->mt7932_probe_ready = false;
	memset(mt7932_priv(dev)->mt7932_probe_bitmap, 0,
	       sizeof(mt7932_priv(dev)->mt7932_probe_bitmap));
	for (i = 0; i < ARRAY_SIZE(mt7932_privacy_ordinary); i++)
		bitmap.bitmap[mt7932_privacy_ordinary[i] / BITS_PER_BYTE] |=
			BIT(mt7932_privacy_ordinary[i] % BITS_PER_BYTE);
	for (i = 0; i < ARRAY_SIZE(mt7932_privacy_extended); i++)
		bitmap.bitmap[MT7932_PRIVACY_ORDINARY_BYTES +
			      mt7932_privacy_extended[i] / BITS_PER_BYTE] |=
			BIT(mt7932_privacy_extended[i] % BITS_PER_BYTE);
	ret = mt76_mcu_send_msg(mdev, MT7932_CMD_PROBE_PRIVACY, &bitmap,
				sizeof(bitmap), false);
	if (ret)
		return ret;
	ret = mt76_mcu_send_msg(mdev, MT7932_CMD_PROBE_PRIVACY, &policy,
				sizeof(policy), false);
	if (ret)
		return ret;
	/* Consume a synchronous capability reply before discovery starts. */
	ret = mt76_mcu_send_and_get_msg(mdev, MCU_CE_CMD(GET_NIC_CAPAB), NULL,
					0, true, &reply);
	if (!ret && !reply)
		ret = -EPROTO;
	if (reply)
		dev_kfree_skb(reply);
	if (!ret) {
		memcpy(mt7932_priv(dev)->mt7932_probe_bitmap, bitmap.bitmap,
		       sizeof(bitmap.bitmap));
		mt7932_priv(dev)->mt7932_probe_ready = true;
	}
	return ret;
}

/* Configure only explicitly requested extra IEs. The native policy record is
 * established at firmware initialization and is not changed here.
 */

static int mt7932_basic_config(struct mt76_dev *mdev)
{
	struct mt7932_basic_config basic = MT7932_BASIC_CONFIG_INITIALIZER(1);
	struct {
		u8 unknown_timing[2];
		u8 nss;
		u8 reserved;
	} __packed mlme = {
		.unknown_timing = { 7, 4 },
		.nss = hweight8(mdev->phy.antenna_mask),
	};
	/* Initialize firmware aggregation independently of host BA negotiation. */
	struct {
		u8 enable, reserved[3];
	} __packed tx_ampdu = { .enable = 1 }, rx_reject = {};
	/* Queue-management startup records observed on this 7932 firmware ABI. */
	struct mt7932_queue_management qm[] = {
		{ .unknown_0 = { 0x10, 0x11, 2, 0, 3, 0, 7, 0, 0x2f, 0, 2 } },
		{ .unknown_0 = { 0xe0, 0x6e, 2, 0, 0x0f, 0, 0xff, 3, 0, 0,
				 3 } },
		{ .unknown_0 = { 0x0f, 0, 1 } },
	};
	int ret = mt76_mcu_send_msg(mdev, MT7932_CMD_BASIC_CONFIG, &basic,
				    sizeof(basic), false);
	int i;

	if (ret)
		return ret;
	ret = mt7932_probe_privacy(mdev);
	if (ret)
		return ret;
	/* Firmware also uses this configuration for its default RX/TX NSS.
	 * NIC capabilities have been read before calibration is loaded.
	 * Preserve the native timing/count policy independently of host MLME.
	 */
	ret = mt76_mcu_send_msg(mdev, MT7932_CMD_SME_CONFIG, &mlme,
				sizeof(mlme), false);
	if (ret)
		return ret;
	ret = mt76_mcu_send_msg(mdev, MT7932_CMD_TX_AMPDU, &tx_ampdu,
				sizeof(tx_ampdu), false);
	if (ret)
		return ret;
	ret = mt76_mcu_send_msg(mdev, MT7932_CMD_ADDBA_REJECT, &rx_reject,
				sizeof(rx_reject), false);
	if (ret)
		return ret;
	for (i = 0; i < ARRAY_SIZE(qm); i++) {
		ret = mt76_mcu_send_msg(mdev, MT7932_CMD_QUEUE_MANAGEMENT,
					&qm[i], sizeof(qm[i]), false);
		if (ret)
			return ret;
	}
	return 0;
}

int mt7932_mcu_start(struct mt792x_phy *phy)
{
	struct mt76_dev *mdev = phy->mt76->dev;
	struct {
		u8 enabled;
		u8 reserved[3];
	} __packed sdb = {};
	struct mt7932_dbdc dbdc = {
		.version = 2,
		.len = cpu_to_le16(sizeof(dbdc)),
	};
	struct mt7932_nic_power power = {};
	int ret;

	ret = mt76_mcu_send_msg(mdev, MCU_CMD(NIC_POWER_CTRL), &power,
				sizeof(power), false);
	if (ret)
		return ret;
	/* Match the native single-radio startup: SDB controls antenna/core
	 * sharing separately from the ordinary DBDC command below.
	 */
	ret = mt76_mcu_send_msg(mdev, MT7932_CMD_SDB_SWITCH, &sdb, sizeof(sdb),
				false);
	if (ret)
		return ret;
	ret = mt76_mcu_send_msg(mdev, MT7932_CMD_DBDC, &dbdc, sizeof(dbdc),
				false);
	if (ret)
		return ret;
	ret = mt76_connac_mcu_set_channel_domain(phy->mt76);
	if (ret)
		return ret;
	set_bit(MT76_STATE_RUNNING, &phy->mt76->state);
	return 0;
}

static int mt7932_fill_rlm(struct mt792x_phy *phy,
			   const struct cfg80211_chan_def *ch, u8 bss_idx,
			   struct mt7932_rlm *rlm)
{
	if (!ch->chan)
		return -EINVAL;
	rlm->bss_idx = bss_idx;
	rlm->band = ch->chan->band == NL80211_BAND_2GHZ ? MT7932_BAND_2GHZ :
		    ch->chan->band == NL80211_BAND_5GHZ ? MT7932_BAND_5GHZ :
							  MT7932_BAND_6GHZ;
	rlm->primary_channel = ch->chan->hw_value;
	/* Firmware RLM and channel privilege retain the primary 40 MHz
	 * placement at wider widths, including HE operation on 6 GHz.
	 */
	if (ch->width != NL80211_CHAN_WIDTH_20 &&
	    ch->width != NL80211_CHAN_WIDTH_20_NOHT) {
		int center = cfg80211_chandef_primary(ch, NL80211_CHAN_WIDTH_40,
						      NULL);

		if (center < 0)
			return -EINVAL;
		rlm->secondary_channel_offset =
			center > ch->chan->center_freq ?
				IEEE80211_HT_PARAM_CHA_SEC_ABOVE :
				IEEE80211_HT_PARAM_CHA_SEC_BELOW;
	}
	rlm->short_slot_time = 1;
	switch (ch->width) {
	case NL80211_CHAN_WIDTH_80:
		rlm->vht_width = IEEE80211_VHT_CHANWIDTH_80MHZ;
		break;
	case NL80211_CHAN_WIDTH_160:
		rlm->vht_width = IEEE80211_VHT_CHANWIDTH_160MHZ;
		break;
	case NL80211_CHAN_WIDTH_80P80:
		rlm->vht_width = IEEE80211_VHT_CHANWIDTH_80P80MHZ;
		break;
	default:
		rlm->vht_width = IEEE80211_VHT_CHANWIDTH_USE_HT;
		break;
	}
	if (rlm->vht_width)
		rlm->center_channel1 =
			ieee80211_frequency_to_channel(ch->center_freq1);
	if (ch->center_freq2)
		rlm->center_channel2 =
			ieee80211_frequency_to_channel(ch->center_freq2);
	rlm->tx_nss = hweight8(phy->mt76->antenna_mask);
	rlm->rx_nss = rlm->tx_nss;

	return 0;
}

/* Channel privilege, BSS RLM and monitor commands use VHT width values. */
int mt7932_fill_channel_request(struct mt792x_phy *phy,
				struct mt7932_host_channel_request *request)
{
	struct mt7932_rlm rlm = {};
	int ret = mt7932_fill_rlm(phy, &phy->mt76->chandef, request->bss_index,
				  &rlm);

	if (ret)
		return ret;
	request->secondary_channel_offset = rlm.secondary_channel_offset;
	request->channel_width = rlm.vht_width;
	request->channel_s1 =
		ieee80211_frequency_to_channel(phy->mt76->chandef.center_freq1);
	request->channel_s2 = rlm.center_channel2;
	request->ap_width = request->channel_width;
	request->ap_s1 = request->channel_s1;
	request->ap_s2 = request->channel_s2;
	return 0;
}

int mt7932_mcu_set_channel(struct mt792x_phy *phy, u8 bss_idx)
{
	struct mt7932_rlm rlm = {};
	int ret = mt7932_fill_rlm(phy, &phy->mt76->chandef, bss_idx, &rlm);

	if (ret)
		return ret;
	return mt76_mcu_send_msg(phy->mt76->dev, MT7932_CMD_SET_RLM, &rlm,
				 sizeof(rlm), false);
}

/* Software ownership exists before mac80211 publishes the vif WCID. */
static int mt7932_host_bmc_preflight(struct mt792x_dev *dev,
				     struct ieee80211_vif *vif,
				     struct mt792x_vif *mvif)
{
	struct mt76_wcid *wcid;

	lockdep_assert_held(&dev->mt76.mutex);
	if (!mt7932_host_ready(dev) || dev->fw_assert || dev->pm.suspended ||
	    test_bit(MT76_RESET, &dev->mphy.state) ||
	    test_bit(MT76_REMOVED, &dev->mphy.state))
		return -ESHUTDOWN;
	if (vif->type != NL80211_IFTYPE_STATION ||
	    mvif->bss_conf.mt76.idx != MT7932_HOST_BSS ||
	    mvif->bss_conf.mt76.omac_idx != MT7932_HOST_BSS)
		return -EINVAL;
	if (!(dev->mt76.wcid_mask[0] & BIT(MT7932_BMC_WCID)))
		return -ENOSPC;
	wcid = rcu_dereference_protected(dev->mt76.wcid[MT7932_BMC_WCID],
					 lockdep_is_held(&dev->mt76.mutex));
	if (wcid && (wcid != &mvif->sta.deflink.wcid || wcid->sta ||
		     wcid->idx != MT7932_BMC_WCID))
		return -EBUSY;
	return 0;
}

int mt7932_mcu_add_interface(struct mt792x_dev *dev, struct ieee80211_vif *vif,
			     struct mt792x_vif *mvif, bool enable)
{
	struct mt7932_activate_bss activate = {};
	struct mt7932_ais_mac mac = {};
	int ret;

	ret = mt7932_host_bmc_preflight(dev, vif, mvif);
	if (ret)
		return ret;
	if (vif->type != NL80211_IFTYPE_STATION ||
	    mvif->bss_conf.mt76.idx > MT7932_DISCOVERY_BSS)
		return -EOPNOTSUPP;
	/* ACTIVATE_BSS binds the own address; AIS also sets its SME address. */
	if (enable && mvif->bss_conf.mt76.idx == MT7932_AIS_BSS) {
		mac.bss_idx = mvif->bss_conf.mt76.idx;
		ether_addr_copy(mac.mac, vif->addr);
		ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_AIS_MAC, &mac,
					sizeof(mac), false);
		if (ret)
			return ret;
	}
	activate.bss_idx = mvif->bss_conf.mt76.idx;
	activate.active = enable;
	activate.network_type = mvif->bss_conf.mt76.idx ? MT7932_NETWORK_P2P :
							  MT7932_NETWORK_AIS;
	activate.omac_idx = mvif->bss_conf.mt76.omac_idx;
	ether_addr_copy(activate.mac, vif->addr);
	/* The station interface owns the reserved BMC row. */
	activate.bmc_wcid = MT7932_BMC_WCID;
	activate.unknown_11 = 1;
	ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_ACTIVATE_BSS, &activate,
				sizeof(activate), false);

	return ret;
}

/* The flat legacy ABI retains the unused 22/33 Mb/s PBCC positions
 * between CCK and OFDM; mac80211 rate masks do not include those holes.
 */
#define MT7932_RATESET_CCK GENMASK(3, 0)
#define MT7932_RATESET_OFDM GENMASK(13, 6)
#define MT7932_MAC80211_RATESET_OFDM GENMASK(11, 4)

static u16 mt7932_legacy_rates(enum nl80211_band band, u32 rates)
{
	u16 cck = 0;

	if (band == NL80211_BAND_2GHZ) {
		cck = rates & MT7932_RATESET_CCK;
		rates = FIELD_GET(MT7932_MAC80211_RATESET_OFDM, rates);
	}
	return cck | FIELD_PREP(MT7932_RATESET_OFDM, rates);
}

int mt7932_bss_update(struct mt792x_dev *dev, struct ieee80211_vif *vif,
		      bool associated)
{
	struct mt792x_vif *mvif = (void *)vif->drv_priv;
	struct mt7932_vif *mvif_priv = mt7932_vif_priv(mvif);
	struct ieee80211_bss_conf *info = &vif->bss_conf;
	const struct cfg80211_chan_def *ch;
	struct mt7932_bss_info bss = {};
	u8 sta_base = MT7932_STA_FLAT_FIRST_PEER;
	int ret;

	ch = mvif->bss_conf.mt76.ctx ? &mvif->bss_conf.mt76.ctx->def :
				       &dev->mphy.chandef;
	if (!ch->chan || vif->cfg.ssid_len > sizeof(vif->cfg.ssid))
		return -EINVAL;
	if (associated && !mvif->wep_sta)
		return -ENOENT;
	bss.bss_idx = mvif->bss_conf.mt76.idx;
	/* Legacy ENUM_PARAM_MEDIA_STATE: connected=0, disconnected=1. */
	bss.connection_state = !associated;
	bss.ssid_len = vif->cfg.ssid_len;
	memcpy(bss.ssid, vif->cfg.ssid, bss.ssid_len);
	if (info->bssid)
		memcpy(bss.bssid, info->bssid, ETH_ALEN);
	bss.qos = info->qos;
	bss.version = 1;
	bss.operational_rates = cpu_to_le16(mt7932_legacy_rates(
		ch->chan->band, ch->chan->band == NL80211_BAND_2GHZ ?
					GENMASK(11, 0) :
					GENMASK(7, 0)));
	bss.basic_rates = cpu_to_le16(
		mt7932_legacy_rates(ch->chan->band, info->basic_rates));
	/* Firmware station record IDs are distinct from hardware WLAN rows. */
	bss.ap_sta_idx = mvif->wep_sta ?
				 mvif->wep_sta->deflink.wcid.idx + sta_base :
				 MT7932_STA_RECORD_NONE;
	bss.default_fixed_rate = cpu_to_le16(
		mt76_connac2_mac_tx_rate_val(&dev->mphy, info, false, false));
	bss.non_ht_basic_phy = ch->chan->band == NL80211_BAND_2GHZ ? 1 : 2;
	bss.auth_mode = associated ? mvif_priv->auth_mode : MT7932_AUTH_OPEN;
	/* Never leave enc_status == 0 (WEP_ENABLED) on a non-WEP BSS. */
	bss.enc_status = (associated && mvif_priv->enc_status) ?
				 mvif_priv->enc_status :
				 MT7932_ENC_DISABLED;
	if (ch->chan->band == NL80211_BAND_6GHZ)
		bss.phy_type_set = BIT(3) | BIT(6); /* OFDM | HE (0x48) */
	else if (ch->chan->band == NL80211_BAND_5GHZ)
		bss.phy_type_set = BIT(3) | BIT(4) | BIT(5) | BIT(6);
	else
		bss.phy_type_set = BIT(0) | BIT(1) | BIT(2) | BIT(4);
	bss.bmc_wlan_idx = MT7932_BMC_WCID;
	ret = mt7932_fill_rlm(&dev->phy, ch, bss.bss_idx, &bss.rlm);
	if (ret)
		return ret;
	bss.dbdc_band = MT7932_DBDC_BAND_AUTO;
	bss.wmm_idx = mvif->bss_conf.mt76.wmm_idx;
	bss.nss = hweight8(dev->mphy.antenna_mask);
	put_unaligned_le24(info->he_oper.params, bss.he_oper_params);
	/* ucBssColorInfo uses the wire-format HE Operation BSS Color byte.
	 * Leaving bit 7 clear when BSS color is disabled arms RMAC color
	 * filtering against color 0 and drops downlink HE PPDUs.
	 */
	bss.bss_color =
		FIELD_PREP(IEEE80211_HE_OPERATION_BSS_COLOR_MASK >>
				   IEEE80211_HE_OPERATION_BSS_COLOR_OFFSET,
			   info->he_bss_color.color) |
		(info->he_bss_color.partial ?
			 IEEE80211_HE_OPERATION_PARTIAL_BSS_COLOR >>
				 IEEE80211_HE_OPERATION_BSS_COLOR_OFFSET :
			 0) |
		(!info->he_bss_color.enabled ?
			 IEEE80211_HE_OPERATION_BSS_COLOR_DISABLED >>
				 IEEE80211_HE_OPERATION_BSS_COLOR_OFFSET :
			 0);
	bss.he_basic_mcs = cpu_to_le16(info->he_oper.nss_set);
	if (associated && info->nontransmitted && info->bssid_indicator) {
		bss.max_bssid_indicator = info->bssid_indicator;
		bss.mbssid_index = info->bssid_index;
	}
	/* RLM is admitted only after the firmware BSS is connected. Set its
	 * state first so a band change is applied before peer activation.
	 */
	ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_SET_BSS, &bss,
				sizeof(bss), false);
	if (ret)
		return ret;
	return mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_SET_RLM, &bss.rlm,
				 sizeof(bss.rlm), false);
}

static int mt7932_sta_send(struct mt792x_dev *dev,
			   const struct mt7932_sta_record *body)
{
	const struct mt7932_sta_activation *event;
	struct sk_buff *reply = NULL;
	int ret;

	if (!body->need_response)
		return mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_SET_STA, body,
					 sizeof(*body), false);

	ret = mt76_mcu_send_and_get_msg(&dev->mt76, MT7932_CMD_SET_STA, body,
					sizeof(*body), true, &reply);
	if (!ret) {
		event = reply ? (const void *)reply->data : NULL;
		if (!reply || reply->len != sizeof(*event) ||
		    event->record_id != body->record_id ||
		    event->bss_idx != body->bss_idx ||
		    !ether_addr_equal(event->peer, body->mac))
			ret = -EPROTO;
	}
	dev_kfree_skb(reply);
	return ret;
}

int mt7932_sta_update(struct mt792x_dev *dev, struct ieee80211_sta *sta,
		      struct ieee80211_vif *vif, bool enable,
		      enum mt76_sta_info_state state)
{
	struct mt792x_vif *mvif = (void *)vif->drv_priv;
	struct mt792x_sta *msta;
	struct ieee80211_link_sta *link;
	struct mt7932_sta_record body = {};
	int idx, band, ret;

	if (!sta)
		return mt7932_bss_update(dev, vif, vif->cfg.assoc);
	msta = (void *)sta->drv_priv;
	link = &sta->deflink;
	idx = msta->deflink.wcid.idx;
	if (idx >= MT7932_HOST_PEER_LIMIT || idx == MT7932_BMC_WCID)
		return -ENOSPC;
	if (!enable) {
		struct mt7932_remove_sta remove = {
			.record_id = idx + MT7932_STA_FLAT_FIRST_PEER,
			.bss_idx = mvif->bss_conf.mt76.idx,
		};

		return mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_REMOVE_STA,
					 &remove, sizeof(remove), false);
	}
	band = mvif->bss_conf.mt76.ctx ?
		       mvif->bss_conf.mt76.ctx->def.chan->band :
		       dev->mphy.chandef.chan->band;
	/* Native station records 0 and 1 are reserved. Keep the firmware record
	 * ID separate from the hardware WLAN row used by TX descriptors and keys.
	 */
	body.record_id = idx + MT7932_STA_FLAT_FIRST_PEER;
	/* Peer type must match the firmware network role selected at BSS
	 * activation. The host-managed role is P2P internally even though
	 * mac80211 owns an ordinary infrastructure station interface.
	 */
	body.type = MT7932_STA_TYPE_P2P_AP;
	memcpy(body.mac, sta->addr, ETH_ALEN);
	/* An AP peer has no local association ID in sta->aid. Match the
	 * shared STA_REC_BASIC/WTBL_GENERIC station-mode handling.
	 */
	body.aid = cpu_to_le16(
		vif->type == NL80211_IFTYPE_STATION ? vif->cfg.aid : sta->aid);
	body.listen_interval = cpu_to_le16(dev->mphy.hw->conf.listen_interval);
	body.bss_idx = mvif->bss_conf.mt76.idx;
	body.desired_phy = band == NL80211_BAND_2GHZ ? 7 : 8;
	body.desired_rates =
		cpu_to_le16(mt7932_legacy_rates(band, link->supp_rates[band]));
	body.basic_rates = cpu_to_le16(
		mt7932_legacy_rates(band, vif->bss_conf.basic_rates));
	body.qos = sta->wme;
	body.state = state == MT76_STA_INFO_STATE_ASSOC ? 2 : 0;
	body.version = 1;
	if (link->ht_cap.ht_supported) {
		body.desired_phy |= BIT(4);
		body.mcs_set = link->ht_cap.mcs.rx_mask[0];
		memcpy(body.rx_mcs, link->ht_cap.mcs.rx_mask,
		       sizeof(body.rx_mcs));
		body.rx_highest = link->ht_cap.mcs.rx_highest;
		body.tx_rate_info = cpu_to_le32(link->ht_cap.mcs.tx_params);
		body.ht_cap = cpu_to_le16(link->ht_cap.cap);
		body.ampdu_param = link->ht_cap.ampdu_factor |
				   link->ht_cap.ampdu_density << 2;
	}
	body.rcpi = to_rcpi(-ewma_rssi_read(&mvif->bss_conf.rssi));
	/* Wait for actual native activation before mac80211 can enqueue EAPOL.
	 * The public host driver likewise enables peer queues on this event.
	 */
	body.need_response = body.state == 2;
	body.wlan_idx = idx;
	body.bmc_wlan_idx = 0xff;
	if (link->vht_cap.vht_supported) {
		body.desired_phy |= BIT(5);
		body.vht_cap = cpu_to_le32(link->vht_cap.cap);
		body.vht_mcs = link->vht_cap.vht_mcs;
	}
	/* HE-only peers (notably 6 GHz) still use this common native
	 * bandwidth/NSS field. A zero value means 20 MHz and one stream.
	 */
	if (link->vht_cap.vht_supported || link->he_cap.has_he)
		body.opmode = link->bandwidth |
			      (max_t(u8, link->rx_nss, 1) - 1)
				      << IEEE80211_OPMODE_NOTIF_RX_NSS_SHIFT;
	body.rts_policy = (link->vht_cap.vht_supported || link->he_cap.has_he) ?
				  MT7932_RTS_DYNAMIC_BW :
				  MT7932_RTS_LEGACY;
	if ((link->ht_cap.ht_supported &&
	     (link->ht_cap.cap &
	      (IEEE80211_HT_CAP_SGI_20 | IEEE80211_HT_CAP_SGI_40))) ||
	    (link->vht_cap.vht_supported &&
	     (link->vht_cap.cap &
	      (IEEE80211_VHT_CAP_SHORT_GI_80 |
	       IEEE80211_VHT_CAP_SHORT_GI_160))))
		body.tx_sgi = 1;
	body.default_rate = cpu_to_le16(mt76_connac2_mac_tx_rate_val(
		&dev->mphy, &vif->bss_conf, false, false));
	if (ieee80211_hw_check(dev->mphy.hw, AMPDU_AGGREGATION) &&
	    (link->ht_cap.ht_supported || link->he_cap.has_he)) {
		struct ieee80211_hw *hw = dev->mphy.hw;
		u16 tx = hw->max_tx_aggregation_subframes;
		u16 rx = hw->max_rx_aggregation_subframes;

		body.tx_ampdu = 1;
		body.rx_ampdu = 1;
		body.rx_amsdu_in_ampdu =
			ieee80211_hw_check(hw, SUPPORTS_AMSDU_IN_AMPDU);
		if (body.rx_amsdu_in_ampdu &&
		    (link->he_cap.has_he || link->vht_cap.vht_supported)) {
			u32 max_amsdu = 0x2000;

			if (band == NL80211_BAND_6GHZ && link->he_cap.has_he) {
				u16 cap_6g = le16_to_cpu(link->he_6ghz_capa.capa);
				u8 mpdu = FIELD_GET(
					IEEE80211_HE_6GHZ_CAP_MAX_MPDU_LEN,
					cap_6g);

				if (mpdu == IEEE80211_VHT_CAP_MAX_MPDU_LENGTH_3895)
					max_amsdu = 3895;
				else if (mpdu == IEEE80211_VHT_CAP_MAX_MPDU_LENGTH_7991)
					max_amsdu = 7991;
			} else if (link->vht_cap.vht_supported) {
				u8 mpdu = FIELD_GET(
					IEEE80211_VHT_CAP_MAX_MPDU_MASK,
					link->vht_cap.cap);

				if (mpdu == IEEE80211_VHT_CAP_MAX_MPDU_LENGTH_3895)
					max_amsdu = 3895;
				else if (mpdu == IEEE80211_VHT_CAP_MAX_MPDU_LENGTH_7991)
					max_amsdu = 7991;
			}
			body.tx_amsdu_in_ampdu = 1;
			body.tx_max_amsdu_len = cpu_to_le32(max_amsdu);
		}
		if (link->he_cap.has_he) {
			body.ba_window.he.tx = cpu_to_le16(tx);
			body.ba_window.he.rx = cpu_to_le16(rx);
		} else {
			body.ba_window.ht.tx =
				min_t(u16, tx, IEEE80211_MAX_AMPDU_BUF_HT);
			body.ba_window.ht.rx =
				min_t(u16, rx, IEEE80211_MAX_AMPDU_BUF_HT);
		}
	}
	body.pfmu_id = cpu_to_le16(0xffff);
	if (link->he_cap.has_he) {
		body.desired_phy |= BIT(6);
		memcpy(body.he_mac, link->he_cap.he_cap_elem.mac_cap_info,
		       sizeof(body.he_mac));
		memcpy(body.he_phy, link->he_cap.he_cap_elem.phy_cap_info,
		       sizeof(body.he_phy));
		body.he_mcs = link->he_cap.he_mcs_nss_supp;
		body.he_6ghz_cap = link->he_6ghz_capa.capa;
	}
	ret = mt7932_sta_send(dev, &body);
	if (!ret && state == MT76_STA_INFO_STATE_ASSOC) {
		/* Raw 802.11 reception still needs A-MSDU splitting. Restore
		 * it after firmware peer activation, before data can be queued.
		 * Ethernet header translation remains disabled.
		 */
		mt76_rmw(dev, MT_MDP_DCR0, MT_MDP_DCR0_RX_HDR_TRANS_EN,
			 MT_MDP_DCR0_DAMSDU_EN);
	}
	return ret;
}

static int mt7932_check_calibration_profile(struct mt792x_dev *dev, bool native)
{
	/* Qualified startup protocol, separate from the OCA2 container version.
	 * The remaining profile fields are not yet individually decoded; reject
	 * another profile rather than applying this layout to unknown firmware.
	 */
	static const struct mt7932_cal_profile_reply native_profile = {
		.unknown_0 = { 0, 1, 1, MT7932_CAL_PROFILE_SELECTOR, 0, 0, 0, 0,
			       1 },
		.cid = MT7932_CMD_CAL_PROFILE,
	};
	const struct mt7932_cal_profile_reply *profile;
	struct sk_buff *reply;
	struct mt7932_cal_profile_query query = {
		.selector = MT7932_CAL_PROFILE_SELECTOR,
	};
	int ret;

	ret = mt76_mcu_send_and_get_msg(
		&dev->mt76, MT7932_CMD_CAL_PROFILE | __MCU_CMD_FIELD_QUERY,
		&query, sizeof(query), true, &reply);
	if (ret)
		return ret;
	profile = (const void *)reply->data;
	if (reply->len < sizeof(*profile) ||
	    profile->cid != MT7932_CMD_CAL_PROFILE) {
		dev_err(dev->mt76.dev,
			"MT7932 calibration-type query invalid (len %u)\n",
			reply->len);
		ret = -EINVAL;
	} else if (native && (reply->len != sizeof(native_profile) ||
			      memcmp(reply->data, &native_profile,
				     sizeof(native_profile)))) {
		dev_err(dev->mt76.dev,
			"MT7932 unsupported native calibration profile\n");
		ret = -EOPNOTSUPP;
	}
	dev_kfree_skb(reply);
	return ret;
}

int mt7932_load_calibration(struct mt792x_dev *dev)
{
	int ret;

	ret = mt7932_basic_config(&dev->mt76);
	if (ret)
		return ret;
	ret = mt7932_factory_prepare(dev);
	if (ret)
		return ret;
	ret = mt7932_host_prepare(dev);
	if (ret)
		return ret;
	ret = mt7932_check_calibration_profile(dev, true);
	if (ret)
		return ret;

	return mt7932_factory_upload(dev);
}

static bool mt7932_is_fcc_country(const u8 alpha2[2])
{
	static const char fcc_domains[][2] = {
		{ 'U', 'S' }, { 'C', 'A' }, { 'P', 'R' }, { 'V', 'I' },
		{ 'A', 'S' }, { 'G', 'U' }, { 'M', 'P' }, { 'U', 'M' },
	};
	unsigned int i;

	for (i = 0; i < ARRAY_SIZE(fcc_domains); i++)
		if (alpha2[0] == fcc_domains[i][0] &&
		    alpha2[1] == fcc_domains[i][1])
			return true;

	return false;
}

static bool mt7932_pcie_hif_request(struct mt76_dev *mdev, int cmd,
				    const struct sk_buff *skb)
{
	const struct mt7932_hif_request *req = (const void *)skb->data;
	size_t parameters = offsetof(struct mt7932_hif_request, wakeup_type);

	/* Waiting for the dedicated F6 event is separate from requesting a
	 * generic ACK. Qualify only the observed legacy PCIe command shape.
	 */
	if (cmd != MT7932_CMD_HIF_CTRL || skb->len != sizeof(*req))
		return false;

	return req->type == MT7932_HIF_PCIE &&
	       req->direction == MT7932_HIF_TX && req->stop <= 1 &&
	       req->suspend_notify == req->stop &&
	       !memchr_inv(skb->data + parameters, 0,
			   sizeof(*req) - parameters);
}

int mt7932_mcu_send_message(struct mt76_dev *mdev, struct sk_buff *skb, int cmd,
			    int *wait_seq)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	struct mt76_connac2_mcu_txd *hdr;
	u8 seq = ++mdev->mcu.msg_seq;
	bool running = test_bit(MT76_STATE_MCU_RUNNING, &dev->mphy.state);
	bool hif_ctrl, cal_apply = false, cal_final = false;
	int ret;

	if (!seq)
		seq = ++mdev->mcu.msg_seq;
	if (wait_seq)
		*wait_seq = seq;
	mdev->mcu.timeout = 6 * HZ;
	if (cmd == MCU_CMD(FW_SCATTER))
		return mt76_tx_queue_skb_raw(dev, mdev->q_mcu[MT_MCUQ_FWDL],
					     skb, 0);
	/* MT7932 uses legacy flat commands; do not send CONNAC UNI TLVs. */
	if (cmd & __MCU_CMD_FIELD_UNI) {
		dev_err(mdev->dev, "MT7932 unsupported UNI command %#x\n", cmd);
		dev_kfree_skb(skb);
		return -EOPNOTSUPP;
	}
	if (running && cmd == MCU_CE_CMD(SET_PS_PROFILE)) {
		/* The legacy profile includes two reserved bytes after the mode. */
		ret = skb_put_padto(skb, 4);
		if (ret)
			return ret;
	}
	if (running && cmd == MCU_CE_CMD(SET_CHAN_DOMAIN)) {
		struct mt7932_channel_domain_input *input = (void *)skb->data;
		struct mt7932_channel_domain *domain = (void *)skb->data;
		struct mt7932_domain_channel *channels;
		unsigned int count, i;

		if (skb->len < sizeof(*input)) {
			dev_kfree_skb(skb);
			return -EINVAL;
		}
		count = input->n_2ch + input->n_5ch + input->n_6ch;
		if (skb->len != sizeof(*domain) + sizeof(*channels) * count) {
			dev_kfree_skb(skb);
			return -EINVAL;
		}
		if (domain->alpha2[0] == '0' && domain->alpha2[1] == '0') {
			domain->alpha2[0] = 'X';
			domain->alpha2[1] = 'Z';
		}
		/* 2.4 GHz operates at 20 MHz only; 5/6 GHz allow wide BW. */
		domain->bw_2g = 1;
		domain->bw_5g = 0;
		domain->bw_6g = 0;
		domain->flags =
			(mdev->region == NL80211_DFS_FCC ? MT7932_DOMAIN_FCC :
							   0) |
			(mdev->region ?
				 FIELD_PREP(MT7932_DOMAIN_DFS_REGION,
					    mdev->region) :
				 0) |
			(input->n_6ch ? MT7932_DOMAIN_HAS_6GHZ : 0);
		domain->fcc_policy =
			mt7932_is_fcc_country(domain->alpha2) ? 0x0f : 0;
		channels = (void *)(domain + 1);
		for (i = 0; i < count; i++) {
			u32 in_flags = le32_to_cpu(channels[i].flags);
			u16 ch_num = le16_to_cpu(channels[i].number);
			bool is_5g = i >= input->n_2ch &&
				     i < input->n_2ch + input->n_5ch;
			bool is_6g = i >= input->n_2ch + input->n_5ch;
			u32 out_flags = 0;

			if (in_flags & IEEE80211_CHAN_RADAR)
				out_flags |= MT7932_CHANNEL_DFS;
			if (in_flags & IEEE80211_CHAN_NO_HT40PLUS)
				out_flags |= MT7932_CHANNEL_NO_HT40PLUS;
			if (in_flags & IEEE80211_CHAN_NO_HT40MINUS)
				out_flags |= MT7932_CHANNEL_NO_HT40MINUS;
			if (in_flags & IEEE80211_CHAN_NO_80MHZ)
				out_flags |= MT7932_CHANNEL_NO_80MHZ;
			if (in_flags & IEEE80211_CHAN_NO_160MHZ)
				out_flags |= MT7932_CHANNEL_NO_160MHZ;

			/* Unpaired 20 MHz-only edge channels cannot form
			 * 40/80/160 MHz channels even when the regulatory
			 * rule permits wider bandwidths elsewhere in the band.
			 */
			if ((is_6g && (ch_num == 2 || ch_num == 233)) ||
			    (is_5g && ch_num == 181))
				out_flags |= MT7932_CHANNEL_NO_40MHZ |
					     MT7932_CHANNEL_NO_80MHZ |
					     MT7932_CHANNEL_NO_160MHZ;

			channels[i].flags = cpu_to_le32(out_flags);
		}
	}

	if (running && cmd == MT7932_CMD_PRECAL) {
		ret = mt7932_cal_ack_shape(skb->data, skb->len, &cal_final);
		cal_apply = ret > 0;
		if (cal_apply) {
			ret = mt7932_cal_ack_error(dev);
			if (!ret && !!wait_seq != cal_final)
				ret = -EINVAL;
			if (!ret && cal_final)
				ret = mt7932_cal_ack_prepare(dev, seq);
		}
		if (ret < 0) {
			dev_kfree_skb(skb);
			return ret;
		}
	}
	hif_ctrl = running && mt7932_pcie_hif_request(mdev, cmd, skb);
	hdr = (void *)skb_push(skb, sizeof(*hdr));
	memset(hdr, 0, sizeof(*hdr));
	hdr->txd[0] = cpu_to_le32(FIELD_PREP(MT_TXD0_TX_BYTES, skb->len) |
				  FIELD_PREP(MT_TXD0_PKT_FMT, MT_TX_TYPE_CMD));
	hdr->txd[1] =
		cpu_to_le32(FIELD_PREP(MT_TXD1_HDR_FORMAT, MT_HDR_FORMAT_CMD));
	hdr->len = cpu_to_le16(skb->len - sizeof(hdr->txd));
	hdr->cid = FIELD_GET(__MCU_CMD_FIELD_ID, cmd);
	hdr->pkt_type = MCU_PKT_ID;
	hdr->seq = seq;
	if (running) {
		hdr->ext_cid = FIELD_GET(__MCU_CMD_FIELD_EXT_ID, cmd);
		hdr->set_query = !(cmd & __MCU_CMD_FIELD_QUERY) &&
				 hdr->cid != MCU_CE_CMD_GET_NIC_CAPAB;
		hdr->ext_cid_ack = !!wait_seq && !hif_ctrl && !cal_apply;
	}
	ret = mt76_tx_queue_skb_raw(dev, mdev->q_mcu[MT_MCUQ_WM], skb, 0);
	if (cal_apply)
		mt7932_cal_ack_sent(dev, ret);
	return ret;
}

int mt7932_mcu_parse_response(struct mt76_dev *mdev, int cmd,
			      struct sk_buff *skb, int seq)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	const struct mt76_connac2_mcu_rxd *rxd;
	u8 cid = FIELD_GET(__MCU_CMD_FIELD_ID, cmd);
	u16 type;
	int ret;

	if (mt7932_cal_ack_parse(dev, cmd, skb, seq, &ret))
		return ret;
	if (!skb) {
		dev_err(mdev->dev, "MT7932 command %#x seq %u timed out\n", cmd,
			seq);
		return -ETIMEDOUT;
	}

	if (skb->len < MT7932_BOOT_HEADER_SIZE)
		return -EINVAL;
	rxd = (const void *)skb->data;
	if (rxd->seq != seq)
		return -EAGAIN;
	type = le16_to_cpu(rxd->pkt_type_id);
	if (cmd == MT7932_CMD_HIF_CTRL &&
	    (type != MT7932_RUNTIME_PACKET_TYPE || skb->len < sizeof(*rxd) ||
	     le16_to_cpu(rxd->len) != skb->len - offsetof(typeof(*rxd), len)))
		return -EINVAL;
	/* The Neo ROM emits packet type7 in its eight-byte event header. */
	if (type == MT7932_BOOT_PACKET_TYPE ||
	    (type == MT7932_ROM_PACKET_TYPE &&
	     !test_bit(MT76_STATE_MCU_RUNNING, &dev->mphy.state))) {
		u8 expected_eid = cid == MCU_CMD_PATCH_SEM_CONTROL ?
					  MCU_EVENT_MT_PATCH_SEM :
				  cid == MCU_CMD_INIT_ACCESS_REG ?
					  MCU_EVENT_ACCESS_REG :
					  MCU_EVENT_GENERIC;
		u8 status;

		/* Preserve the existing four-byte minimum boot reply payload. */
		if (skb->len < MT7932_BOOT_HEADER_SIZE + sizeof(__le32))
			return -EINVAL;
		if (rxd->eid != expected_eid)
			return -EAGAIN;
		status = skb->data[MT7932_BOOT_HEADER_SIZE];
		skb_pull(skb, MT7932_BOOT_HEADER_SIZE);
		if (cid == MCU_CMD_PATCH_SEM_CONTROL)
			return status;
		if (cid == MCU_CMD_INIT_ACCESS_REG)
			return 0;
		if (status != MT7932_BOOT_SUCCESS)
			dev_err(mdev->dev, "MT7932 boot CID %#x status %u\n",
				cid, status);
		return status == MT7932_BOOT_SUCCESS ? 0 : -EIO;
	}
	if (type != MT7932_RUNTIME_PACKET_TYPE || skb->len < sizeof(*rxd))
		return -EINVAL;
	/* A generic acknowledgement is not peer activation. Match the command
	 * sequence above, then require the dedicated event and complete body.
	 */
	if (cmd == MT7932_CMD_SET_STA) {
		if (rxd->eid != MT7932_EVENT_ACTIVATE_STA || rxd->ext_eid)
			return -EAGAIN;
		if (skb->len != sizeof(*rxd) +
					sizeof(struct mt7932_sta_activation) ||
		    le16_to_cpu(rxd->len) !=
			    skb->len - offsetof(typeof(*rxd), len))
			return -EINVAL;
	}
	if (cmd == MCU_CE_QUERY(REG_READ)) {
		const struct mt7932_register_result *result =
			(const void *)rxd->tlv;

		if (skb->len < sizeof(*rxd) + sizeof(*result))
			return -EINVAL;
		return (int)le32_to_cpu(result->value);
	}
	/* A generic result includes the CID; reject unrelated command replies. */
	if (rxd->eid == MT7932_EVENT_COMMAND_RESULT) {
		const struct mt7932_command_result *result =
			(const void *)rxd->tlv;

		if (skb->len < sizeof(*rxd) + sizeof(*result))
			return -EINVAL;
		if (result->cid != cid)
			return -EAGAIN;
		if (result->status)
			return -EIO;
	}
	if (cmd == MT7932_CMD_HIF_CTRL &&
	    (rxd->eid != MT7932_EVENT_HIF_CTRL || rxd->ext_eid))
		return -EAGAIN;
	skb_pull(skb, sizeof(*rxd));
	return 0;
}

int mt7932_mcu_hif_ctrl(struct mt792x_dev *dev, enum mt7932_hif_action action)
{
	struct mt76_dev *mdev = &dev->mt76;
	struct mt7932_hif_request req = {
		.type = MT7932_HIF_PCIE,
		.direction = MT7932_HIF_TX,
		.stop = action == MT7932_HIF_SUSPEND,
		.suspend_notify = action == MT7932_HIF_SUSPEND,
	};
	const struct mt7932_hif_event *event;
	struct sk_buff *reply = NULL;
	int ret;

	if (action != MT7932_HIF_SUSPEND && action != MT7932_HIF_RESUME)
		return -EINVAL;

	if (test_bit(MT76_REMOVED, &mdev->phy.state))
		return -ENODEV;
	if (test_bit(MT76_MCU_RESET, &mdev->phy.state) ||
	    !test_bit(MT76_STATE_MCU_RUNNING, &dev->mphy.state))
		return -EIO;

	/* Native suspend returns a dedicated same-sequence F6 event. Public
	 * gen4m constructs resume without waiting; native resume is unqualified.
	 * This primitive does not establish the surrounding PCI PM sequencing.
	 */
	if (action == MT7932_HIF_RESUME)
		return mt76_mcu_send_msg(mdev, MT7932_CMD_HIF_CTRL, &req,
					 sizeof(req), false);

	ret = mt76_mcu_send_and_get_msg(mdev, MT7932_CMD_HIF_CTRL, &req,
					sizeof(req), true, &reply);
	if (ret)
		goto out;
	if (test_bit(MT76_REMOVED, &mdev->phy.state)) {
		ret = -ENODEV;
		goto out;
	}
	if (test_bit(MT76_MCU_RESET, &mdev->phy.state) ||
	    !test_bit(MT76_STATE_MCU_RUNNING, &dev->mphy.state)) {
		ret = -EIO;
		goto out;
	}
	if (!reply || reply->len != sizeof(*event)) {
		ret = -EINVAL;
		goto out;
	}
	event = (const void *)reply->data;
	if (event->type != MT7932_HIF_PCIE || event->suspend_notify != 1) {
		ret = -EINVAL;
		goto out;
	}
	if (event->tx_status != MT7932_HIF_IDLE ||
	    event->rx_status != MT7932_HIF_IDLE)
		ret = -EIO;
out:
	dev_kfree_skb(reply);
	return ret;
}

static int mt7932_scatter(struct mt792x_dev *dev, u8 cid, const u8 *data,
			  size_t len)
{
	struct mt76_queue *q = dev->mt76.q_mcu[MT_MCUQ_FWDL];
	unsigned long expires;

	while (len) {
		size_t size = min_t(size_t, len, MT7932_FW_SCATTER_CHUNK);
		int ret;

		expires = jiffies + 6 * HZ;
		while (READ_ONCE(q->queued) + 1 >= q->ndesc - 1) {
			mt76_queue_tx_cleanup(dev, q, false);
			if (time_after(jiffies, expires)) {
				dev_err(dev->mt76.dev,
					"MT7932 boot stage=scatter-space cid=%#x current_seq=%u queued=%d error=%d\n",
					cid, dev->mt76.mcu.msg_seq,
					READ_ONCE(q->queued), -ETIMEDOUT);
				return -ETIMEDOUT;
			}
			usleep_range(100, 200);
		}
		ret = mt76_mcu_send_msg(&dev->mt76, MCU_CMD(FW_SCATTER), data,
					size, false);
		if (ret)
			return ret;
		mt76_queue_tx_cleanup(dev, q, false);
		data += size;
		len -= size;
	}
	/* Finish consuming this target before issuing the next boot command. */
	expires = jiffies + 6 * HZ;
	while (READ_ONCE(q->queued)) {
		mt76_queue_tx_cleanup(dev, q, false);
		if (time_after(jiffies, expires)) {
			dev_err(dev->mt76.dev,
				"MT7932 boot stage=scatter-drain cid=%#x current_seq=%u queued=%d error=%d\n",
				cid, dev->mt76.mcu.msg_seq,
				READ_ONCE(q->queued), -ETIMEDOUT);
			return -ETIMEDOUT;
		}
		usleep_range(100, 200);
	}
	return 0;
}

static int mt7932_download(struct mt792x_dev *dev, u8 cid, u32 addr,
			   const u8 *data, u32 len)
{
	struct {
		__le32 addr, len, mode;
	} req = {
		cpu_to_le32(addr),
		cpu_to_le32(len),
		cpu_to_le32(DL_MODE_NEED_RSP),
	};
	int ret = mt76_mcu_send_msg(&dev->mt76, cid, &req, sizeof(req), true);

	if (ret)
		return ret;
	return mt7932_scatter(dev, cid, data, len);
}

static int mt7932_secure_command(struct mt792x_dev *dev, u8 cid,
				 const void *data, size_t len)
{
	int ret;

	mt76_wr(dev, MT7932_PCIE_REMAP(0), MT7932_PCIE_REMAP_BOOT);
	udelay(MT7932_PCIE_REMAP_SETTLE_US);
	if (!mt76_poll_msec(dev, MT7932_SECURE_READY, MT7932_SECURE_READY_BIT,
			    MT7932_SECURE_READY_BIT, 5000)) {
		ret = -ETIMEDOUT;
		dev_err(dev->mt76.dev,
			"MT7932 boot stage=secure-ready cid=%#x current_seq=%u error=%d\n",
			cid, dev->mt76.mcu.msg_seq, ret);
		goto restore;
	}
	mt76_wr(dev, MT7932_PCIE_REMAP(0), MT7932_PCIE_REMAP_RUNTIME);
	udelay(MT7932_PCIE_REMAP_SETTLE_US);
	ret = mt76_mcu_send_msg(&dev->mt76, cid, data, len, true);
	if (ret)
		dev_err(dev->mt76.dev,
			"MT7932 boot stage=secure-command cid=%#x current_seq=%u error=%d\n",
			cid, dev->mt76.mcu.msg_seq, ret);
	mt76_wr(dev, MT7932_PCIE_REMAP(0), MT7932_PCIE_REMAP_BOOT);
	udelay(MT7932_PCIE_REMAP_SETTLE_US);
	mt76_wr(dev, MT7932_SECURE_COMPLETE, MT7932_SECURE_COMPLETE_BIT);
restore:
	mt76_wr(dev, MT7932_PCIE_REMAP(0), MT7932_PCIE_REMAP_RUNTIME);
	return ret;
}

static int mt7932_load_patch(struct mt792x_dev *dev)
{
	const struct mt76_connac2_patch_hdr *hdr;
	const struct firmware *fw;
	struct mt7932_patch_finish finish = {};
	struct mt7932_patch_semaphore sem = {
		.op = cpu_to_le32(MT7932_PATCH_SEM_REQUEST),
	};
	u32 n, i, wifi_sections = 0;
	int ret, tries;

	for (tries = 0; tries < 50; tries++) {
		ret = mt76_mcu_send_msg(&dev->mt76, MCU_CMD(PATCH_SEM_CONTROL),
					&sem, sizeof(sem), true);
		if (ret != MT7932_PATCH_SEM_BUSY)
			break;
		msleep(100);
	}
	if (ret == MT7932_PATCH_ALREADY_LOADED) {
		if (!mt7932_host_patch_known(dev)) {
			dev_warn(
				dev->mt76.dev,
				"host-auth: resident patch identity unknown\n");
			return -EKEYREJECTED;
		}
		return 0;
	}
	if (ret != MT7932_PATCH_SEM_ACQUIRED) {
		dev_err(dev->mt76.dev,
			"MT7932 patch semaphore request failed: %d\n", ret);
		return ret < 0 ? ret : -EIO;
	}
	ret = request_firmware(&fw, MT7932_ROM_PATCH, dev->mt76.dev);
	if (ret)
		return ret;
	ret = -EINVAL;
	if (fw->size < sizeof(*hdr))
		goto out;
	hdr = (const void *)fw->data;
	n = be32_to_cpu(hdr->desc.n_region);
	if (!n || n > (fw->size - sizeof(*hdr)) /
				  sizeof(struct mt76_connac2_patch_sec))
		goto out;
	/* Reject malformed sections before sending any of the patch. */
	for (i = 0; i < n; i++) {
		const struct mt76_connac2_patch_sec *sec =
			(const void *)(fw->data + sizeof(*hdr) +
				       i * sizeof(*sec));
		u32 off = be32_to_cpu(sec->offs),
		    len = be32_to_cpu(sec->info.len);

		if (get_unaligned_be32(&sec->info.rsv[0]) !=
		    MT7932_PATCH_WIFI_SECTION)
			continue;
		wifi_sections++;
		if (!len || off < sizeof(*hdr) + n * sizeof(*sec) ||
		    off > fw->size || len > fw->size - off ||
		    len > be32_to_cpu(sec->size))
			goto out;
		if (be32_to_cpu(sec->info.sec_key_idx) !=
		    PATCH_SEC_NOT_SUPPORT) {
			ret = -EOPNOTSUPP;
			goto out;
		}
	}
	if (!wifi_sections)
		goto out;
	for (i = 0; i < n; i++) {
		const struct mt76_connac2_patch_sec *sec =
			(const void *)(fw->data + sizeof(*hdr) +
				       i * sizeof(*sec));
		u32 off = be32_to_cpu(sec->offs),
		    len = be32_to_cpu(sec->info.len);

		if (get_unaligned_be32(&sec->info.rsv[0]) !=
		    MT7932_PATCH_WIFI_SECTION)
			continue;
		ret = mt7932_download(dev, MCU_CMD_PATCH_START_REQ,
				      be32_to_cpu(sec->info.addr),
				      fw->data + off, len);
		if (ret)
			goto out;
	}
	ret = mt7932_secure_command(dev, MCU_CMD_PATCH_FINISH_REQ, &finish,
				    sizeof(finish));
out:
	if (!ret)
		mt7932_host_firmware_loaded(dev, MT7932_HOST_PATCH);
	release_firmware(fw);
	return ret;
}

static int mt7932_load_ram(struct mt792x_dev *dev)
{
	const struct mt76_connac2_fw_trailer *trailer;
	const struct mt76_connac2_fw_region *regions;
	const struct firmware *fw;
	struct {
		__le32 option, addr;
	} start = {};
	size_t data_size, off = 0;
	int ret, i;

	ret = request_firmware(&fw, MT7932_FIRMWARE_WM, dev->mt76.dev);
	if (ret)
		return ret;
	ret = -EINVAL;
	if (fw->size < sizeof(*trailer))
		goto out;
	trailer = (const void *)(fw->data + fw->size - sizeof(*trailer));
	if (!trailer->n_region || trailer->n_region > MT7932_FW_MAX_REGIONS ||
	    fw->size < sizeof(*trailer) + trailer->n_region * sizeof(*regions))
		goto out;
	data_size = fw->size - sizeof(*trailer) -
		    trailer->n_region * sizeof(*regions);
	regions = (const void *)(fw->data + data_size);
	/* Validate every region before issuing the first download command. */
	for (i = 0; i < trailer->n_region; i++) {
		u32 len = le32_to_cpu(regions[i].len);

		if (off > data_size || len > data_size - off)
			goto out;
		if (regions[i].feature_set & FW_FEATURE_SET_ENCRYPT) {
			ret = -EOPNOTSUPP;
			goto out;
		}
		off += len;
	}
	off = 0;
	for (i = 0; i < trailer->n_region; i++) {
		u32 len = le32_to_cpu(regions[i].len);

		if (!(regions[i].feature_set & FW_FEATURE_NON_DL)) {
			ret = mt7932_download(dev,
					      MCU_CMD_TARGET_ADDRESS_LEN_REQ,
					      le32_to_cpu(regions[i].addr),
					      fw->data + off, len);
			if (ret)
				goto out;
		}
		if (regions[i].feature_set & FW_FEATURE_OVERRIDE_ADDR) {
			start.option = cpu_to_le32(FW_START_OVERRIDE);
			start.addr = regions[i].addr;
		}
		off += len;
	}
	ret = mt7932_secure_command(dev, MCU_CMD_FW_START_REQ, &start,
				    sizeof(start));
out:
	if (!ret)
		mt7932_host_firmware_loaded(dev, MT7932_HOST_WM);
	release_firmware(fw);
	return ret;
}

int mt7932_load_firmware(struct mt792x_dev *dev)
{
	struct pci_dev *pdev = to_pci_dev(dev->mt76.dev);
	u32 state;
	int ret, i;

	mt7932_priv(dev)->mt7932_probe_ready = false;
	memset(mt7932_priv(dev)->mt7932_probe_bitmap, 0,
	       sizeof(mt7932_priv(dev)->mt7932_probe_bitmap));
	mt7932_host_invalidate(dev);
	clear_bit(MT76_STATE_MCU_RUNNING, &dev->mphy.state);
	ret = mt7932_publish_shared_memory(dev);
	if (ret)
		return ret;
	ret = mt7932_load_patch(dev);
	if (ret)
		return ret;
	ret = mt7932_load_ram(dev);
	if (ret)
		return ret;
	for (i = 0; i < 1000; i++) {
		ret = pci_read_config_dword(pdev, MT7932_PCIE_FW_STATE, &state);
		if (ret || state == ~0U) {
			dev_err(dev->mt76.dev,
				"MT7932 boot stage=pci-ready-read current_seq=%u poll=%d pci_error=%d all_ones=%u error=%d\n",
				dev->mt76.mcu.msg_seq, i + 1, ret,
				!ret && state == ~0U, -EIO);
			return -EIO;
		}
		if (FIELD_GET(MT7932_PCIE_FW_STATE_MASK, state) ==
		    MT7932_PCIE_FW_STATE_READY) {
			set_bit(MT76_STATE_MCU_RUNNING, &dev->mphy.state);
			return mt76_mcu_send_msg(&dev->mt76, __MCU_CMD_FIELD_CE,
						 NULL, 0, false);
		}
		msleep(5);
	}
	dev_err(dev->mt76.dev,
		"MT7932 boot stage=pci-ready current_seq=%u state=%u polls=%d error=%d\n",
		dev->mt76.mcu.msg_seq,
		(u32)FIELD_GET(MT7932_PCIE_FW_STATE_MASK, state), i,
		-ETIMEDOUT);
	return -ETIMEDOUT;
}
MODULE_FIRMWARE(MT7932_FIRMWARE_WM);
MODULE_FIRMWARE(MT7932_ROM_PATCH);
