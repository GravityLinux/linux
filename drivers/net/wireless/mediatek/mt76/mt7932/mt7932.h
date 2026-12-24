/* SPDX-License-Identifier: BSD-3-Clause-Clear */
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2020 MediaTek Inc. */

#ifndef __MT7932_H
#define __MT7932_H

#include "../mt792x.h"
#include <crypto/sha2.h>
#include "station.h"
#include "../mt792x_connac2.h"
#include "calibration.h"
#include "mcu.h"

#define MT7932_WTBL_SIZE 49
#define MT7932_MGMT_WCID (MT7932_WTBL_SIZE - 1)
#define MT7932_BMC_WCID 7
#define MT7932_PROBE_BITMAP_BYTES 40
#define MT7932_FIRMWARE_WM "mediatek/W7932_2.bin"
#define MT7932_ROM_PATCH "mediatek/WIFI_MT7932_patch_mcu_1_2_hdr.bin"

/* Firmware negotiates BA in normal receive mode. mt76 retains reordering. */
struct mt7932_sta {
	struct mt792x_sta mt792x;
	/* Protect RX BA state shared by firmware events and mac80211. */
	spinlock_t ba_lock;
	struct {
		u16 ssn;
		u16 size;
		bool active;
	} rx_ba[IEEE80211_NUM_TIDS];
};

static inline struct mt7932_sta *mt7932_sta_priv(struct ieee80211_sta *sta)
{
	return (struct mt7932_sta *)sta->drv_priv;
}

void mt7932_ba_event(struct mt792x_dev *dev, struct sk_buff *skb);

struct mt7932_vif {
	struct mt792x_vif mt792x;
	bool roc_join_held;
	bool mu_edca_active;
	u8 enc_status;
	u8 auth_mode;
	u8 gtk_key_mask;
	u8 igtk_key_mask;
	u8 igtk_alg[2];
};

static inline struct mt7932_vif *mt7932_vif_priv(struct mt792x_vif *vif)
{
	return container_of(vif, struct mt7932_vif, mt792x);
}

struct mt7932_dev {
	struct mt792x_dev mt792x;
	struct mt7932_factory *factory;
	struct mt7932_cal_ack *cal_ack;
	u8 mt7932_probe_bitmap[MT7932_PROBE_BITMAP_BYTES];
	bool mt7932_probe_ready;
	/* Host-managed station, calibration and key completion state. */
	struct mt7932_host *host_auth;
	u8 pwr_mode_6g;
	s8 tpe_max_eirp_half_dbm[4];
	u32 rx_filter;
};

static inline struct mt7932_dev *mt7932_priv(struct mt792x_dev *dev)
{
	return container_of(dev, struct mt7932_dev, mt792x);
}

int mt7932_load_firmware(struct mt792x_dev *dev);
int mt7932_load_calibration(struct mt792x_dev *dev);
int mt7932_mcu_start(struct mt792x_phy *phy);

int mt7932_mcu_add_interface(struct mt792x_dev *dev, struct ieee80211_vif *vif,
			     struct mt792x_vif *mvif, bool enable);
int mt7932_fill_channel_request(struct mt792x_phy *phy,
				struct mt7932_host_channel_request *request);
int mt7932_mcu_set_channel(struct mt792x_phy *phy, u8 bss_idx);
int mt7932_bss_update(struct mt792x_dev *dev, struct ieee80211_vif *vif,
		      bool associated);

int mt7932_sta_update(struct mt792x_dev *dev, struct ieee80211_sta *sta,
		      struct ieee80211_vif *vif, bool enable,
		      enum mt76_sta_info_state state);
int mt7932_mcu_send_message(struct mt76_dev *mdev, struct sk_buff *skb, int cmd,
			    int *seq);
int mt7932_mcu_parse_response(struct mt76_dev *mdev, int cmd,
			      struct sk_buff *skb, int seq);

#define to_rcpi(rssi) (2 * (rssi) + 220)

#define MT7932_TX_RING_SIZE 2048
#define MT7932_TX_MCU_RING_SIZE 256
#define MT7932_TX_FWDL_RING_SIZE 128

#define MT7932_RX_RING_SIZE 1536
#define MT7932_RX_MCU_RING_SIZE 8
#define MT7932_RX_MCU_WA_RING_SIZE 512

#define MT7932_EEPROM_SIZE 3584
#define MT7932_TOKEN_SIZE 8192

#define MT7932_SKU_RATE_NUM 161
#define MT7932_SKU_MAX_DELTA_IDX MT7932_SKU_RATE_NUM
#define MT7932_SKU_TABLE_SIZE (MT7932_SKU_RATE_NUM + 1)

#define MCU_UNI_EVENT_ROC 0x27
#define MCU_UNI_EVENT_CLC 0x80

#define EXT_CMD_RADIO_LED_CTRL_ENABLE 0x1
#define EXT_CMD_RADIO_ON_LED 0x2
#define EXT_CMD_RADIO_OFF_LED 0x3

#define WF_RF_PIN_INIT 0x0
#define WF_RF_PIN_POLL 0x1

enum { UNI_ROC_ACQUIRE, UNI_ROC_ABORT, UNI_ROC_NUM };

enum mt7932_roc_req {
	MT7932_ROC_REQ_JOIN,
	MT7932_ROC_REQ_ROC,
	MT7932_ROC_REQ_NUM
};

enum { UNI_EVENT_ROC_GRANT = 0, UNI_EVENT_ROC_TAG_NUM };

enum mt7932_txq_id {
	MT7932_TXQ_BAND0,
	MT7932_TXQ_BAND1,
	MT7932_TXQ_FWDL = 16,
	MT7932_TXQ_MCU_WM,
};

enum mt7932_rxq_id {
	MT7932_RXQ_BAND0 = 0,
	MT7932_RXQ_BAND1,
	MT7932_RXQ_MCU_WM = 0,
};

extern const struct ieee80211_ops mt7932_ops;

int mt7932_register_device(struct mt792x_dev *dev);
void mt7932_set_stream_he_caps(struct mt792x_phy *phy);

int mt7932_run_firmware(struct mt792x_dev *dev);
int mt7932_set_channel(struct mt76_phy *mphy);
int mt7932_mcu_set_bss_pm(struct mt792x_dev *dev, struct ieee80211_vif *vif,
			  bool enable);
int mt7932_mcu_sta_update(struct mt792x_dev *dev, struct ieee80211_sta *sta,
			  struct ieee80211_vif *vif, bool enable,
			  enum mt76_sta_info_state state);

int mt7932_mcu_set_tx(struct mt792x_dev *dev, struct ieee80211_vif *vif);
int mt7932_mcu_set_sr_params(struct mt792x_dev *dev, struct ieee80211_vif *vif);
int mt7932_mcu_set_rate_txpower(struct mt792x_dev *dev);
int mt7932_mcu_set_ap_power_limit(struct mt792x_dev *dev, bool enable,
				  int max_pwr_half_dbm);
bool mt7932_update_6g_power_state(struct mt792x_dev *dev,
				  struct ieee80211_bss_conf *info, bool assoc);
int mt7932_mcu_set_eeprom(struct mt792x_dev *dev);

void mt7932_mcu_rx_event(struct mt792x_dev *dev, struct sk_buff *skb);
int mt7932_mcu_set_rxfilter(struct mt792x_dev *dev, u32 fif, u8 bit_op,
			    u32 bit_map);

static inline u32 mt7932_reg_map_l1(struct mt792x_dev *dev, u32 addr)
{
	u32 offset = FIELD_GET(MT_HIF_REMAP_L1_OFFSET, addr);
	u32 base = FIELD_GET(MT_HIF_REMAP_L1_BASE, addr);

	mt76_rmw_field(dev, MT_HIF_REMAP_L1, MT_HIF_REMAP_L1_MASK, base);
	/* use read to push write */
	mt76_rr(dev, MT_HIF_REMAP_L1);

	return MT_HIF_REMAP_BASE_L1 + offset;
}

static inline u32 mt7932_l1_rr(struct mt792x_dev *dev, u32 addr)
{
	return mt76_rr(dev, mt7932_reg_map_l1(dev, addr));
}

static inline void mt7932_l1_wr(struct mt792x_dev *dev, u32 addr, u32 val)
{
	mt76_wr(dev, mt7932_reg_map_l1(dev, addr), val);
}

static inline u32 mt7932_l1_rmw(struct mt792x_dev *dev, u32 addr, u32 mask,
				u32 val)
{
	val |= mt7932_l1_rr(dev, addr) & ~mask;
	mt7932_l1_wr(dev, addr, val);

	return val;
}

#define mt7932_l1_set(dev, addr, val) mt7932_l1_rmw(dev, addr, 0, val)
#define mt7932_l1_clear(dev, addr, val) mt7932_l1_rmw(dev, addr, val, 0)

int mt7932_mac_init(struct mt792x_dev *dev);
int mt7932_mac_sta_add(struct mt76_dev *mdev, struct ieee80211_vif *vif,
		       struct ieee80211_sta *sta);
int mt7932_mac_sta_event(struct mt76_dev *mdev, struct ieee80211_vif *vif,
			 struct ieee80211_sta *sta, enum mt76_sta_event ev);
void mt7932_mac_sta_remove(struct mt76_dev *mdev, struct ieee80211_vif *vif,
			   struct ieee80211_sta *sta);
void mt7932_mac_reset_work(struct work_struct *work);
int mt7932e_tx_prepare_skb(struct mt76_dev *mdev, void *txwi_ptr,
			   enum mt76_txq_id qid, struct mt76_wcid *wcid,
			   struct ieee80211_sta *sta,
			   struct mt76_tx_info *tx_info);

bool mt7932_rx_check(struct mt76_dev *mdev, void *data, int len);
void mt7932_queue_rx_skb(struct mt76_dev *mdev, enum mt76_rxq_id q,
			 struct sk_buff *skb, u32 *info);

void mt7932_roc_work(struct work_struct *work);

void mt7932_coredump_work(struct work_struct *work);

int mt7932e_driver_own(struct mt792x_dev *dev);
int mt7932e_mac_reset(struct mt792x_dev *dev);
int mt7932e_mcu_init(struct mt792x_dev *dev);

int mt7932_set_tx_sar_pwr(struct ieee80211_hw *hw,
			  const struct cfg80211_sar_specs *sar);

int mt7932_mcu_set_roc(struct mt792x_phy *phy, struct mt792x_vif *vif,
		       struct ieee80211_channel *chan, int duration,
		       enum mt7932_roc_req type, u8 token_id);
int mt7932_mcu_abort_roc(struct mt792x_phy *phy, struct mt792x_vif *vif,
			 u8 token_id);
void mt7932_roc_abort_sync(struct mt792x_dev *dev);
int mt7932_release_channel(struct ieee80211_vif *vif);
int mt7932_request_channel(struct ieee80211_vif *vif, enum mt7932_roc_req type);

void mt7932_dma_prefetch(struct mt792x_dev *dev);
void mt7932_dma_config(struct mt792x_dev *dev);
int mt7932_wfsys_reset(struct mt792x_dev *dev);
int mt7932_dma_init(struct mt792x_dev *dev);

#endif
