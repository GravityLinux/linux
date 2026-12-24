/* SPDX-License-Identifier: BSD-3-Clause-Clear */
/* Copyright (c) 2026 The Gravity Linux Contributors */
#ifndef __MT7932_MCU_H
#define __MT7932_MCU_H

#include "../mt76_connac_mcu.h"

#define MT7932_EEPROM_BLOCK_SIZE 16

/* MT7932 flat command IDs are distinct from Connac unified commands. */
/* Public CMD_UPDATE_STA_RECORD v1 wire layout. Station IDs and WLAN/WTBL
 * rows are distinct namespaces; shared BASIC uses its explicit record ID.
 */
#define MT7932_STA_FLAT_FIRST_PEER 2
#define MT7932_STA_RECORD_NONE 0xfe

enum mt7932_rts_policy {
	MT7932_RTS_AUTO = 0,
	MT7932_RTS_STATIC_BW = 1,
	MT7932_RTS_DYNAMIC_BW = 2,
	MT7932_RTS_LEGACY = 3,
	MT7932_RTS_NONE = 7,
};

enum mt7932_auth_mode {
	MT7932_AUTH_OPEN = 0,
	MT7932_AUTH_WPA2_SAE = 6,
	MT7932_AUTH_WPA2_PSK = 7,
	MT7932_AUTH_OWE = 12,
};

enum mt7932_enc_status {
	MT7932_ENC_WEP = 0,
	MT7932_ENC_DISABLED = 1,
	MT7932_ENC_TKIP = 4,
	MT7932_ENC_CCMP = 6,
	MT7932_ENC_GCMP = 8,
};

#define MT7932_DBDC_BAND_AUTO 4

enum mt7932_mcu_command {
	MT7932_CMD_BASIC_CONFIG = 0x02,
	MT7932_CMD_ADD_REMOVE_KEY = 0x07,
	MT7932_CMD_DEFAULT_KEY_ID = 0x08,
	MT7932_CMD_SET_RX_FILTER = 0x0a,
	MT7932_CMD_ACTIVATE_BSS = 0x11,
	MT7932_CMD_SET_BSS = 0x12,
	MT7932_CMD_SET_STA = 0x13,
	MT7932_CMD_REMOVE_STA = 0x14,
	MT7932_CMD_SET_RLM = 0x19,
	MT7932_CMD_TX_AMPDU = 0x1f,
	MT7932_CMD_ADDBA_REJECT = 0x20,
	MT7932_CMD_DBDC = 0x28,
	MT7932_CMD_SET_AP_CONSTRAINT_PWR = 0x5b,
	MT7932_CMD_QUEUE_MANAGEMENT = 0x6b,
	MT7932_CMD_CUSTOMER_CONFIG = 0x70,
	MT7932_CMD_RUNTIME_93 = 0x93, /* Meaning not established on this ABI. */
	MT7932_CMD_SET_6G_LEGACY_PWR = 0x95,
	MT7932_CMD_PROBE_PRIVACY = 0x9b,
	MT7932_CMD_BEACON_PARSE = 0xaf,
	MT7932_CMD_SET_SR_PARAMS = 0xb1,
	MT7932_CMD_AIS_MAC = 0xb8,
	MT7932_CMD_CAL_PROFILE = 0xbf,
	MT7932_CMD_PRECAL = 0xd6,
	MT7932_CMD_CAL_D7 = 0xd7,
	MT7932_CMD_RTS = 0xdc,
	MT7932_CMD_HIF_CTRL = 0xf6,
	MT7932_CMD_SET_MONITOR = 0xfc,
	MT7932_CMD_SME_CONNECT = 0x40ea,
	MT7932_CMD_SME_DISCONNECT = 0x42ea,
	MT7932_CMD_SME_DHCP_RELEASE = 0x47ea,
	MT7932_CMD_SME_CONFIG = 0x4eea,
	MT7932_CMD_SDB_SWITCH = 0x51ea,
	MT7932_CMD_SME_RNR = 0x60ea,
	MT7932_CMD_CAL_EXT_21 = 0x21ed,
};

enum mt7932_fw_band {
	MT7932_BAND_UNSPECIFIED = 0,
	MT7932_BAND_2GHZ = 1,
	MT7932_BAND_5GHZ = 2,
	MT7932_BAND_6GHZ = 3,
};

enum mt7932_hif_action {
	MT7932_HIF_SUSPEND,
	MT7932_HIF_RESUME,
};

enum mt7932_hif_type {
	MT7932_HIF_PCIE = 2,
};

enum mt7932_hif_direction {
	MT7932_HIF_TX = 1,
};

enum mt7932_hif_status {
	MT7932_HIF_BUSY = 1,
	MT7932_HIF_IDLE = 2,
	MT7932_HIF_INVALID = 3,
};

struct mt7932_hif_request {
	u8 type;
	u8 direction;
	u8 stop;
	u8 suspend_notify;
	__le32 wakeup_type;
	__le32 gpio;
	__le32 gpio_timer;
	__le32 parameter;
	u8 reserved[16];
} __packed;

struct mt7932_hif_event {
	u8 type;
	u8 tx_status;
	u8 rx_status;
	u8 suspend_notify;
	u8 reserved[32];
} __packed;

enum mt7932_bss_index {
	MT7932_AIS_BSS = 0,
	MT7932_DISCOVERY_BSS = 1,
	MT7932_AUX_SCAN_BSS = 2,
};

enum mt7932_network_type {
	MT7932_NETWORK_AIS = 0,
	MT7932_NETWORK_P2P = 1,
};

/* Public station-type bitmasks for an AP peer in the selected BSS role. */
enum mt7932_station_type {
	MT7932_STA_TYPE_INFRA_AP = 0x41,
	MT7932_STA_TYPE_P2P_AP = 0x42,
};

#define MT7932_NO_WCID U8_MAX
/* Retain the existing defensive bound; this is not a decoded table size. */
#define MT7932_PEER_WCID_LIMIT 48
#define MT7932_BMC_WCID 7
#define MT7932_CONNECTION_STA_COUNT 2
#define MT7932_CONNECTION_WTBL_COUNT 4

struct mt7932_connect_resources {
	u8 update, sta_count, wtbl_count, reserved;
	u8 sta_ids[MT7932_CONNECTION_STA_COUNT];
	u8 reserved1[6];
	u8 wtbl_ids[MT7932_CONNECTION_WTBL_COUNT];
} __packed;

static_assert(sizeof(struct mt7932_connect_resources) == 16);
static_assert(offsetof(struct mt7932_connect_resources, sta_ids) == 4);
static_assert(offsetof(struct mt7932_connect_resources, wtbl_ids) == 12);
#define MT7932_SCAN_SEQUENCE_MASK GENMASK(6, 0)
#define MT7932_SCAN_DISABLE_DBDC BIT(1)
#define MT7932_SCAN_PASSIVE 0
#define MT7932_SCAN_ACTIVE 1
#define MT7932_SCAN_SSID_WILDCARD BIT(0)
#define MT7932_SCAN_SSID_SPECIFIED_WILDCARD BIT(2)
#define MT7932_SCAN_MAX_SSIDS 4
/* The scan request carries two lists of 32 channels. */
#define MT7932_SCAN_MAX_CHANNELS 64
#define MT7932_SCAN_SPECIFIED_SSIDS BIT(3)
#define MT7932_SCAN_DWELL_MS 150
#define MT7932_SCAN_MIN_DWELL_MS 120
#define MT7932_SCAN_FW_TIMEOUT_MS 10000

/* MT7932 boot replies are one-based, unlike mt76's generic PATCH_* enum. */
enum mt7932_patch_sem_status {
	MT7932_PATCH_SEM_BUSY = 1,
	MT7932_PATCH_ALREADY_LOADED = 2,
	MT7932_PATCH_SEM_ACQUIRED = 3,
};

#define MT7932_PATCH_SEM_REQUEST 2
#define MT7932_PATCH_WIFI_SECTION 0x100
#define MT7932_FW_SCATTER_CHUNK 2048
#define MT7932_FW_MAX_REGIONS 10

/* Private board-calibration replay file. Command descriptors/sequence
 * numbers are constructed afresh; this records payloads and command policy.
 */
#define MT7932_CAL_MAGIC "MT7932C1"
#define MT7932_CAL_MAX_FILE_SIZE SZ_64K
#define MT7932_CAL_MAX_RECORDS 128
#define MT7932_CAL_MAX_PAYLOAD 1536
#define MT7932_CAL_EXT_FRAGMENT 3
#define MT7932_CAL_EXT_MAX_DATA SZ_1K
#define MT7932_CAL_PROFILE_SELECTOR 9 /* Selector semantics unresolved. */

struct mt7932_cal_file_header {
	u8 magic[8];
	u8 mac[ETH_ALEN];
	u8 reserved[2];
	__le32 count;
} __packed;

struct mt7932_cal_file_record {
	u8 cid;
	u8 ext_cid;
	u8 set_query;
	u8 wait_response;
	__le32 len;
	u8 data[];
} __packed;

struct mt7932_cal_ext_fragment {
	u8 type;
	u8 reserved;
	__le16 len;
	u8 data[];
} __packed;

struct mt7932_cal_profile_query {
	u8 unknown_0[3];
	u8 selector;
	u8 unknown_4[16];
} __packed;

struct mt7932_cal_profile_reply {
	u8 unknown_0[12];
	u8 cid;
	u8 unknown_13[7];
} __packed;

/* Calibration data uses the same flat header at startup and on request. */
struct mt7932_precal_key {
	__le32 selector;
	__le32 frequency;
	__le32 control;
} __packed;

struct mt7932_precal_request {
	__le32 unknown_0;
	struct mt7932_precal_key key;
} __packed;
static_assert(sizeof(struct mt7932_precal_request) == 16);

/* Unsolicited EVENT 0xD7 payload requesting calibration blocks for a channel. */
struct mt7932_precal_event {
	__le32 dbdc_idx;
	__le32 dbdc_en;
	__le32 band; /* 0 = 2.4 GHz, 1 = 5 GHz, 2 = 6 GHz */
	__le32 channel;
} __packed;
static_assert(sizeof(struct mt7932_precal_event) == 16);

struct mt7932_cal_record {
	u8 class, operation;
	__le16 id;
	__le32 len;
	union {
		struct mt7932_precal_key key;
		struct {
			__le32 selector, frequency, control;
		};
	};
	u8 data[];
} __packed;
static_assert(sizeof(struct mt7932_cal_record) == 20);

/* Bits/values here belong to MT7932's password-offload ABI, not nl80211
 * suite selectors or gen4m's separate authentication-mode enum.
 */
#define MT7932_SME_AUTH_SAE BIT(10)
#define MT7932_SME_MFP_REQUIRED BIT(1)
#define MT7932_SME_CONNECT_FLAGS BIT(16)
#define MT7932_SME_PASSWORD_FORMAT 10
/* Observed SAE-PK options, not a management-frame-protection setting. */
#define MT7932_SME_NATIVE_SAE_PK_POLICY 2
#define MT7932_SME_NATIVE_AUTH_POLICY BIT(2)
/* Explicit RSN SAE selector; distinct from the coarse security word. */
#define MT7932_SME_AKM_SAE BIT(12)
/* Units and individual semantics of these observed native policies unknown. */
#define MT7932_SME_NATIVE_DEADLINE 120
#define MT7932_SME_NATIVE_COMPATIBILITY 20
#define MT7932_SME_NATIVE_PROFILE 0x00020407
#define MT7932_DISCONNECT_POLICY 8
#define MT7932_DISCONNECT_PEER_TAG 1
#define MT7932_DISCONNECT_TRAILER 30
#define MT7932_POWER_MAX_CHANNELS 8
#define MT7932_POWER_RATE_ENTRIES 121
#define MT7932_POWER_LEGACY_RATE_ENTRIES 32
#define MT7932_POWER_WIRE_VERSION 3
#define MT7932_POWER_MAX_HALF_DBM 63
#define MT7932_POWER_MIN_HALF_DBM (-32)
#define MT7932_POWER_VLP_MAX_HALF_DBM 28 /* 14 dBm */
#define MT7932_POWER_UNSET 0x7f

/* CMD 0x5D header byte 1 bitfield */
#define MT7932_PWR_FLAG_PER_RATE BIT(1)
#define MT7932_PWR_FLAG_VLP BIT(2)
#define MT7932_PWR_FLAG_1SS_BITMAP BIT(3)
#define MT7932_PWR_MODE_MASK GENMASK(6, 4)

enum mt7932_6g_power_mode {
	MT7932_PWR_MODE_SP = 0,
	MT7932_PWR_MODE_LPI = 1,
	MT7932_PWR_MODE_VLP = 2,
};

enum mt7932_pwr_subtable {
	MT7932_PWR_SUBTABLE_PER_RATE = 0,
	MT7932_PWR_SUBTABLE_SAR = 1,
	MT7932_PWR_SUBTABLE_SDB = 2,
	MT7932_PWR_SUBTABLE_TPE = 3,
	MT7932_PWR_SUBTABLE_2G_COMMON = 4,
	MT7932_PWR_SUBTABLE_6G_UNSUPP = 5,
};

struct mt7932_power_limit_hdr {
	u8 ver;
	u8 flags;
	__le16 len;
	u8 n_chan;
	u8 band;
	u8 last_msg;
	u8 sub_table;
	u8 alpha2[4];
	u8 aux[32];
} __packed;

struct mt7932_power_channel {
	u8 channel;
	s8 rate_limit[MT7932_POWER_RATE_ENTRIES];
} __packed;

struct mt7932_power_legacy_channel {
	u8 channel;
	s8 rate_limit[MT7932_POWER_LEGACY_RATE_ENTRIES];
} __packed;

struct mt7932_power_6g_unsupp {
	struct mt7932_power_limit_hdr hdr;
	u8 bitmap[488];
} __packed;

struct mt7932_ap_constraint_pwr {
	u8 ver;
	u8 reserved_1[4];
	u8 enable;
	u8 max_pwr;
	u8 mode;
	u8 reserved_8[32];
} __packed;

static_assert(sizeof(struct mt7932_power_limit_hdr) == 44);
static_assert(sizeof(struct mt7932_power_legacy_channel) == 33);
static_assert(sizeof(struct mt7932_power_6g_unsupp) == 0x214);
static_assert(sizeof(struct mt7932_ap_constraint_pwr) == 40);

struct mt7932_basic_config {
	u8 native_80211;
	u8 assert_path;
	u8 debug_level;
	u8 unknown_3;
	__le16 rx_checksum;
	__le16 tx_checksum;
	u8 segmentation;
	u8 reserved[3];
	u8 unknown_extension[8];
	u8 rx_max_mpdu_len; /* 0 = 3895 B, 1 = 7991 B, 2 = 11454 B */
	u8 unknown_extension_tail[3];
} __packed;

/* MT7932 extends the legacy 12-byte config. Byte 0x14 (rx_max_mpdu_len) is 0
 * (3895 B) to match the MDP RX path limit.
 */
#define MT7932_BASIC_CONFIG_INITIALIZER(_native)                      \
	{                                                             \
		.native_80211 = (_native),                            \
		.unknown_3 = 3,                                       \
		.unknown_extension = { 1, 0, 2, 3, 0, 0x20, 0, 0 },   \
		.rx_max_mpdu_len = 0,                                 \
	}

/* Privacy bitmap: ordinary IE IDs occupy 256 bits, followed by 64 extension
 * IDs. The inclusive final-byte index is 39; extension 58 is in that byte.
 */
#define MT7932_PRIVACY_ORDINARY_BYTES (U8_MAX / BITS_PER_BYTE + 1)
#define MT7932_PRIVACY_EXTENSION_BYTES 8
struct mt7932_probe_privacy {
	u8 subcommand;
	u8 unknown_1[3];
	u8 last_bitmap_byte;
	u8 unknown_policy0;
	u8 unknown_policy1;
	u8 bitmap[MT7932_PRIVACY_ORDINARY_BYTES +
		  MT7932_PRIVACY_EXTENSION_BYTES];
	u8 reserved_tail[13];
} __packed;

/* The native activation command's last byte is 1, although an older public
 * gen4m structure calls it reserved. Do not infer a new meaning from that.
 */
struct mt7932_activate_bss {
	u8 bss_idx;
	u8 active;
	u8 network_type;
	u8 omac_idx;
	u8 mac[ETH_ALEN];
	u8 bmc_wcid;
	u8 unknown_11;
} __packed;

struct mt7932_ais_mac {
	u8 bss_idx;
	u8 reserved;
	u8 mac[ETH_ALEN];
} __packed;

/* Legacy RLM layout, corroborated against gen4m CMD_SET_BSS_RLM_PARAM. */
struct mt7932_rlm {
	u8 bss_idx;
	u8 band;
	u8 primary_channel;
	u8 secondary_channel_offset;
	u8 erp_protection;
	u8 ht_protection;
	u8 greenfield_operation;
	u8 tx_rifs;
	__le16 ht_operation3;
	__le16 ht_operation2;
	u8 ht_operation1;
	u8 short_preamble;
	u8 short_slot_time;
	u8 vht_width;
	u8 center_channel1;
	u8 center_channel2;
	__le16 vht_basic_mcs;
	u8 tx_nss;
	u8 rx_nss;
} __packed;

/* Flat gen4m records. Unknown fields are retained without assigning meanings
 * from older ABI revisions. All offsets below are relative to the payload.
 */
struct mt7932_bss_info {
	u8 bss_idx;
	u8 connection_state;
	u8 op_mode;
	u8 ssid_len;
	u8 ssid[IEEE80211_MAX_SSID_LEN];
	u8 bssid[ETH_ALEN];
	u8 qos;
	u8 version;
	__le16 operational_rates;
	__le16 basic_rates;
	u8 ap_sta_idx;
	u8 reserved_31;
	__le16 default_fixed_rate;
	u8 non_ht_basic_phy;
	u8 auth_mode;
	u8 enc_status;
	u8 phy_type_set;
	u8 wapi_mode;
	u8 ap_mode;
	u8 bmc_wlan_idx;
	u8 hidden_ssid_mode;
	u8 disconnect_threshold;
	u8 unknown_3d[3];
	__le32 unknown_40;
	struct mt7932_rlm rlm;
	u8 dbdc_band;
	u8 wmm_idx;
	u8 dbdc_action;
	u8 nss;
	u8 reserved_5e[2];
	u8 he_oper_params[3];
	u8 bss_color;
	__le16 he_basic_mcs;
	u8 max_bssid_indicator;
	u8 mbssid_index;
	u8 reserved_68[12];
} __packed;

struct mt7932_sta_record {
	u8 record_id;
	u8 type;
	u8 mac[ETH_ALEN];
	__le16 aid;
	__le16 listen_interval;
	u8 bss_idx;
	u8 desired_phy;
	__le16 desired_rates;
	__le16 basic_rates;
	u8 qos;
	u8 uapsd_supported;
	u8 state;
	u8 mcs_set;
	u8 mcs32;
	u8 version;
	u8 rx_mcs[10];
	__le16 rx_highest;
	__le32 tx_rate_info;
	__le16 ht_cap;
	__le16 ht_extended;
	__le32 tx_beamforming_cap;
	u8 ampdu_param;
	u8 asel_cap;
	u8 rcpi;
	u8 need_response;
	u8 uapsd_ac;
	u8 uapsd_sp;
	u8 wlan_idx;
	u8 bmc_wlan_idx;
	__le32 vht_cap;
	struct ieee80211_vht_mcs_info vht_mcs;
	u8 rts_policy;
	u8 opmode;
	u8 traffic_type;
	u8 tx_greenfield;
	u8 tx_sgi;
	u8 tx_stbc;
	__le16 default_rate;
	u8 tx_ampdu;
	u8 rx_ampdu;
	u8 reserved_4e[2];
	__le32 fixed_phy_rate;
	__le16 max_link_speed;
	__le16 min_link_speed;
	__le32 unknown_58;
	union {
		struct {
			u8 tx;
			u8 rx;
			u8 reserved[2];
		} __packed ht;
		struct {
			__le16 tx;
			__le16 rx;
		} __packed he;
	} ba_window;
	__le16 pfmu_id;
	u8 su_mu;
	u8 explicit_txbf;
	u8 sounding_phy;
	u8 ndpa_rate;
	u8 ndp_rate;
	u8 report_poll_rate;
	u8 tx_mode;
	u8 nc;
	u8 nr;
	u8 bandwidth;
	u8 total_mem;
	u8 mem_20mhz;
	struct {
		u8 row;
		u8 column;
	} __packed bf_mem[4];
	__le16 smart_antenna;
	u8 spatial_extension_idx;
	u8 ibf_timeout;
	u8 ibf_bandwidth;
	u8 ibf_ncol;
	u8 ibf_nrow;
	u8 unknown_7d;
	u8 unknown_7e[2];
	u8 tx_amsdu_in_ampdu;
	u8 rx_amsdu_in_ampdu;
	u8 reserved_82;
	u8 unknown_83;
	__le32 tx_max_amsdu_len;
	u8 he_mac[6];
	u8 he_phy[11];
	u8 reserved_99[3];
	struct ieee80211_he_mcs_nss_supp he_mcs;
	__le16 he_6ghz_cap;
	u8 reserved_aa[30];
} __packed;

/* The qualified removal request has a fifth byte, unlike older gen4m ABIs. */
struct mt7932_remove_sta {
	u8 action;
	u8 record_id;
	u8 bss_idx;
	u8 unknown_3;
	u8 reserved;
} __packed;

struct mt7932_dbdc {
	u8 enabled;
	u8 wmm_band_bitmap;
	u8 update_next_channel;
	u8 reserved_3;
	u8 version;
	u8 unknown_5;
	__le16 len;
	u8 primary_channel;
	u8 wmm_queue_idx;
	u8 rf_band;
	u8 reserved_b;
	u8 unknown_c[24];
} __packed;

/* These queue-management payloads have not been decoded into fields. */
struct mt7932_queue_management {
	u8 unknown_0[32];
} __packed;

#define MT7932_RXFILTER_DIRECTED BIT(0)
#define MT7932_RXFILTER_MCAST BIT(1)
#define MT7932_RXFILTER_ALL_MCAST BIT(2)
#define MT7932_RXFILTER_BCAST BIT(3)
#define MT7932_RXFILTER_LOW_MASK GENMASK(3, 0)
#define MT7932_RXFILTER_FWD_ASSOC BIT(28)
#define MT7932_RXFILTER_FWD_AUTH BIT(29)
#define MT7932_RXFILTER_FWD_ACTION BIT(30)
#define MT7932_RXFILTER_FWD_PROBE_REQ BIT(31)
#define MT7932_RXFILTER_POLICY_MASK GENMASK(31, 28)
#define MT7932_RXFILTER_POLICY_DEFAULT \
	(MT7932_RXFILTER_FWD_AUTH | MT7932_RXFILTER_FWD_ACTION)

struct mt7932_rx_filter {
	__le32 filter;
	u8 unknown_4[64];
} __packed;

struct mt7932_sr_params {
	u8 reserved_0[4];
	u8 bss_idx;
	u8 sr_control;
	u8 non_srg_obss_pd_max_offset;
	u8 srg_obss_pd_min_offset;
	u8 srg_obss_pd_max_offset;
	u8 reserved_9[3];
	u8 srg_bss_color_bitmap[8];
	u8 srg_partial_bssid_bitmap[8];
	u8 reserved_1c[32];
} __packed;

struct mt7932_eeprom_header {
	u8 buffer_mode;
	u8 format;
	__le16 len;
} __packed;

struct mt7932_eeprom_upload {
	struct mt7932_eeprom_header hdr;
	u8 data[1024];
} __packed;

struct mt7932_nic_power {
	u8 mode;
	u8 reserved[3];
} __packed;

struct mt7932_patch_semaphore {
	__le32 op;
} __packed;

struct mt7932_patch_finish {
	u8 check_crc;
	u8 reserved[3];
} __packed;

static_assert(sizeof(struct mt7932_bss_info) == 116);
static_assert(offsetof(struct mt7932_bss_info, operational_rates) == 0x2c);
static_assert(offsetof(struct mt7932_bss_info, ap_sta_idx) == 0x30);
static_assert(offsetof(struct mt7932_bss_info, unknown_40) == 0x40);
static_assert(offsetof(struct mt7932_bss_info, rlm) == 0x44);
static_assert(offsetof(struct mt7932_bss_info, he_oper_params) == 0x60);
static_assert(sizeof(struct mt7932_sta_record) == 200);
static_assert(offsetof(struct mt7932_sta_record, tx_rate_info) == 0x24);
static_assert(offsetof(struct mt7932_sta_record, need_response) == 0x33);
static_assert(offsetof(struct mt7932_sta_record, vht_mcs) == 0x3c);
static_assert(offsetof(struct mt7932_sta_record, unknown_58) == 0x58);
static_assert(offsetof(struct mt7932_sta_record, ba_window) == 0x5c);
static_assert(offsetof(struct mt7932_sta_record, pfmu_id) == 0x60);
static_assert(offsetof(struct mt7932_sta_record, unknown_7d) == 0x7d);
static_assert(offsetof(struct mt7932_sta_record, unknown_83) == 0x83);
static_assert(offsetof(struct mt7932_sta_record, he_mac) == 0x88);
static_assert(offsetof(struct mt7932_sta_record, he_phy) == 0x8e);
static_assert(offsetof(struct mt7932_sta_record, he_mcs) == 0x9c);
static_assert(offsetof(struct mt7932_sta_record, he_6ghz_cap) == 0xa8);
static_assert(sizeof(struct mt7932_remove_sta) == 5);
static_assert(sizeof(struct mt7932_dbdc) == 36);
static_assert(offsetof(struct mt7932_dbdc, len) == 6);
static_assert(sizeof(struct mt7932_queue_management) == 32);
static_assert(sizeof(struct mt7932_rx_filter) == 68);
static_assert(sizeof(struct mt7932_sr_params) == 60);
static_assert(offsetof(struct mt7932_sr_params, bss_idx) == 0x04);
static_assert(offsetof(struct mt7932_sr_params, srg_bss_color_bitmap) == 0x0c);
static_assert(offsetof(struct mt7932_sr_params, srg_partial_bssid_bitmap) ==
	      0x14);
static_assert(sizeof(struct mt7932_eeprom_header) == 4);
static_assert(offsetof(struct mt7932_eeprom_upload, data) == 4);
static_assert(sizeof(struct mt7932_eeprom_upload) == 1028);
static_assert(sizeof(struct mt7932_nic_power) == 4);
static_assert(sizeof(struct mt7932_patch_semaphore) == 4);
static_assert(sizeof(struct mt7932_patch_finish) == 4);

enum mt7932_event {
	MT7932_EVENT_RX_ADDBA = 0x0a,
	MT7932_EVENT_RX_DELBA = 0x0b,
	MT7932_EVENT_ACTIVATE_STA = 0x0c,
	MT7932_EVENT_ADD_PKEY_DONE = 0x24,
	MT7932_EVENT_PRECAL_REQUEST = 0xd7,
	MT7932_EVENT_PRECAL_DONE = 0xd9,
	MT7932_EVENT_MLME = 0xea,
	MT7932_EVENT_MLME_ALT = 0xee,
	MT7932_EVENT_HIF_CTRL = 0xf6,
	MT7932_EVENT_COMMAND_RESULT = 0xfd,
};

#define MT7932_BOOT_PACKET_TYPE 0xe000
#define MT7932_ROM_PACKET_TYPE 7
#define MT7932_RUNTIME_PACKET_TYPE 0x3800
#define MT7932_BOOT_SUCCESS 1
/* ROM has no four-byte extended event tail. */
#define MT7932_BOOT_HEADER_SIZE offsetof(struct mt76_connac2_mcu_rxd, ext_eid)

/* CMD_MONITOR_SET_INFO configures the raw receive path.
 * Zero band/channel fields request receive-mode control without retuning.
 */
struct mt7932_host_monitor {
	u8 enable;
	u8 band;
	u8 primary_channel;
	u8 secondary_channel_offset;
	u8 channel_width;
	u8 channel_s1;
	u8 channel_s2;
	u8 band_index;
	__le16 aid;
	u8 drop_fcs_error_frame;
	u8 reserved[5];
} __packed;

static_assert(sizeof(struct mt7932_host_monitor) == 16);

/* Public gen4m EVENT_RX_ADDBA/EVENT_RX_DELBA wire records. */
struct mt7932_rx_addba_event {
	u8 record_id;
	u8 dialog_token;
	__le16 ba_parameter;
	__le16 ba_timeout;
	__le16 start_sequence;
} __packed;

struct mt7932_rx_delba_event {
	u8 record_id;
	u8 tid;
	u8 reserved[2];
} __packed;

static_assert(sizeof(struct mt7932_rx_addba_event) == 8);
static_assert(sizeof(struct mt7932_rx_delba_event) == 4);

struct mt7932_command_result {
	u8 cid;
	u8 status;
	u8 reserved[2];
} __packed;

/* Public gen4m EVENT_ACTIVATE_STA_REC. */
struct mt7932_sta_activation {
	u8 peer[ETH_ALEN];
	u8 record_id;
	u8 bss_idx;
} __packed;

/* CMD 0x07 (ADD_REMOVE_KEY) and WTBL cipher IDs beyond mt76_cipher_type. */
#define MT7932_CIPHER_BIP_CMAC_256 14
#define MT7932_CIPHER_BIP_GMAC_256 17

struct mt7932_key_command {
	u8 add, tx_key, key_type, authenticator;
	u8 peer[ETH_ALEN];
	u8 bss_idx, algorithm, key_id, key_len, wlan_idx, management_protection;
	u8 key[WLAN_MAX_KEY_LEN];
	u8 reserved[16];
} __packed;

struct mt7932_default_key_id {
	u8 bss_idx;
	u8 key_id;
	u8 unicast;
	u8 multicast;
} __packed;

static_assert(sizeof(struct mt7932_key_command) == 64);
static_assert(offsetof(struct mt7932_key_command, key) == 16);
static_assert(sizeof(struct mt7932_default_key_id) == 4);

/* Public EVENT_ADD_KEY_DONE_INFO. The completion is unsolicited (seq0). */
struct mt7932_pairwise_key_done {
	u8 bss_idx, reserved;
	u8 peer[ETH_ALEN];
} __packed;

static_assert(sizeof(struct mt7932_pairwise_key_done) == 8);

struct mt7932_register_result {
	__le32 address;
	__le32 value;
} __packed;

/* Input header produced by mt76_connac_mcu_set_channel_domain. */
struct mt7932_channel_domain_input {
	u8 alpha2[4];
	u8 bw_2g;
	u8 bw_5g;
	u8 bw_6g;
	u8 reserved;
	u8 n_2ch;
	u8 n_5ch;
	u8 n_6ch;
	u8 reserved2;
} __packed;

/* Native CMD 0x0F (SET_DOMAIN_INFO) header.
 * Bytes 4..6 encode per-band bandwidth policy (0 = 20/40+ MHz allowed,
 * 1 = 20 MHz only). Byte 7 BIT(0) is FCC-only, BIT(3) marks 6 GHz presence,
 * and bits [7:4] carry the DFS region code. Byte 11 is 0x0f for FCC domains.
 */
struct mt7932_channel_domain {
	u8 alpha2[4];
	u8 bw_2g;
	u8 bw_5g;
	u8 bw_6g;
	u8 flags;
	u8 n_2ch;
	u8 n_5ch;
	u8 n_6ch;
	u8 fcc_policy;
} __packed;

struct mt7932_domain_channel {
	__le16 number;
	__le16 reserved;
	__le32 flags;
} __packed;

#define MT7932_DOMAIN_FCC BIT(0)
#define MT7932_DOMAIN_HAS_6GHZ BIT(3)
#define MT7932_DOMAIN_DFS_REGION GENMASK(7, 4)

#define MT7932_CHANNEL_DFS BIT(3)
#define MT7932_CHANNEL_NO_HT40PLUS BIT(4)
#define MT7932_CHANNEL_NO_HT40MINUS BIT(5)
#define MT7932_CHANNEL_NO_40MHZ \
	(MT7932_CHANNEL_NO_HT40PLUS | MT7932_CHANNEL_NO_HT40MINUS)
#define MT7932_CHANNEL_NO_80MHZ BIT(7)
#define MT7932_CHANNEL_NO_160MHZ BIT(8)

enum mt7932_mlme_event_type {
	MT7932_MLME_ASSOCIATED = 0x40,
	MT7932_MLME_AUTHORIZED = 0x41,
	MT7932_MLME_DISCONNECTED = 0x44,
	MT7932_MLME_CONNECTING = 0x4d,
};

struct mt7932_mlme_event {
	__le32 unknown_0; /* Only the observed zero-valued envelope is handled. */
	__le32 type;
	__le32 len;
	u8 data[];
} __packed;

struct mt7932_mlme_connecting {
	u8 unknown_0[4];
	u8 bssid[ETH_ALEN];
	u8 center_channel;
	u8 unknown_11;
	u8 band;
	u8 unknown_13[11];
} __packed;

struct mt7932_mlme_associated {
	__le32 status;
	u8 unknown_4;
	u8 bssid[ETH_ALEN];
	u8 unknown_11[10];
	u8 peer_wcid;
} __packed;

#define MT7932_ASSOC_RESPONSE_IE_MAX 512

struct mt7932_assoc_response_body {
	__le16 capability;
	__le16 status;
	__le16 aid;
	u8 ies[MT7932_ASSOC_RESPONSE_IE_MAX];
} __packed;

struct mt7932_mlme_associated_report {
	struct mt7932_mlme_associated associated;
	u8 unknown_22[34];
	__le32 response_len;
	struct mt7932_assoc_response_body response;
	u8 unknown_578[762];
} __packed;

struct mt7932_mlme_authorized {
	__le32 status;
	u8 bssid[ETH_ALEN];
	u8 unknown_10[10];
} __packed;

static_assert(sizeof(struct mt7932_activate_bss) == 12);
static_assert(sizeof(struct mt7932_basic_config) == 24);
static_assert(sizeof(struct mt7932_power_channel) == 122);
static_assert(sizeof(struct mt7932_probe_privacy) == 60);
static_assert(offsetof(struct mt7932_probe_privacy, bitmap) == 7);
static_assert(offsetof(struct mt7932_basic_config, unknown_extension) == 12);
static_assert(offsetof(struct mt7932_basic_config, rx_max_mpdu_len) == 0x14);
static_assert(sizeof(struct mt7932_ais_mac) == 8);
static_assert(sizeof(struct mt7932_rlm) == 22);
static_assert(offsetof(struct mt7932_rlm, short_slot_time) == 14);
static_assert(sizeof(struct mt7932_mlme_event) == 12);
static_assert(sizeof(struct mt7932_mlme_connecting) == 24);
static_assert(offsetof(struct mt7932_mlme_connecting, band) == 12);
static_assert(sizeof(struct mt7932_mlme_associated) == 22);
static_assert(offsetof(struct mt7932_mlme_associated, peer_wcid) == 21);
static_assert(sizeof(struct mt7932_mlme_authorized) == 20);
static_assert(sizeof(struct mt7932_assoc_response_body) == 518);
static_assert(sizeof(struct mt7932_mlme_associated_report) == 1340);
static_assert(offsetof(struct mt7932_mlme_associated_report, response_len) ==
	      56);
static_assert(offsetof(struct mt7932_mlme_associated_report, response) == 60);
static_assert(MT7932_BOOT_HEADER_SIZE == 32);
static_assert(sizeof(struct mt76_connac2_mcu_rxd) == 36);
static_assert(offsetof(struct mt76_connac2_mcu_rxd, eid) == 28);
static_assert(sizeof(struct mt7932_command_result) == 4);
static_assert(sizeof(struct mt7932_sta_activation) == 8);
static_assert(offsetof(struct mt7932_sta_activation, record_id) == 6);
static_assert(sizeof(struct mt7932_register_result) == 8);
static_assert(sizeof(struct mt7932_channel_domain_input) == 12);
static_assert(sizeof(struct mt7932_channel_domain) == 12);
static_assert(sizeof(struct mt7932_domain_channel) == 8);
static_assert(sizeof(struct mt7932_cal_file_header) == 20);
static_assert(sizeof(struct mt7932_hif_request) == 36);
static_assert(offsetof(struct mt7932_hif_request, wakeup_type) == 4);
static_assert(offsetof(struct mt7932_hif_request, reserved) == 20);
static_assert(sizeof(struct mt7932_hif_event) == 36);
static_assert(offsetof(struct mt7932_hif_event, reserved) == 4);
static_assert(sizeof(struct mt7932_cal_file_record) == 8);
static_assert(sizeof(struct mt7932_cal_ext_fragment) == 4);
static_assert(sizeof(struct mt7932_cal_profile_query) == 20);
static_assert(sizeof(struct mt7932_cal_profile_reply) == 20);
static_assert(offsetof(struct mt7932_cal_profile_reply, cid) == 12);

struct mt792x_dev;
int mt7932_mcu_hif_ctrl(struct mt792x_dev *dev, enum mt7932_hif_action action);

struct mt7932_mcu_tx_done_event {
	u8 pid;
	u8 status;
	__le16 seq;

	u8 wlan_idx;
	u8 tx_cnt;
	__le16 tx_rate;

	u8 flag;
	u8 tid;
	u8 rsp_rate;
	u8 mcs;

	u8 bw;
	u8 tx_pwr;
	u8 reason;
	u8 rsv0[1];

	__le32 delay;
	__le32 timestamp;
	__le32 applied_flag;
	u8 txs[28];

	u8 rsv1[32];
} __packed;

/* ext event table */
enum {
	MCU_EXT_EVENT_RATE_REPORT = 0x87,
};

struct mt7932_mcu_eeprom_info {
	__le32 addr;
	__le32 valid;
	u8 data[MT7932_EEPROM_BLOCK_SIZE];
} __packed;

#endif
