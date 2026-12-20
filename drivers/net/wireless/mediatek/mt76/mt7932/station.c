// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* MT7932 station support through mt76 and mac80211. */
#include <linux/completion.h>
#include <linux/etherdevice.h>
#include <linux/fips.h>
#include <linux/module.h>
#include <linux/slab.h>
#include <linux/unaligned.h>
#include "mt7932.h"
#include "calibration.h"
#include "eeprom.h"
#include "mcu.h"
#include "station.h"

#define MT7932_GEOMETRY_PRIMARY GENMASK(7, 0)
#define MT7932_GEOMETRY_WIDTH GENMASK(15, 8)
#define MT7932_GEOMETRY_CENTER GENMASK(31, 16)

#define MT7932_D7_QUEUE_LEN 16

struct mt7932_d7_req {
	u32 dbdc_en;
	u32 band;
	u32 channel;
};

struct mt7932_host {
	struct mt792x_dev *dev;
	struct work_struct calibration;
	struct work_struct precal_work;
	struct completion calibrated;
	struct completion key_done;
	unsigned int key_epoch;
	u8 key_bss, key_peer[ETH_ALEN];
	bool key_pending;
	int key_result;
	/* Scan request and its vif are owned by mac80211 until completion.
	 * Only read or update them with the wiphy mutex held.
	 */
	struct ieee80211_vif *scan_vif;
	/* Epoch/readiness, regulatory snapshot and RX-to-wiphy scan handoff. */
	spinlock_t lock;
	struct mt7932_d7_req d7_queue[MT7932_D7_QUEUE_LEN];
	u8 d7_head, d7_tail;
	unsigned int epoch;
	u8 roc_token, roc_channel;
	u8 roc_band, roc_sco, roc_width, roc_s1, roc_s2, roc_type;
	u32 calibrated_geometry;
	u32 roc_duration;
	bool removing, failed, ready;
	u8 loaded_firmware;
	u16 authorized_aid;
	bool raw_mode_deferred;
	u8 alpha2[2];
	enum nl80211_dfs_regions region;
	enum environment_cap environment;
	int result;
};

void mt7932_host_firmware_loaded(struct mt792x_dev *dev,
				 enum mt7932_host_image image)
{
	if (mt7932_priv(dev)->host_auth)
		mt7932_priv(dev)->host_auth->loaded_firmware |= BIT(image);
}

bool mt7932_host_patch_known(struct mt792x_dev *dev)
{
	return mt7932_priv(dev)->host_auth &&
	       (mt7932_priv(dev)->host_auth->loaded_firmware &
		BIT(MT7932_HOST_PATCH));
}

int mt7932_host_prepare(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	if (!mt7932_priv(dev)->factory)
		return -ENODATA;
	if (!is_valid_ether_addr(dev->mphy.macaddr) ||
	    host->loaded_firmware !=
		    (BIT(MT7932_HOST_PATCH) | BIT(MT7932_HOST_WM)))
		return -EKEYREJECTED;

	return 0;
}

static u8 mt7932_host_fw_band(const struct ieee80211_channel *chan)
{
	switch (chan->band) {
	case NL80211_BAND_2GHZ:
		return MT7932_BAND_2GHZ;
	case NL80211_BAND_5GHZ:
		return MT7932_BAND_5GHZ;
	case NL80211_BAND_6GHZ:
		return MT7932_BAND_6GHZ;
	default:
		return MT7932_BAND_UNSPECIFIED;
	}
}

bool mt7932_host_channel(const struct cfg80211_chan_def *ch)
{
	if (!ch->chan || !mt7932_factory_band_channel(ch->chan) ||
	    !mt7932_factory_operating_supported(ch))
		return false;
	return ch->width == NL80211_CHAN_WIDTH_20_NOHT ||
	       ch->width == NL80211_CHAN_WIDTH_20 ||
	       ch->width == NL80211_CHAN_WIDTH_40 ||
	       ch->width == NL80211_CHAN_WIDTH_80 ||
	       ch->width == NL80211_CHAN_WIDTH_160;
}

static int mt7932_host_build_fc0(const struct cfg80211_chan_def *ch,
				 struct mt7932_host_monitor *request)
{
	u8 primary;

	if (!mt7932_host_channel(ch))
		return -EINVAL;
	primary = ieee80211_frequency_to_channel(ch->chan->center_freq);
	*request = (struct mt7932_host_monitor){
		.enable = 0,
		.band = mt7932_host_fw_band(ch->chan),
		.primary_channel = primary,
		.channel_s1 = ieee80211_frequency_to_channel(ch->center_freq1),
	};
	/* SET_MONITOR uses VHT channel widths, not CMD_CBW_*: 20/40
	 * share zero, followed by 80, 160 and 80+80 MHz.
	 */
	switch (ch->width) {
	case NL80211_CHAN_WIDTH_160:
		request->channel_width = IEEE80211_VHT_CHANWIDTH_160MHZ;
		break;
	case NL80211_CHAN_WIDTH_80:
		request->channel_width = IEEE80211_VHT_CHANWIDTH_80MHZ;
		break;
	default:
		request->channel_width = IEEE80211_VHT_CHANWIDTH_USE_HT;
		break;
	}
	/* Populate primary-40 MHz SCO on 40, 80, and 160 MHz channels so
	 * CMD 0xFC matches CMD 0x19 (SET_RLM) and CMD 0x1C (CH_PRIVILEGE).
	 */
	if (ch->width != NL80211_CHAN_WIDTH_20 &&
	    ch->width != NL80211_CHAN_WIDTH_20_NOHT) {
		int center = cfg80211_chandef_primary(ch, NL80211_CHAN_WIDTH_40,
						      NULL);

		if (center < 0)
			return -EINVAL;
		request->secondary_channel_offset =
			center > ch->chan->center_freq ?
				IEEE80211_HT_PARAM_CHA_SEC_ABOVE :
				IEEE80211_HT_PARAM_CHA_SEC_BELOW;
	}
	return 0;
}

static u32 mt7932_host_geometry(const struct cfg80211_chan_def *ch)
{
	const struct ieee80211_channel *chan = READ_ONCE(ch->chan);
	enum nl80211_chan_width width = READ_ONCE(ch->width);

	if (!chan)
		return 0;
	if (width == NL80211_CHAN_WIDTH_20_NOHT)
		width = NL80211_CHAN_WIDTH_20;

	return FIELD_PREP(MT7932_GEOMETRY_PRIMARY, chan->hw_value) |
	       FIELD_PREP(MT7932_GEOMETRY_WIDTH, width) |
	       FIELD_PREP(MT7932_GEOMETRY_CENTER, READ_ONCE(ch->center_freq1));
}

static u8 mt7932_host_calibrated_primary(const struct mt7932_host *host)
{
	return FIELD_GET(MT7932_GEOMETRY_PRIMARY,
			 READ_ONCE(host->calibrated_geometry));
}

bool mt7932_host_ready(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	/* Pair with ready publication after channel/calibration programming. */
	return host && smp_load_acquire(&host->ready) &&
	       READ_ONCE(host->calibrated_geometry) ==
		       mt7932_host_geometry(&dev->mphy.chandef) &&
	       !READ_ONCE(host->failed) && !READ_ONCE(host->removing) &&
	       !dev->fw_assert && !test_bit(MT76_RESET, &dev->mphy.state) &&
	       !mt7932_cal_ack_error(dev);
}

void mt7932_host_update_ps(struct mt792x_dev *dev, struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (void *)vif->drv_priv;
	struct {
		u8 bss_idx;
		u8 mode;
		u8 reserved[2];
	} req = {
		.bss_idx = mvif->bss_conf.mt76.idx,
		.mode = !!(mt76_hw(dev)->conf.flags & IEEE80211_CONF_PS) ? 2 : 0,
	};
	int ret;

	if (!vif->cfg.assoc || !mt7932_host_ready(dev))
		return;

	lockdep_assert_held(&dev->mt76.mutex);
	/* mac80211 temporarily disables hardware PS while off channel even
	 * when vif->cfg.ps (the user's policy) remains enabled.
	 */
	ret = mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(SET_PS_PROFILE), &req,
				sizeof(req), false);
	if (ret)
		dev_warn(dev->mt76.dev,
			 "station power-save update failed: %d\n", ret);
}

void mt7932_host_roc_request(struct mt792x_dev *dev,
			     const struct mt7932_host_channel_request *request)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	if (!host)
		return;
	spin_lock_bh(&host->lock);
	host->roc_token = request->token;
	host->roc_channel = request->primary_channel;
	host->roc_band = request->band;
	host->roc_sco = request->secondary_channel_offset;
	host->roc_width = request->channel_width;
	host->roc_s1 = request->channel_s1;
	host->roc_s2 = request->channel_s2;
	host->roc_type = request->request_type;
	host->roc_duration = le32_to_cpu(request->duration_ms);
	spin_unlock_bh(&host->lock);
}

/* Keep the grant safety condition: geometry mismatch is not a grant to us. */
bool mt7932_host_grant_allowed(struct mt792x_dev *dev, const u8 *data,
			       size_t size)
{
	const struct mt7932_host_channel_grant *grant = (const void *)data;
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	u32 duration, requested;
	u8 token, channel, band, sco, width, s1, s2, type;

	static_assert(sizeof(*grant) == 24);
	static_assert(offsetof(struct mt7932_host_channel_grant, duration_ms) ==
		      12);
	if (size < sizeof(*grant) || !mt7932_host_ready(dev))
		return false;
	spin_lock_bh(&host->lock);
	requested = host->roc_duration;
	token = host->roc_token;
	channel = host->roc_channel;
	band = host->roc_band;
	sco = host->roc_sco;
	width = host->roc_width;
	s1 = host->roc_s1;
	s2 = host->roc_s2;
	type = host->roc_type;
	spin_unlock_bh(&host->lock);
	duration = le32_to_cpu(grant->duration_ms);
	return test_bit(MT76_STATE_ROC, &dev->mphy.state) &&
	       grant->bss_index == MT7932_HOST_BSS && grant->token == token &&
	       grant->token == READ_ONCE(dev->phy.roc_token_id) &&
	       !grant->status &&
	       channel == mt7932_host_calibrated_primary(host) &&
	       grant->primary_channel == channel &&
	       grant->secondary_channel_offset == sco &&
	       dev->mphy.chandef.chan && grant->band == band &&
	       band == mt7932_host_fw_band(dev->mphy.chandef.chan) &&
	       grant->channel_width == width &&
	       (grant->channel_s1 == s1 ||
		(!width && !sco && !grant->channel_s1 && s1 == channel)) &&
	       grant->channel_s2 == s2 && type < MT7932_ROC_REQ_NUM &&
	       grant->request_type == type &&
	       grant->dbdc_band == MT7932_HOST_DBDC_BAND && duration &&
	       duration <= requested;
}

static void mt7932_host_key_cancel_locked(struct mt7932_host *host)
{
	lockdep_assert_held(&host->lock);
	if (!host->key_pending)
		return;
	host->key_pending = false;
	host->key_result = -ESHUTDOWN;
	complete_all(&host->key_done);
}

void mt7932_host_invalidate(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	if (host) {
		spin_lock_bh(&host->lock);
		WRITE_ONCE(host->ready, false);
		WRITE_ONCE(host->authorized_aid, 0);
		WRITE_ONCE(host->raw_mode_deferred, false);
		mt7932_host_key_cancel_locked(host);
		host->d7_head = 0;
		host->d7_tail = 0;
		host->roc_duration = 0;
		host->epoch++;
		spin_unlock_bh(&host->lock);
	}
}

void mt7932_host_reset_prepare(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	unsigned int i;

	/* MT76_RESET and stopped queues cover the complete firmware reload.
	 * Retire old transactions before clearing a failure from that firmware.
	 * A failure during the reload still prevents host_start from succeeding.
	 */
	mt7932_host_invalidate(dev);
	spin_lock_bh(&host->lock);
	if (!host->removing)
		WRITE_ONCE(host->failed, false);
	spin_unlock_bh(&host->lock);

	/* Firmware has lost its keys. Keep software WCID ownership for the
	 * shared disconnect/reconnect path, but reject hardware-key TX until
	 * mac80211 installs a key in the new firmware instance.
	 */
	rcu_read_lock();
	for (i = 0; i < MT7932_HOST_PEER_LIMIT; i++) {
		struct mt76_wcid *wcid = rcu_dereference(dev->mt76.wcid[i]);

		if (wcid)
			WRITE_ONCE(wcid->hw_key_idx, -1);
	}
	rcu_read_unlock();
}

void mt7932_host_fail(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	if (!host)
		return;

	spin_lock_bh(&host->lock);
	if (!host->removing) {
		if (!host->failed)
			dev_err(dev->mt76.dev, "MT7932 host failed (%ps)\n",
				__builtin_return_address(0));
		WRITE_ONCE(host->failed, true);
		WRITE_ONCE(host->ready, false);
		WRITE_ONCE(host->authorized_aid, 0);
		mt7932_host_key_cancel_locked(host);
		host->roc_duration = 0;
		ieee80211_stop_queues(mt76_hw(dev));
	}
	spin_unlock_bh(&host->lock);
}

static int mt7932_host_activate(struct mt792x_dev *dev, bool active)
{
	struct mt7932_activate_bss activate = {
		.bss_idx = MT7932_HOST_BSS,
		.active = active,
		.network_type = MT7932_HOST_NETWORK_TYPE,
		.omac_idx = MT7932_HOST_BSS,
		.bmc_wcid = MT7932_NO_WCID,
		.unknown_11 = 1,
	};

	int ret;

	ether_addr_copy(activate.mac, dev->mphy.macaddr);
	ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_ACTIVATE_BSS, &activate,
				sizeof(activate), false);

	return ret;
}

bool mt7932_host_calibration_pending(struct mt792x_dev *dev, unsigned int epoch)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	return epoch == READ_ONCE(host->epoch) && !READ_ONCE(host->failed) &&
	       !READ_ONCE(host->removing);
}

#define MT7932_MDP_BNRCFR0 MT_MDP(0x090)
#define MT7932_PSE_FL_Q_EMPTY (MT_PSE_BASE + 0x0b0)
#define MT7932_PSE_Q_MDP_RX_EMPTY BIT(18)

static void mt7932_host_drain_tx(struct mt792x_dev *dev, unsigned long timeout);

#define MT7932_RFCR_SCAN_CLEAR \
	(MT_WF_RFCR_DROP_A3_MAC | MT_WF_RFCR_DROP_A3_BSSID | \
	 MT_WF_RFCR_DROP_A2_BSSID | MT_WF_RFCR_DROP_OTHER_BEACON | \
	 MT_WF_RFCR_DROP_OTHER_BSS | MT_WF_RFCR_DROP_OTHER_TIM)

static int mt7932_host_reg_read(struct mt792x_dev *dev, u32 addr)
{
	struct {
		__le32 address;
		__le32 value;
	} req = { .address = cpu_to_le32(addr) };

	return mt76_mcu_send_msg(&dev->mt76, MCU_CE_QUERY(REG_READ), &req,
				 sizeof(req), true);
}

static int mt7932_host_reg_write(struct mt792x_dev *dev, u32 addr, u32 val)
{
	struct {
		__le32 address;
		__le32 value;
	} req = {
		.address = cpu_to_le32(addr),
		.value = cpu_to_le32(val),
	};

	return mt76_mcu_send_msg(&dev->mt76, MCU_CE_CMD(REG_WRITE), &req,
				 sizeof(req), false);
}

static int mt7932_host_set_scan_rxfilter(struct mt792x_dev *dev)
{
	int ret, value;

	value = mt7932_host_reg_read(dev, MT_WF_RFCR(0));
	if (value < 0)
		return value;
	ret = mt7932_host_reg_write(dev, MT_WF_RFCR(0),
				    value & ~MT7932_RFCR_SCAN_CLEAR);
	if (ret)
		return ret;
	/* Route off-channel beacons and probe responses to HIF instead of WM. */
	ret = mt7932_host_reg_write(dev, MT7932_MDP_BNRCFR0, 0);
	if (ret)
		return ret;
	value = mt7932_host_reg_read(dev, MT_WF_RFCR(0));
	return value < 0 ? value : 0;
}

/* Queue the format update behind firmware channel/monitor programming.
 * A host MMIO write can be overwritten while those commands are pending.
 */
static int
mt7932_host_set_monitor(struct mt792x_dev *dev,
			const struct mt7932_host_monitor *monitor)
{
	int ret, value;

	ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_SET_MONITOR, monitor,
				sizeof(*monitor), false);
	if (ret)
		return ret;

	/* SET_MONITOR has no completion event. A register query on the same
	 * command queue waits for the preceding programming to finish.
	 */
	value = mt7932_host_reg_read(dev, MT_MDP_DCR0);
	if (value < 0)
		return value;
	if ((value & (MT_MDP_DCR0_RX_HDR_TRANS_EN |
		      MT_MDP_DCR0_DAMSDU_EN)) == MT_MDP_DCR0_DAMSDU_EN)
		return 0;

	value &= ~MT_MDP_DCR0_RX_HDR_TRANS_EN;
	value |= MT_MDP_DCR0_DAMSDU_EN;
	ret = mt7932_host_reg_write(dev, MT_MDP_DCR0, value);
	if (ret)
		return ret;

	/* Finish before TX resumes or the AP is told to release buffered data. */
	value = mt7932_host_reg_read(dev, MT_MDP_DCR0);
	if (value < 0)
		return value;
	return (value & (MT_MDP_DCR0_RX_HDR_TRANS_EN |
			 MT_MDP_DCR0_DAMSDU_EN)) == MT_MDP_DCR0_DAMSDU_EN ?
		0 : -EIO;
}

static void mt7932_host_wait_mdp_idle(struct mt792x_dev *dev)
{
	int i;

	for (i = 0; i < 25; i++) {
		u32 pse = (u32)mt7932_host_reg_read(dev, MT7932_PSE_FL_Q_EMPTY);

		if (pse & MT7932_PSE_Q_MDP_RX_EMPTY)
			return;
		usleep_range(200, 400);
	}
}

/* Keep the current channel when changing receive mode. Never toggle raw
 * monitor mode (enable=1) while associated or while still tuned to a busy
 * departing AP: firmware clears MT_MDP_DCR0_DAMSDU_EN inside
 * SET_MONITOR(enable=1), which deadlocks MDP_RXQ (PSE bit 18) if an A-MSDU
 * is in flight.
 */
static int mt7932_host_receive_mode(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	u16 aid = READ_ONCE(host->authorized_aid);
	struct mt7932_host_monitor receive = {
		.enable = !aid,
		.aid = cpu_to_le16(aid),
		.band = MT7932_BAND_UNSPECIFIED,
	};
	int ret;

	if (!aid)
		mt7932_host_wait_mdp_idle(dev);
	ret = mt7932_host_set_monitor(dev, &receive);
	if (!ret && !aid)
		WRITE_ONCE(host->raw_mode_deferred, false);
	return ret;
}

void mt7932_host_prepare_auth(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	lockdep_assert_held(&dev->mt76.mutex);
	if (!READ_ONCE(host->raw_mode_deferred) ||
	    READ_ONCE(host->authorized_aid))
		return;
	if (mt7932_host_receive_mode(dev))
		mt7932_host_fail(dev);
}

int mt7932_host_set_authorized(struct mt792x_dev *dev, u16 aid)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	int ret;

	lockdep_assert_held(&dev->mt76.mutex);
	if (aid > IEEE80211_MAX_AID)
		return -EINVAL;
	if (READ_ONCE(host->authorized_aid) == aid)
		return 0;

	WRITE_ONCE(host->authorized_aid, aid);
	if (!aid) {
		/* Wait for deauth TX to drain and defer SET_MONITOR(enable=1)
		 * until after retuning off the departing AP's channel (or
		 * starting the next auth after peer teardown).
		 */
		mt7932_host_drain_tx(dev, HZ / 5);
		WRITE_ONCE(host->raw_mode_deferred, true);
		ret = mt7932_host_set_scan_rxfilter(dev);
	} else {
		WRITE_ONCE(host->raw_mode_deferred, false);
		ret = mt7932_host_receive_mode(dev);
	}
	if (ret)
		mt7932_host_fail(dev);

	return ret;
}

static int
mt7932_host_program_channel(struct mt792x_dev *dev,
			    const struct mt7932_host_monitor *monitor,
			    unsigned int epoch)
{
	int ret;

	lockdep_assert_held(&dev->mt76.mutex);

	ret = mt7932_factory_apply_operating(dev, &dev->mphy.chandef, epoch);
	if (ret)
		return ret;
	if (!mt7932_host_calibration_pending(dev, epoch))
		return -ESHUTDOWN;
	ret = mt7932_host_set_monitor(dev, monitor);
	if (ret)
		return ret;
	ret = mt7932_mcu_set_rxfilter(dev, 0, 0, 0);
	if (ret)
		return ret;
	/* Restore the authorized receive mode without retuning again.
	 * Off-channel hops while associated stay in authorized mode and open
	 * only the RMAC beacon/probe-response filter after SET_RLM.
	 */
	if (!(dev->mphy.offchannel &&
	      READ_ONCE(mt7932_priv(dev)->host_auth->authorized_aid))) {
		ret = mt7932_host_receive_mode(dev);
		if (ret)
			return ret;
	}

	return mt7932_cal_ack_error(dev);
}

static void mt7932_host_calibration(struct work_struct *work)
{
	struct mt7932_host *host =
		container_of(work, struct mt7932_host, calibration);
	struct mt792x_dev *dev = host->dev;
	struct mt7932_host_monitor monitor;
	unsigned int epoch = READ_ONCE(host->epoch);
	bool wake_ref = false;
	int ret = -ESHUTDOWN;

	/* NOT dev->mt76.wq: pm.wake_work may need that ordered executor.
	 * The caller holds no dev/mcu mutex while waiting. This worker never
	 * acquires wiphy; it retains explicit PM ownership around RF commands.
	 */
	if (READ_ONCE(host->removing) || READ_ONCE(host->failed) ||
	    !mt7932_priv(dev)->factory)
		goto done;
	ret = mt76_connac_pm_wake(&dev->mphy, &dev->pm);
	if (ret)
		goto done;
	wake_ref = mt76_connac_pm_ref(&dev->mphy, &dev->pm);
	if (!wake_ref) {
		ret = -EAGAIN;
		goto done;
	}
	mutex_lock(&dev->mt76.mutex);
	if (epoch != READ_ONCE(host->epoch) || READ_ONCE(host->removing) ||
	    READ_ONCE(host->failed) || test_bit(MT76_RESET, &dev->mphy.state)) {
		ret = -ESHUTDOWN;
		goto unlock;
	}
	ret = mt7932_host_build_fc0(&dev->mphy.chandef, &monitor);
	if (ret)
		goto unlock;
	spin_lock_bh(&host->lock);
	memcpy(dev->mt76.alpha2, host->alpha2, 2);
	dev->mt76.alpha2[2] = 0;
	dev->mt76.region = host->region;
	dev->country_ie_env = host->environment;
	spin_unlock_bh(&host->lock);
	ret = mt7932_mcu_start(&dev->phy);
	if (ret)
		goto unlock;
	/* Domain and conservative SAR/rate limits are sent before any auth TX. */
	ret = mt7932_set_tx_sar_pwr(mt76_hw(dev), NULL);
	if (ret)
		goto unlock;
	/* Keep the qualified pre-RF inactive reset command. The BMC-owned BSS
	 * is activated later by mac80211 add_interface, after calibration.
	 */
	ret = mt7932_host_activate(dev, false);
	if (!ret)
		ret = mt7932_host_program_channel(dev, &monitor, epoch);
	spin_lock_bh(&host->lock);
	if (!ret && mt7932_host_calibration_pending(dev, epoch)) {
		WRITE_ONCE(host->calibrated_geometry,
			   mt7932_host_geometry(&dev->mphy.chandef));
		/* Publish programmed channel/calibration state before allowing TX. */
		smp_store_release(&host->ready, true);
	} else if (!ret) {
		ret = -ESHUTDOWN;
	}
	spin_unlock_bh(&host->lock);
unlock:
	mutex_unlock(&dev->mt76.mutex);
done:
	if (wake_ref)
		mt76_connac_pm_unref(&dev->mphy, &dev->pm);
	host->result = ret;
	if (!ret)
		ieee80211_queue_delayed_work(mt76_hw(dev), &dev->mphy.mac_work,
					     MT792x_WATCHDOG_TIME);
	complete(&host->calibrated);
}

int mt7932_host_start(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	if (READ_ONCE(host->failed) || READ_ONCE(host->removing))
		return -ESHUTDOWN;
	mt7932_host_invalidate(dev);
	reinit_completion(&host->calibrated);
	queue_work(system_unbound_wq, &host->calibration);
	wait_for_completion(&host->calibrated);
	if (host->result)
		clear_bit(MT76_STATE_RUNNING, &dev->mphy.state);
	return host->result;
}

static void mt7932_host_drain_tx(struct mt792x_dev *dev, unsigned long timeout)
{
	/* Wait until firmware releases all in-flight PLE TX tokens (TX_FREE),
	 * not just host DMA ring descriptors, so Nullfunc(PM=1) and queued
	 * data frames finish transmitting before off-channel retuning or RF
	 * calibration runs.
	 */
	wait_event_timeout(dev->mt76.tx_wait,
			   (!mt76_has_tx_pending(&dev->mphy) &&
			    !READ_ONCE(dev->mt76.token_count)) ||
			   dev->fw_assert ||
			   test_bit(MT76_REMOVED, &dev->mphy.state),
			   timeout);
}

void mt7932_host_flush(struct ieee80211_hw *hw, struct ieee80211_vif *vif,
		       u32 queues, bool drop)
{
	mt7932_host_drain_tx(mt792x_hw_dev(hw), HZ / 2);
}

int mt7932_host_tune(struct mt792x_phy *phy)
{
	struct mt792x_dev *dev = phy->dev;
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	struct mt7932_host_monitor monitor;
	unsigned int epoch = READ_ONCE(host->epoch);
	u32 old_geometry = READ_ONCE(host->calibrated_geometry);
	u32 geometry = mt7932_host_geometry(&dev->mphy.chandef);
	/* SCANNING remains set during the final retune to the operating
	 * channel. That return needs the full operating program, not just
	 * the preload used for temporary off-channel visits.
	 */
	bool scanning = host->scan_vif && !host->scan_vif->cfg.assoc &&
			dev->mphy.offchannel &&
			test_bit(MT76_SCANNING, &dev->mphy.state);
	int ret;

	lockdep_assert_held(&dev->mt76.mutex);

	ret = mt7932_host_build_fc0(&dev->mphy.chandef, &monitor);
	if (ret)
		return ret;
	if (geometry == old_geometry && READ_ONCE(host->ready)) {
		if (scanning)
			return 0;
		ret = mt7932_mcu_set_channel(phy, MT7932_HOST_BSS);
		if (!ret)
			ret = (dev->mphy.offchannel &&
			       READ_ONCE(host->authorized_aid)) ?
			      mt7932_host_set_scan_rxfilter(dev) :
			      mt7932_host_receive_mode(dev);
		return ret;
	}

	/* Always retune off the previous channel with enable=0 so firmware
	 * never clears MT_MDP_DCR0_DAMSDU_EN while still on a busy operating
	 * channel; program_channel() then switches to raw mode if unassociated.
	 */
	if (READ_ONCE(host->ready)) {
		monitor.enable = 0;
		monitor.aid = cpu_to_le16(READ_ONCE(host->authorized_aid));
	}

	/* The shared mt76 channel setter has stopped its TX worker and
	 * published the requested chandef. Keep TX disabled until the
	 * matching factory records and firmware channel state are installed.
	 */
	spin_lock_bh(&host->lock);
	WRITE_ONCE(host->ready, false);
	spin_unlock_bh(&host->lock);

	if (!scanning)
		mt7932_host_drain_tx(dev, HZ / 5);

	/* Discovery uses the firmware's channel manager and only preloads
	 * calibration groups. Keep the established-BSS scan sequence intact:
	 * it programs the operating state before transferring its grant.
	 */
	ret = scanning ? mt7932_factory_preload_scan(dev, &dev->mphy.chandef,
						     epoch) :
			 mt7932_host_program_channel(dev, &monitor, epoch);
	if (!ret && !scanning) {
		ret = mt7932_mcu_set_channel(phy, MT7932_HOST_BSS);
		if (!ret) {
			if (dev->mphy.offchannel &&
			    READ_ONCE(host->authorized_aid)) {
				ret = mt7932_host_set_scan_rxfilter(dev);
			} else {
				ret = mt7932_host_reg_read(dev, MT_MDP_DCR0);
				if (ret >= 0)
					ret = 0;
			}
		}
	}
	spin_lock_bh(&host->lock);
	if (!ret && mt7932_host_calibration_pending(dev, epoch)) {
		WRITE_ONCE(host->calibrated_geometry, geometry);
		/* Publish programmed channel/calibration state before allowing TX. */
		smp_store_release(&host->ready, true);
	} else if (!ret) {
		ret = -ESHUTDOWN;
	}
	spin_unlock_bh(&host->lock);

	return ret;
}

static void mt7932_host_key_event(struct mt7932_host *host, struct sk_buff *skb)
{
	struct mt76_connac2_mcu_rxd rxd;
	struct mt7932_pairwise_key_done event;

	if (skb->len != sizeof(rxd) + sizeof(event) ||
	    skb_copy_bits(skb, 0, &rxd, sizeof(rxd)) ||
	    skb_copy_bits(skb, sizeof(rxd), &event, sizeof(event)) ||
	    le16_to_cpu(rxd.pkt_type_id) != MT7932_RUNTIME_PACKET_TYPE ||
	    le16_to_cpu(rxd.len) != skb->len - offsetof(typeof(rxd), len) ||
	    rxd.eid != MT7932_EVENT_ADD_PKEY_DONE || rxd.ext_eid || rxd.seq ||
	    event.reserved)
		return;
	spin_lock_bh(&host->lock);
	if (host->key_pending && host->epoch == host->key_epoch &&
	    host->ready && !host->failed && !host->removing &&
	    event.bss_idx == host->key_bss &&
	    ether_addr_equal(event.peer, host->key_peer)) {
		host->key_pending = false;
		host->key_result = 0;
		complete(&host->key_done);
	}
	spin_unlock_bh(&host->lock);
}

static void mt7932_host_precal_work(struct work_struct *work)
{
	struct mt7932_host *host =
		container_of(work, struct mt7932_host, precal_work);
	struct mt792x_dev *dev = host->dev;

	for (;;) {
		struct mt7932_d7_req req;
		unsigned int epoch;
		bool have = false, wake_ref = false;
		int ret;

		spin_lock_bh(&host->lock);
		if (!host->removing && !host->failed &&
		    host->d7_head != host->d7_tail) {
			req = host->d7_queue[host->d7_head];
			host->d7_head =
				(host->d7_head + 1) % MT7932_D7_QUEUE_LEN;
			epoch = host->epoch;
			have = true;
		}
		spin_unlock_bh(&host->lock);

		if (!have)
			break;

		if (!mt7932_priv(dev)->factory || dev->fw_assert ||
		    test_bit(MT76_RESET, &dev->mphy.state))
			continue;

		ret = mt76_connac_pm_wake(&dev->mphy, &dev->pm);
		if (ret)
			continue;
		wake_ref = mt76_connac_pm_ref(&dev->mphy, &dev->pm);
		if (!wake_ref)
			continue;

		mutex_lock(&dev->mt76.mutex);
		if (mt7932_host_calibration_pending(dev, epoch) &&
		    !dev->fw_assert &&
		    !test_bit(MT76_RESET, &dev->mphy.state)) {
			ret = mt7932_factory_handle_d7(dev, req.dbdc_en,
						       req.band, req.channel,
						       epoch);
			if (ret)
				dev_warn_ratelimited(
					dev->mt76.dev,
					"MT7932 D7 precal upload failed (band=%u ch=%u dbdc_en=%u): %d\n",
					req.band, req.channel, req.dbdc_en,
					ret);
		}
		mutex_unlock(&dev->mt76.mutex);
		mt76_connac_pm_unref(&dev->mphy, &dev->pm);
	}
}

void mt7932_host_event(struct mt792x_dev *dev, struct sk_buff *skb)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	const struct mt76_connac2_mcu_rxd *rxd = (const void *)skb->data;

	if (!host || READ_ONCE(host->removing) || skb->len < sizeof(*rxd))
		return;
	if (rxd->eid == MT7932_EVENT_ADD_PKEY_DONE) {
		mt7932_host_key_event(host, skb);
		return;
	}
	if (rxd->eid == MT7932_EVENT_PRECAL_REQUEST) {
		const struct mt7932_precal_event *ev;
		u8 next_tail;

		if (skb->len < sizeof(*rxd) + sizeof(*ev))
			return;
		ev = (const void *)(skb->data + sizeof(*rxd));
		spin_lock_bh(&host->lock);
		if (!host->removing && !host->failed) {
			next_tail = (host->d7_tail + 1) % MT7932_D7_QUEUE_LEN;
			if (next_tail != host->d7_head) {
				host->d7_queue[host->d7_tail] =
					(struct mt7932_d7_req){
						.dbdc_en =
							le32_to_cpu(ev->dbdc_en),
						.band = le32_to_cpu(ev->band),
						.channel =
							le32_to_cpu(ev->channel),
					};
				host->d7_tail = next_tail;
				queue_work(system_unbound_wq,
					   &host->precal_work);
			}
		}
		spin_unlock_bh(&host->lock);
	}
}

bool mt7932_host_mgmt_subtype(u16 subtype)
{
	switch (subtype) {
	case IEEE80211_STYPE_AUTH:
	case IEEE80211_STYPE_ACTION:
	case IEEE80211_STYPE_PROBE_REQ:
	case IEEE80211_STYPE_ASSOC_REQ:
	case IEEE80211_STYPE_REASSOC_REQ:
	case IEEE80211_STYPE_DEAUTH:
	case IEEE80211_STYPE_DISASSOC:
		return true;
	default:
		return false;
	}
}

/* HOST_FRAME_BEGIN */
static bool mt7932_host_frame(const u8 *data, size_t length)
{
	const struct ieee80211_mgmt *frame = (const void *)data;

	if (length < offsetof(struct ieee80211_hdr, addr4) ||
	    ieee80211_has_protected(frame->frame_control))
		return false;
	if (ieee80211_is_probe_req(frame->frame_control))
		return true; /* Probe requests have only the already checked header. */
	/* Authentication algorithms, transaction numbering and action policy
	 * belong to mac80211/userspace. The native raw TX path carries these
	 * frames without asking the firmware to authenticate autonomously.
	 */
	if (ieee80211_is_auth(frame->frame_control))
		return length >=
		       offsetof(struct ieee80211_mgmt, u.auth.variable);
	if (ieee80211_is_action(frame->frame_control))
		return length >= IEEE80211_MIN_ACTION_SIZE(action_code);
	if (ieee80211_is_assoc_req(frame->frame_control))
		return length >=
		       offsetof(struct ieee80211_mgmt, u.assoc_req.variable);
	if (ieee80211_is_reassoc_req(frame->frame_control))
		return length >=
		       offsetof(struct ieee80211_mgmt, u.reassoc_req.variable);
	if (ieee80211_is_disassoc(frame->frame_control))
		return length >=
		       offsetof(struct ieee80211_mgmt, u.disassoc.reason_code) +
			       sizeof(frame->u.disassoc.reason_code);
	return ieee80211_is_deauth(frame->frame_control) &&
	       length >= offsetof(struct ieee80211_mgmt, u.deauth.reason_code) +
				 sizeof(frame->u.deauth.reason_code);
}

/* HOST_FRAME_END */

static bool mt7932_host_block_ack(const struct sk_buff *skb, const u8 *bssid)
{
	const struct ieee80211_mgmt *frame = (const void *)skb->data;

	if (skb->len <
		    offsetofend(struct ieee80211_mgmt, u.action.action_code) ||
	    ieee80211_has_protected(frame->frame_control) ||
	    !ether_addr_equal(frame->bssid, bssid) ||
	    frame->u.action.category != WLAN_CATEGORY_BACK)
		return false;

	switch (frame->u.action.action_code) {
	case WLAN_ACTION_ADDBA_REQ:
		return skb->len >= IEEE80211_MIN_ACTION_SIZE(addba_req);
	case WLAN_ACTION_ADDBA_RESP:
		return skb->len >= IEEE80211_MIN_ACTION_SIZE(addba_resp);
	case WLAN_ACTION_DELBA:
		return skb->len >= IEEE80211_MIN_ACTION_SIZE(delba);
	default:
		return false;
	}
}

static int mt7932_host_data_cipher(u32 cipher, u8 keylen)
{
	switch (cipher) {
	case WLAN_CIPHER_SUITE_CCMP:
		return keylen == WLAN_KEY_LEN_CCMP ? MT_CIPHER_AES_CCMP :
						     -EINVAL;
	case WLAN_CIPHER_SUITE_CCMP_256:
		return keylen == WLAN_KEY_LEN_CCMP_256 ? MT_CIPHER_CCMP_256 :
							 -EINVAL;
	case WLAN_CIPHER_SUITE_GCMP:
		return keylen == WLAN_KEY_LEN_GCMP ? MT_CIPHER_GCMP : -EINVAL;
	case WLAN_CIPHER_SUITE_GCMP_256:
		return keylen == WLAN_KEY_LEN_GCMP_256 ? MT_CIPHER_GCMP_256 :
							 -EINVAL;
	default:
		return -EOPNOTSUPP;
	}
}

static int mt7932_host_bip_cipher(u32 cipher, u8 keylen)
{
	switch (cipher) {
	case WLAN_CIPHER_SUITE_AES_CMAC:
		return keylen == WLAN_KEY_LEN_AES_CMAC ?
			       MT_CIPHER_BIP_CMAC_128 :
			       -EINVAL;
	case WLAN_CIPHER_SUITE_BIP_CMAC_256:
		return keylen == WLAN_KEY_LEN_BIP_CMAC_256 ?
			       MT7932_CIPHER_BIP_CMAC_256 :
			       -EINVAL;
	case WLAN_CIPHER_SUITE_BIP_GMAC_256:
		return keylen == WLAN_KEY_LEN_BIP_GMAC_256 ?
			       MT7932_CIPHER_BIP_GMAC_256 :
			       -EINVAL;
	default:
		return -EOPNOTSUPP;
	}
}

static bool mt7932_host_hw_key_valid(const struct ieee80211_key_conf *key,
				     const struct mt76_wcid *wcid)
{
	return mt7932_host_data_cipher(key->cipher, key->keylen) >= 0 &&
	       (key->flags & IEEE80211_KEY_FLAG_PAIRWISE) &&
	       key->keyidx == READ_ONCE(wcid->hw_key_idx);
}

/* Station data uses mac80211's normal queues and supplied peer WCID. It
 * does not depend on a temporary JOIN grant after association.
 * cfg80211/mac80211 owns managed-station regulatory admission. NO_IR and
 * RADAR do not prohibit a station from following an established AP. Keep
 * disabled channels blocked and the firmware's regulatory/power limits intact.
 */
bool mt7932_host_data_allowed(struct mt792x_dev *dev, struct sk_buff *skb,
			      struct mt76_wcid *wcid)
{
	struct ieee80211_tx_info *info = IEEE80211_SKB_CB(skb);
	struct ieee80211_vif *vif = info->control.vif;
	struct ieee80211_hdr *hdr = (void *)skb->data;

	if (!mt7932_host_ready(dev) || !vif || !wcid || !wcid->sta ||
	    wcid->idx >= MT7932_HOST_PEER_LIMIT ||
	    wcid->idx == MT7932_BMC_WCID ||
	    vif->type != NL80211_IFTYPE_STATION || !READ_ONCE(vif->cfg.assoc) ||
	    !vif->bss_conf.bssid ||
	    info->flags & (IEEE80211_TX_CTL_INJECTED |
			   IEEE80211_TX_CTL_HW_80211_ENCAP) ||
	    skb->len < offsetof(struct ieee80211_hdr, addr3) ||
	    !ether_addr_equal(hdr->addr2, vif->addr) ||
	    !ether_addr_equal(hdr->addr1, vif->bss_conf.bssid) ||
	    !mt7932_host_channel(&dev->mphy.chandef) ||
	    dev->mphy.chandef.chan->flags & IEEE80211_CHAN_DISABLED)
		return false;
	/* mac80211 emits BAR control frames for aggregation recovery. They
	 * have RA/TA and a short control body, not a 24-byte data header.
	 */
	if (ieee80211_is_back_req(hdr->frame_control))
		return !info->control.hw_key &&
		       !ieee80211_has_protected(hdr->frame_control) &&
		       !ieee80211_has_tods(hdr->frame_control) &&
		       !ieee80211_has_fromds(hdr->frame_control) &&
		       skb->len >= sizeof(struct ieee80211_bar);
	if (skb->len < offsetof(struct ieee80211_hdr, addr4))
		return false;
	if (ieee80211_has_protected(hdr->frame_control) &&
	    ieee80211_is_robust_mgmt_frame(skb)) {
		if (!ether_addr_equal(hdr->addr3, vif->bss_conf.bssid))
			return false;
		if (info->control.hw_key)
			return mt7932_host_hw_key_valid(info->control.hw_key,
							wcid) &&
			       skb->len >= ieee80211_hdrlen(hdr->frame_control) + 2;
		return skb->len >= ieee80211_hdrlen(hdr->frame_control) +
					   IEEE80211_CCMP_HDR_LEN +
					   IEEE80211_CCMP_MIC_LEN + 2;
	}
	if (ieee80211_is_action(hdr->frame_control))
		return !info->control.hw_key &&
		       mt7932_host_block_ack(skb, vif->bss_conf.bssid);
	/* mac80211 uses nullfunc frames to buffer traffic at the AP while
	 * scanning off-channel and to release it after returning home.
	 */
	if (ieee80211_is_nullfunc(hdr->frame_control) ||
	    ieee80211_is_qos_nullfunc(hdr->frame_control))
		return !info->control.hw_key &&
		       !ieee80211_has_protected(hdr->frame_control) &&
		       ieee80211_has_tods(hdr->frame_control) &&
		       !ieee80211_has_fromds(hdr->frame_control) &&
		       skb->len == ieee80211_hdrlen(hdr->frame_control);
	if (!ieee80211_is_data_present(hdr->frame_control) ||
	    !ieee80211_has_tods(hdr->frame_control) ||
	    ieee80211_has_fromds(hdr->frame_control) ||
	    skb->len <= ieee80211_hdrlen(hdr->frame_control))
		return false;

	/* mac80211 publishes a hardware key only after the synchronous callback
	 * succeeds. The WCID slot is committed only after the validated reply.
	 */
	if (info->control.hw_key &&
	    !mt7932_host_hw_key_valid(info->control.hw_key, wcid))
		return false;

	/* Software CCMP/GCMP includes IV/PN and MIC bytes in this skb. A verified
	 * hardware PTK inserts those bytes in the radio instead.
	 */
	if (!info->control.hw_key &&
	    ieee80211_has_protected(hdr->frame_control) &&
	    skb->len < ieee80211_hdrlen(hdr->frame_control) +
			       IEEE80211_CCMP_HDR_LEN + IEEE80211_CCMP_MIC_LEN)
		return false;

	return true;
}

bool mt7932_host_tx_allowed(struct mt792x_dev *dev, struct sk_buff *skb)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	struct ieee80211_vif *vif = IEEE80211_SKB_CB(skb)->control.vif;
	struct ieee80211_hdr *hdr = (void *)skb->data;
	bool granted;

	if (!vif || vif->type != NL80211_IFTYPE_STATION)
		return false;
	if (IEEE80211_SKB_CB(skb)->flags &
	    (IEEE80211_TX_CTL_INJECTED | IEEE80211_TX_CTL_HW_80211_ENCAP))
		return false;
	if (!mt7932_host_ready(dev) ||
	    !mt7932_host_frame(skb->data, skb->len) ||
	    !ether_addr_equal(hdr->addr2, vif->addr) ||
	    !mt7932_host_channel(&dev->mphy.chandef) ||
	    dev->mphy.chandef.chan->flags & IEEE80211_CHAN_DISABLED)
		return false;
	granted = test_bit(MT76_STATE_ROC, &dev->mphy.state) &&
		  READ_ONCE(host->roc_channel) ==
			  mt7932_host_calibrated_primary(host) &&
		  READ_ONCE(dev->phy.roc_grant);
	/* A software scan probe also requires the real channel grant. A
	 * calibrated receive channel alone does not authorize native raw TX.
	 */
	if (ieee80211_is_probe_req(hdr->frame_control) &&
	    test_bit(MT76_SCANNING, &dev->mphy.state))
		return granted &&
		       !(dev->mphy.chandef.chan->flags &
			 (IEEE80211_CHAN_NO_IR | IEEE80211_CHAN_RADAR));
	/* An associated BSS retains its home-channel privilege. Action frames
	 * and disconnects must remain usable after the temporary JOIN expires.
	 * mac80211 owns management protection; encrypted robust frames use the
	 * peer/key admission path below instead.
	 */
	if (READ_ONCE(vif->cfg.assoc) && vif->bss_conf.bssid &&
	    ether_addr_equal(hdr->addr1, vif->bss_conf.bssid) &&
	    ether_addr_equal(hdr->addr3, vif->bss_conf.bssid))
		return !IEEE80211_SKB_CB(skb)->control.hw_key;
	/* Raw management only: no data/key claims. Disconnect is real cleanup.
	 * TX status is handled by the normal token/PID/TXS path, never faked.
	 */
	return granted;
}

void mt7932_host_abort_scan(struct mt792x_dev *dev)
{
	struct wiphy *wiphy = mt76_hw(dev)->wiphy;

	wiphy_lock(wiphy);
	mt7932_priv(dev)->host_auth->scan_vif = NULL;
	wiphy_unlock(wiphy);
}

void mt7932_host_cancel_calibration(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	if (!host)
		return;
	if (cancel_work_sync(&host->calibration)) {
		host->result = -ESHUTDOWN;
		complete_all(&host->calibrated);
	}
	cancel_work_sync(&host->precal_work);
}

void mt7932_host_stop(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	mt7932_host_invalidate(dev);
	mt7932_host_cancel_calibration(dev);
	cancel_delayed_work_sync(&dev->mphy.mac_work);
	host->scan_vif = NULL;
	mt792x_mutex_acquire(dev);
	mt7932_roc_abort_sync(dev);
	/* mac80211 remove_interface already released its BSS/BMC binding. */
	clear_bit(MT76_STATE_RUNNING, &dev->mphy.state);
	mt792x_mutex_release(dev);
}

void mt7932_host_quiesce(struct mt792x_dev *dev)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;

	if (!host)
		return;
	spin_lock_bh(&host->lock);
	WRITE_ONCE(host->removing, true);
	spin_unlock_bh(&host->lock);
	mt7932_host_invalidate(dev);
	mt7932_host_cancel_calibration(dev);
	wiphy_lock(mt76_hw(dev)->wiphy);
	host->scan_vif = NULL;
	wiphy_unlock(mt76_hw(dev)->wiphy);
}

/* A country IE can refresh the effective limits after OPEN association.
 * Calibration remains bound to this exact channel/profile. Reapply the shared
 * domain and SAR/power builders while TX is paused; never ignore a notification
 * just because its ISO country is unchanged. NO_IR is not a ban on an
 * existing station connection; keep it in the domain sent to firmware and in
 * active-probe checks. mac80211 handles managed-station channel admission.
 */
static int mt7932_host_refresh_regulatory(struct mt792x_dev *dev,
					  unsigned int epoch)
{
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	struct cfg80211_chan_def *ch = &dev->mphy.chandef;
	bool was_ready = false;
	int ret;

	ret = mt76_connac_pm_wake(&dev->mphy, &dev->pm);
	if (ret)
		return ret;
	if (!mt76_connac_pm_ref(&dev->mphy, &dev->pm))
		return -EAGAIN;
	mutex_lock(&dev->mt76.mutex);
	spin_lock_bh(&host->lock);
	if (epoch != host->epoch || host->failed || host->removing ||
	    dev->fw_assert || test_bit(MT76_RESET, &dev->mphy.state)) {
		ret = -ESHUTDOWN;
	} else {
		/* Key installation holds this mutex while waiting for its IRQ
		 * completion. Do not invalidate readiness or its epoch before
		 * acquiring it: a country IE may arrive during the handshake.
		 */
		was_ready = host->ready;
		WRITE_ONCE(host->ready, false);
		memcpy(dev->mt76.alpha2, host->alpha2, 2);
		dev->mt76.alpha2[2] = 0;
		dev->mt76.region = host->region;
		dev->country_ie_env = host->environment;
	}
	spin_unlock_bh(&host->lock);
	/* A direct band roam (e.g. 5 GHz -> 6 GHz) passes through a transient
	 * WORLD (00) regulatory callback where 6 GHz channels are momentarily
	 * IEEE80211_CHAN_DISABLED right before USER regdom re-enables them.
	 * Keep pushing the domain/power update instead of failing the radio;
	 * TX admission already gates frames on IEEE80211_CHAN_DISABLED.
	 */
	if (!ret && ch->chan && !mt7932_host_channel(ch))
		ret = -EOPNOTSUPP;
	if (!ret)
		ret = mt76_connac_mcu_set_channel_domain(&dev->mphy);
	if (!ret)
		ret = mt7932_set_tx_sar_pwr(mt76_hw(dev), NULL);
	spin_lock_bh(&host->lock);
	if (!ret && epoch == host->epoch && !host->failed && !host->removing &&
	    !dev->fw_assert && !test_bit(MT76_RESET, &dev->mphy.state)) {
		/* Publish programmed channel/calibration state before allowing TX. */
		if (was_ready)
			smp_store_release(&host->ready, true);
	} else if (!ret) {
		ret = -ESHUTDOWN;
	}
	spin_unlock_bh(&host->lock);

	mutex_unlock(&dev->mt76.mutex);
	mt76_connac_pm_unref(&dev->mphy, &dev->pm);
	return ret;
}

static void mt7932_host_regulatory(struct wiphy *wiphy,
				   struct regulatory_request *request)
{
	struct mt792x_dev *dev = mt792x_hw_dev(wiphy_to_ieee80211_hw(wiphy));
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	struct ieee80211_supported_band *band;
	bool live;
	unsigned int b, i, epoch;
	int ret;

	for (b = 0; b < NUM_NL80211_BANDS; b++) {
		band = wiphy->bands[b];
		for (i = 0; band && i < band->n_channels; i++)
			if (!mt7932_factory_band_channel(&band->channels[i]))
				band->channels[i].flags |=
					IEEE80211_CHAN_DISABLED;
	}
	spin_lock_bh(&host->lock);
	if (host->failed || host->removing) {
		spin_unlock_bh(&host->lock);
		return;
	}
	live = host->ready || test_bit(MT76_STATE_RUNNING, &dev->mphy.state);
	memcpy(host->alpha2, request->alpha2, 2);
	host->region = request->dfs_region;
	host->environment = request->country_ie_env;
	epoch = host->epoch;
	if (!live) {
		/* Invalidate an initial calibration using the old snapshot. An
		 * established radio only updates power/domain limits under the
		 * driver mutex; its peer/key lifetime does not change.
		 */
		host->epoch++;
		WRITE_ONCE(host->ready, false);
	}
	spin_unlock_bh(&host->lock);
	if (!live)
		return; /* Interface-up calibration consumes the new limits. */
	ieee80211_stop_queues(mt76_hw(dev));
	ret = mt7932_host_refresh_regulatory(dev, epoch);
	if (ret) {
		mt7932_host_fail(dev);
		return;
	}
	/* Order resume with the same lock used by failure/invalidation, so an
	 * intervening host failure cannot have its queue stop undone here.
	 */
	spin_lock_bh(&host->lock);
	live = epoch == host->epoch && !host->failed && !host->removing &&
	       !dev->fw_assert && !test_bit(MT76_RESET, &dev->mphy.state);
	if (live)
		ieee80211_wake_queues(mt76_hw(dev));
	spin_unlock_bh(&host->lock);
	if (!live)
		mt7932_host_fail(dev);
}

void mt7932_host_clear_group_keys(struct mt792x_dev *dev,
				  struct ieee80211_vif *vif)
{
	struct mt792x_vif *mvif = (void *)vif->drv_priv;
	struct mt7932_vif *mvif_priv = mt7932_vif_priv(mvif);
	unsigned int i;

	lockdep_assert_held(&dev->mt76.mutex);
	if (!mt7932_host_ready(dev)) {
		mvif_priv->gtk_key_mask = 0;
		mvif_priv->igtk_key_mask = 0;
		return;
	}

	for (i = 0; i < 4; i++) {
		struct mt7932_key_command request = {};

		if (!(mvif_priv->gtk_key_mask & BIT(i)))
			continue;
		request.add = 0;
		request.key_type = 0;
		eth_broadcast_addr(request.peer);
		request.bss_idx = mvif->bss_conf.mt76.idx;
		request.key_id = i;
		request.wlan_idx = MT7932_BMC_WCID;
		mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_ADD_REMOVE_KEY,
				  &request, sizeof(request), false);
	}
	mvif_priv->gtk_key_mask = 0;

	for (i = 0; i < 2; i++) {
		struct mt7932_key_command request = {};

		if (!(mvif_priv->igtk_key_mask & BIT(i)))
			continue;
		request.add = 0;
		request.key_type = 0;
		eth_broadcast_addr(request.peer);
		request.bss_idx = mvif->bss_conf.mt76.idx;
		request.algorithm = mvif_priv->igtk_alg[i];
		request.key_id = 4 + i;
		request.wlan_idx = MT7932_BMC_WCID;
		request.management_protection = 1;
		mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_ADD_REMOVE_KEY,
				  &request, sizeof(request), false);
	}
	mvif_priv->igtk_key_mask = 0;
}

/* Offload PTK, GTK (+ CMD 0x08), and IGTK across WPA2/WPA3/6 GHz ciphers
 * (CCMP-128/256, GCMP-128/256, BIP-CMAC-128/256, BIP-GMAC-256).
 */
int mt7932_host_set_key(struct ieee80211_hw *hw, enum set_key_cmd cmd,
			struct ieee80211_vif *vif, struct ieee80211_sta *sta,
			struct ieee80211_key_conf *key)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);
	struct mt792x_vif *mvif = (void *)vif->drv_priv;
	struct mt7932_vif *mvif_priv = mt7932_vif_priv(mvif);
	struct mt7932_host *host = mt7932_priv(dev)->host_auth;
	struct mt792x_sta *msta;
	struct mt76_wcid *wcid;
	struct mt7932_key_command request = {};
	int alg, ret;

	if (cmd != SET_KEY && cmd != DISABLE_KEY)
		return -EINVAL;
	if (vif->type != NL80211_IFTYPE_STATION ||
	    mvif->bss_conf.mt76.idx != MT7932_HOST_BSS)
		return -EINVAL;

	/* IGTK (keyidx 4/5): install and remove cleanly on DISABLE_KEY. */
	if (!sta && !(key->flags & IEEE80211_KEY_FLAG_PAIRWISE) &&
	    (key->keyidx == 4 || key->keyidx == 5)) {
		u8 slot = key->keyidx - 4;

		alg = mt7932_host_bip_cipher(key->cipher, key->keylen);
		if (alg < 0)
			return alg;
		if (cmd == SET_KEY && !vif->cfg.assoc)
			return -EINVAL;

		mt792x_mutex_acquire(dev);
		if (!mt7932_host_ready(dev)) {
			ret = cmd == DISABLE_KEY ? 0 : -ESHUTDOWN;
			goto unlock;
		}
		if (cmd == DISABLE_KEY &&
		    !(mvif_priv->igtk_key_mask & BIT(slot))) {
			ret = 0;
			goto unlock;
		}
		request.add = cmd == SET_KEY;
		request.key_type = 0;
		eth_broadcast_addr(request.peer);
		request.bss_idx = mvif->bss_conf.mt76.idx;
		request.algorithm = alg;
		request.key_id = key->keyidx;
		request.wlan_idx = MT7932_BMC_WCID;
		request.management_protection = 1;
		if (cmd == SET_KEY) {
			request.key_len = key->keylen;
			memcpy(request.key, key->key, key->keylen);
		}
		ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_ADD_REMOVE_KEY,
					&request, sizeof(request), false);
		memzero_explicit(&request, sizeof(request));
		if (!ret) {
			if (cmd == SET_KEY) {
				mvif_priv->igtk_key_mask |= BIT(slot);
				mvif_priv->igtk_alg[slot] = alg;
			} else {
				mvif_priv->igtk_key_mask &= ~BIT(slot);
			}
		}
		goto out;
	}

	/* GTK (keyidx 0..3): install via CMD 0x07 + CMD 0x08 on BMC WCID. */
	if (!sta && !(key->flags & IEEE80211_KEY_FLAG_PAIRWISE) &&
	    key->keyidx <= 3) {
		alg = mt7932_host_data_cipher(key->cipher, key->keylen);
		if (alg < 0)
			return alg;
		if (cmd == SET_KEY && !vif->cfg.assoc)
			return -EINVAL;

		mt792x_mutex_acquire(dev);
		if (!mt7932_host_ready(dev)) {
			ret = cmd == DISABLE_KEY ? 0 : -ESHUTDOWN;
			goto unlock;
		}
		if (cmd == DISABLE_KEY &&
		    !(mvif_priv->gtk_key_mask & BIT(key->keyidx))) {
			ret = 0;
			goto unlock;
		}
		request.add = cmd == SET_KEY;
		request.tx_key = 0;
		request.key_type = 0;
		eth_broadcast_addr(request.peer);
		request.bss_idx = mvif->bss_conf.mt76.idx;
		request.algorithm = alg;
		request.key_id = key->keyidx;
		request.wlan_idx = MT7932_BMC_WCID;
		if (cmd == SET_KEY) {
			request.key_len = key->keylen;
			memcpy(request.key, key->key, key->keylen);
		}
		ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_ADD_REMOVE_KEY,
					&request, sizeof(request), false);
		memzero_explicit(&request, sizeof(request));
		if (!ret && cmd == SET_KEY) {
			struct mt7932_default_key_id def_key = {
				.bss_idx = mvif->bss_conf.mt76.idx,
				.key_id = key->keyidx,
				.unicast = 0,
				.multicast = 1,
			};

			ret = mt76_mcu_send_msg(&dev->mt76,
						MT7932_CMD_DEFAULT_KEY_ID,
						&def_key, sizeof(def_key),
						false);
		}
		if (!ret) {
			if (cmd == SET_KEY)
				mvif_priv->gtk_key_mask |= BIT(key->keyidx);
			else
				mvif_priv->gtk_key_mask &= ~BIT(key->keyidx);
		}
		goto out;
	}

	/* PTK (pairwise unicast key on peer WCID). */
	if (!sta || !(key->flags & IEEE80211_KEY_FLAG_PAIRWISE) ||
	    key->keyidx >= 2)
		return -EOPNOTSUPP;
	alg = mt7932_host_data_cipher(key->cipher, key->keylen);
	if (alg < 0)
		return alg;
	/* mac80211 may clear association/BSSID before removing station keys.
	 * Only installation needs the live BSSID; both paths validate the
	 * owning station/WCID below, and removal checks the installed index.
	 */
	if (cmd == SET_KEY &&
	    (!vif->cfg.assoc || !vif->bss_conf.bssid ||
	     !ether_addr_equal(sta->addr, vif->bss_conf.bssid)))
		return -EINVAL;
	msta = (void *)sta->drv_priv;
	wcid = &msta->deflink.wcid;
	if (msta->vif != mvif || !wcid->sta ||
	    wcid->idx >= MT7932_HOST_PEER_LIMIT || wcid->idx == MT7932_BMC_WCID)
		return -EINVAL;

	mt792x_mutex_acquire(dev);
	if (!mt7932_host_ready(dev)) {
		dev_warn(
			dev->mt76.dev,
			"MT7932 key readiness ready=%u failed=%u removing=%u reset=%u assert=%u cal=%d geometry=%#x/%#x epoch=%u\n",
			READ_ONCE(host->ready), READ_ONCE(host->failed),
			READ_ONCE(host->removing),
			test_bit(MT76_RESET, &dev->mphy.state), dev->fw_assert,
			mt7932_cal_ack_error(dev),
			READ_ONCE(host->calibrated_geometry),
			mt7932_host_geometry(&dev->mphy.chandef),
			READ_ONCE(host->epoch));
		ret = -ESHUTDOWN;
		goto out;
	}
	if (cmd == DISABLE_KEY && wcid->hw_key_idx != key->keyidx) {
		ret = 0;
		goto unlock;
	}
	request.add = cmd == SET_KEY;
	request.key_type = 1;
	ether_addr_copy(request.peer, sta->addr);
	request.bss_idx = mvif->bss_conf.mt76.idx;
	request.algorithm = alg;
	request.key_id = key->keyidx;
	request.wlan_idx = wcid->idx;
	request.management_protection = sta->mfp ? 1 : 0;
	if (cmd == SET_KEY) {
		request.tx_key = 1;
		request.key_len = key->keylen;
		memcpy(request.key, key->key, key->keylen);
		spin_lock_bh(&host->lock);
		if (host->key_pending || !host->ready || host->failed ||
		    host->removing) {
			spin_unlock_bh(&host->lock);
			memzero_explicit(&request, sizeof(request));
			ret = -EBUSY;
			goto out;
		}
		reinit_completion(&host->key_done);
		host->key_pending = true;
		host->key_epoch = host->epoch;
		host->key_result = -EINPROGRESS;
		host->key_bss = request.bss_idx;
		ether_addr_copy(host->key_peer, request.peer);
		spin_unlock_bh(&host->lock);
	}
	ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_ADD_REMOVE_KEY, &request,
				sizeof(request), false);
	memzero_explicit(&request, sizeof(request));
	if (cmd == SET_KEY) {
		/* Public gen4m uses an unsolicited peer/BSS completion, not a
		 * generic command reply. A timeout poisons further transactions.
		 */
		if (!ret &&
		    !wait_for_completion_timeout(&host->key_done, 3 * HZ))
			ret = -ETIMEDOUT;
		spin_lock_bh(&host->lock);
		if (!ret)
			ret = host->key_result;
		host->key_pending = false;
		spin_unlock_bh(&host->lock);
	}
	if (!ret && !mt7932_host_ready(dev))
		ret = -ESHUTDOWN;
	if (!ret) {
		WRITE_ONCE(wcid->hw_key_idx, cmd == SET_KEY ? key->keyidx : -1);
		mt76_wcid_key_setup(&dev->mt76, wcid,
				    cmd == SET_KEY ? key : NULL);
		if (cmd == SET_KEY) {
			mvif_priv->enc_status =
				(alg == MT_CIPHER_GCMP ||
				 alg == MT_CIPHER_GCMP_256) ?
					MT7932_ENC_GCMP :
					MT7932_ENC_CCMP;
			mvif_priv->auth_mode = MT7932_AUTH_WPA2_SAE;
		} else {
			mvif_priv->enc_status = MT7932_ENC_DISABLED;
			mvif_priv->auth_mode = MT7932_AUTH_OPEN;
		}
		if (vif->cfg.assoc)
			ret = mt7932_bss_update(dev, vif, true);
	}
out:
	/* No software fallback over uncertain firmware state. */
	if (ret)
		mt7932_host_fail(dev);
unlock:
	mt792x_mutex_release(dev);
	return ret;
}

static int mt7932_host_add_band_channel(struct mt76_dev *mdev,
					struct mt76_sband *msband,
					enum nl80211_band band, u16 hw_value,
					u16 center_freq, bool prepend)
{
	struct ieee80211_supported_band *sband = &msband->sband;
	struct ieee80211_channel *channels;
	struct mt76_channel_state *states;
	unsigned int i, n;

	if (!sband->channels || !sband->n_channels)
		return 0;

	for (i = 0; i < sband->n_channels; i++)
		if (sband->channels[i].hw_value == hw_value)
			return 0;

	n = sband->n_channels + 1;
	channels = devm_kcalloc(mdev->dev, n, sizeof(*channels), GFP_KERNEL);
	if (!channels)
		return -ENOMEM;

	states = devm_kcalloc(mdev->dev, n, sizeof(*states), GFP_KERNEL);
	if (!states)
		return -ENOMEM;

	if (prepend) {
		channels[0] = (struct ieee80211_channel){
			.band = band,
			.center_freq = center_freq,
			.hw_value = hw_value,
			.max_power = 30,
		};
		memcpy(&channels[1], sband->channels,
		       sband->n_channels * sizeof(*channels));
	} else {
		memcpy(channels, sband->channels,
		       sband->n_channels * sizeof(*channels));
		channels[sband->n_channels] = (struct ieee80211_channel){
			.band = band,
			.center_freq = center_freq,
			.hw_value = hw_value,
			.max_power = 30,
		};
	}

	devm_kfree(mdev->dev, sband->channels);
	devm_kfree(mdev->dev, msband->chan);
	sband->channels = channels;
	sband->n_channels = n;
	msband->chan = states;
	return 0;
}

static int mt7932_host_init_wiphy(struct mt76_dev *mdev)
{
	static const u32 sae_ciphers[] = {
		WLAN_CIPHER_SUITE_CCMP,
		WLAN_CIPHER_SUITE_CCMP_256,
		WLAN_CIPHER_SUITE_GCMP,
		WLAN_CIPHER_SUITE_GCMP_256,
		WLAN_CIPHER_SUITE_AES_CMAC,
		WLAN_CIPHER_SUITE_BIP_CMAC_256,
		WLAN_CIPHER_SUITE_BIP_GMAC_128,
		WLAN_CIPHER_SUITE_BIP_GMAC_256,
	};
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	struct ieee80211_hw *hw = mt76_hw(dev);
	struct wiphy *wiphy = hw->wiphy;
	struct ieee80211_supported_band *band = wiphy->bands[NL80211_BAND_5GHZ];
	struct ieee80211_channel *channel = NULL;
	unsigned int b, i;
	int ret;

	if (!band)
		return -ENODEV;

	/* Include 5 GHz channel 181 (5905 MHz) and 6 GHz channel 2 (5935 MHz),
	 * which are omitted from the shared mt76 channel tables.
	 */
	ret = mt7932_host_add_band_channel(mdev, &dev->mphy.sband_5g,
					   NL80211_BAND_5GHZ, 181, 5905, false);
	if (ret)
		return ret;
	if (wiphy->bands[NL80211_BAND_6GHZ]) {
		ret = mt7932_host_add_band_channel(mdev, &dev->mphy.sband_6g,
						   NL80211_BAND_6GHZ, 2, 5935,
						   true);
		if (ret)
			return ret;
	}
	if (wiphy->bands[NL80211_BAND_2GHZ]) {
		struct ieee80211_supported_band *band2 =
			wiphy->bands[NL80211_BAND_2GHZ];

		/* Start with the per-primary 20 MHz calibration banks. */
		band2->ht_cap.cap &= ~(IEEE80211_HT_CAP_SUP_WIDTH_20_40 |
				       IEEE80211_HT_CAP_SGI_40);
		band2->iftype_data = NULL;
		band2->n_iftype_data = 0;
	}
	for (b = 0; b < NUM_NL80211_BANDS; b++) {
		struct ieee80211_supported_band *supported = wiphy->bands[b];

		for (i = 0; supported && i < supported->n_channels; i++) {
			struct ieee80211_channel *candidate =
				&supported->channels[i];

			if (!mt7932_factory_band_channel(candidate))
				candidate->flags |= IEEE80211_CHAN_DISABLED;
			if (!channel &&
			    !(candidate->flags & IEEE80211_CHAN_DISABLED))
				channel = candidate;
		}
	}
	hw->vif_data_size = sizeof(struct mt7932_vif);
	hw->sta_data_size = sizeof(struct mt7932_sta);
	ieee80211_hw_set(hw, TX_AMPDU_SETUP_IN_HW);
	wiphy->reg_notifier = mt7932_host_regulatory;
	wiphy->interface_modes = BIT(NL80211_IFTYPE_STATION);
	/* One infrastructure BSS and one radio; do not inherit MT7921's
	 * concurrent AP/P2P interface combinations.
	 */
	wiphy->iface_combinations = NULL;
	wiphy->n_iface_combinations = 0;
	wiphy->max_scan_ssids = MT7932_SCAN_MAX_SSIDS;
	wiphy->max_sched_scan_reqs = 0;
	wiphy->max_sched_scan_ssids = 0;
	wiphy->features = 0;
	memset(wiphy->ext_features, 0, sizeof(wiphy->ext_features));
	wiphy->flags &= ~(WIPHY_FLAG_HAS_CHANNEL_SWITCH |
			  WIPHY_FLAG_HAS_REMAIN_ON_CHANNEL);
	wiphy->flags |= WIPHY_FLAG_SPLIT_SCAN_6GHZ;
	wiphy->features |= NL80211_FEATURE_SAE;
	wiphy->cipher_suites = sae_ciphers;
	wiphy->n_cipher_suites = ARRAY_SIZE(sae_ciphers);
	__clear_bit(IEEE80211_HW_CONNECTION_MONITOR, hw->flags);
	__clear_bit(IEEE80211_HW_WANT_MONITOR_VIF, hw->flags);
	ieee80211_hw_set(hw, SUPPORTS_PS);
	ieee80211_hw_set(hw, SUPPORTS_DYNAMIC_PS);
	wiphy->flags &= ~WIPHY_FLAG_PS_ON_BY_DEFAULT;
	__clear_bit(IEEE80211_HW_SUPPORTS_TX_ENCAP_OFFLOAD, hw->flags);
	__clear_bit(IEEE80211_HW_SUPPORTS_RX_DECAP_OFFLOAD, hw->flags);
	/* Start on an available calibrated channel, not a captured AP profile.
	 * mac80211 selects the actual scan and association channels later.
	 */
	if (!channel)
		return -ENODEV;
	{
		struct cfg80211_chan_def chandef;

		cfg80211_chandef_create(&chandef, channel, NL80211_CHAN_NO_HT);
		mt76_phy_chandef_set(&dev->mphy, &chandef);
	}
	return 0;
}

/* mac80211 owns scan_vif for this wiphy-serialized software scan. */
void mt7932_host_sw_scan(struct ieee80211_hw *hw, struct ieee80211_vif *vif,
			 const u8 *mac)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);

	mt7932_priv(dev)->host_auth->scan_vif = vif;
	mt76_sw_scan(hw, vif, mac);
}

int mt7932_host_scan_prepare(struct mt792x_dev *dev)
{
	struct ieee80211_vif *vif = mt7932_priv(dev)->host_auth->scan_vif;
	int ret;

	lockdep_assert_wiphy(mt76_hw(dev)->wiphy);
	if (!vif || vif->cfg.assoc)
		return 0;
	/* The previous channel must be released before calibration/retuning,
	 * especially across bands. This synchronizes the ROC timer/worker
	 * outside the mt76 channel setter's device mutex and reset barrier.
	 */
	ret = mt7932_release_channel(vif);
	if (ret)
		mt7932_host_fail(dev);
	return ret;
}

int mt7932_host_scan_switch(struct mt792x_dev *dev)
{
	struct ieee80211_vif *vif = mt7932_priv(dev)->host_auth->scan_vif;
	int ret;

	lockdep_assert_wiphy(mt76_hw(dev)->wiphy);
	if (!vif || vif->cfg.assoc)
		return 0;
	if (!mt7932_host_ready(dev))
		return -ESHUTDOWN;
	/* Calibration/RLM alone does not acquire the radio for probe TX,
	 * including discovery before association. Only an associated return
	 * to the home channel needs JOIN rather than a scan ROC grant.
	 */
	ret = mt7932_request_channel(vif,
				     !dev->mphy.offchannel && vif->cfg.assoc ?
					     MT7932_ROC_REQ_JOIN :
					     MT7932_ROC_REQ_ROC);
	if (!ret && !vif->cfg.assoc) {
		mt792x_mutex_acquire(dev);
		ret = mt7932_host_receive_mode(dev);
		mt792x_mutex_release(dev);
	}
	if (ret)
		mt7932_host_fail(dev);
	return ret;
}

void mt7932_host_sw_scan_complete(struct ieee80211_hw *hw,
				  struct ieee80211_vif *vif)
{
	struct mt792x_dev *dev = mt792x_hw_dev(hw);

	mt792x_mutex_acquire(dev);
	mt7932_roc_abort_sync(dev);
	mt792x_mutex_release(dev);
	mt7932_priv(dev)->host_auth->scan_vif = NULL;
	mt76_sw_scan_complete(hw, vif);
}

/* mac80211 snapshots channel-context emulation during hardware allocation. */

int mt7932_host_init(struct mt792x_dev *dev)
{
	struct mt7932_host *host;

	if (fips_enabled)
		return -EOPNOTSUPP; /* FIPS may override the private cipher advertisement. */
	host = devm_kzalloc(dev->mt76.dev, sizeof(*host), GFP_KERNEL);
	if (!host)
		return -ENOMEM;
	host->dev = dev;
	memcpy(host->alpha2, "00", 2);
	spin_lock_init(&host->lock);
	INIT_WORK(&host->calibration, mt7932_host_calibration);
	INIT_WORK(&host->precal_work, mt7932_host_precal_work);
	init_completion(&host->calibrated);
	init_completion(&host->key_done);
	mt7932_priv(dev)->host_auth = host;
	dev->mt76.init_wiphy = mt7932_host_init_wiphy;

	return 0;
}
