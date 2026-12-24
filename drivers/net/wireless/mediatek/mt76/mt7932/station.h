/* SPDX-License-Identifier: BSD-3-Clause-Clear */
/* Copyright (c) 2026 The Gravity Linux Contributors */
#ifndef __MT7932_HOST_H
#define __MT7932_HOST_H

/* The firmware's host-managed role; mac80211 exposes a station interface.
 * AIS slot 0 does not grant host JOIN requests, and the infrastructure role
 * in slot 1 asserted during key installation.
 */
#define MT7932_HOST_BSS MT7932_DISCOVERY_BSS
#define MT7932_HOST_NETWORK_TYPE MT7932_NETWORK_P2P
#define MT7932_HOST_DBDC_BAND 0
#define MT7932_HOST_PEER_LIMIT 13
/* Public CMD_CH_PRIVILEGE layout; keep the existing 24B wire unchanged. */
struct mt7932_host_channel_request {
	u8 bss_index, token, action, primary_channel;
	u8 secondary_channel_offset, band, channel_width, channel_s1;
	u8 channel_s2, request_type, dbdc_band, reserved;
	__le32 duration_ms;
	u8 ap_width, ap_s1, ap_s2, reserved_tail[5];
} __packed;

/* Public EVENT_CH_PRIVILEGE layout (24B), not a synthesized firmware event. */
struct mt7932_host_channel_grant {
	u8 bss_index, token, status, primary_channel;
	u8 secondary_channel_offset, band, channel_width, channel_s1;
	u8 channel_s2, request_type, dbdc_band, reserved;
	__le32 duration_ms;
	u8 reserved_tail[8];
} __packed;

enum mt7932_host_image {
	MT7932_HOST_PATCH,
	MT7932_HOST_WM,
};

void mt7932_host_firmware_loaded(struct mt792x_dev *dev,
				 enum mt7932_host_image image);
bool mt7932_host_patch_known(struct mt792x_dev *dev);

int mt7932_host_init(struct mt792x_dev *dev);
int mt7932_host_prepare(struct mt792x_dev *dev);
bool mt7932_host_calibration_pending(struct mt792x_dev *dev,
				     unsigned int epoch);
int mt7932_host_start(struct mt792x_dev *dev);
void mt7932_host_cancel_calibration(struct mt792x_dev *dev);
void mt7932_host_stop(struct mt792x_dev *dev);
void mt7932_host_abort_scan(struct mt792x_dev *dev);
void mt7932_host_quiesce(struct mt792x_dev *dev);
void mt7932_host_invalidate(struct mt792x_dev *dev);
int mt7932_host_set_authorized(struct mt792x_dev *dev, u16 aid);
void mt7932_host_prepare_auth(struct mt792x_dev *dev);
void mt7932_host_reset_prepare(struct mt792x_dev *dev);
void mt7932_host_fail(struct mt792x_dev *dev);
bool mt7932_host_ready(struct mt792x_dev *dev);
void mt7932_host_update_ps(struct mt792x_dev *dev, struct ieee80211_vif *vif);
bool mt7932_host_channel(const struct cfg80211_chan_def *ch);
void mt7932_host_roc_request(struct mt792x_dev *dev,
			     const struct mt7932_host_channel_request *request);

int mt7932_host_tune(struct mt792x_phy *phy);
int mt7932_host_scan_prepare(struct mt792x_dev *dev);
int mt7932_host_scan_switch(struct mt792x_dev *dev);
bool mt7932_host_grant_allowed(struct mt792x_dev *dev, const u8 *data,
			       size_t size);
bool mt7932_host_mgmt_subtype(u16 subtype);
bool mt7932_host_data_allowed(struct mt792x_dev *dev, struct sk_buff *skb,
			      struct mt76_wcid *wcid);
bool mt7932_host_tx_allowed(struct mt792x_dev *dev, struct sk_buff *skb);
void mt7932_host_event(struct mt792x_dev *dev, struct sk_buff *skb);

int mt7932_host_set_key(struct ieee80211_hw *hw, enum set_key_cmd cmd,
			struct ieee80211_vif *vif, struct ieee80211_sta *sta,
			struct ieee80211_key_conf *key);
void mt7932_host_clear_group_keys(struct mt792x_dev *dev,
				  struct ieee80211_vif *vif);

void mt7932_host_flush(struct ieee80211_hw *hw, struct ieee80211_vif *vif,
		       u32 queues, bool drop);
void mt7932_host_sw_scan(struct ieee80211_hw *hw, struct ieee80211_vif *vif,
			 const u8 *mac);

void mt7932_host_sw_scan_complete(struct ieee80211_hw *hw,
				  struct ieee80211_vif *vif);

#endif
