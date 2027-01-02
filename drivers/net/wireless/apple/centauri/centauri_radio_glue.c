// SPDX-License-Identifier: GPL-2.0-only
/* Cold radio PCI/DMA lifetime adapter. Protocol and firmware metadata are Rust. */
#include <linux/delay.h>
#include <linux/dma-mapping.h>
#include <linux/unaligned.h>
#include <linux/etherdevice.h>
#include <linux/io.h>
#include <linux/interrupt.h>
#include <linux/iommu.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/of.h>
#include <linux/pci.h>
#include <linux/suspend.h>
#include <linux/pm_runtime.h>
#include <linux/sizes.h>
#include <linux/slab.h>
#include <linux/skbuff.h>
#include <linux/spinlock.h>
#include <linux/workqueue.h>
#include <net/cfg80211.h>
#include "centauri_glue.h"

#define CENTAURI_RADIO_BAR_MIN_SIZE 0x1080
#define CENTAURI_WIFI_DMA_BYTES (SZ_2M + SZ_8M)
#define CENTAURI_WIFI_SERVICE_BUDGET 64
#define CENTAURI_TX_QUEUE_HIGH 64
#define CENTAURI_TX_QUEUE_LOW 32
#define CENTAURI_SCAN_CHANNELS CENTAURI_MAX_CHANNELS
#define CENTAURI_SCAN_TIMEOUT msecs_to_jiffies(10000)
#define CENTAURI_CONNECT_TIMEOUT msecs_to_jiffies(75000)

struct centauri_radio {
	struct pci_dev *pdev;
	void __iomem *bar;
	void *resource;
	dma_addr_t resource_dma;
	size_t resource_bytes;
	void *arena;
	dma_addr_t arena_dma;
	size_t arena_bytes;
	void *data_state;
	/* Serializes atomic packet service with datapath publication. */
	spinlock_t data_lock;
	struct centauri_rx_filter rx_filter;
	struct napi_struct napi;
	bool napi_enabled;
	int data_error;
	struct work_struct link_work;
	struct sk_buff_head tx_queue;
	struct sk_buff_head rx_batch;
	int vectors;
	int requested_irqs;
	void *state;
	struct work_struct service_work;
	/* Serializes queue service with sleepable management operations. */
	struct mutex state_lock;
	bool service_running;
	bool dma_published;
	bool shutting_down;
	bool regulatory_failed;
	bool regulatory_pending;
	u8 pending_country[2];
	bool d3cold_was_disabled;
	bool pm_suspended;
	bool pm_was_up;
	struct wiphy *wiphy;
	struct wireless_dev wdev;
	struct net_device *netdev;
	struct ieee80211_supported_band bands[2];
	struct ieee80211_channel channels[2][CENTAURI_MAX_CHANNELS];
	struct ieee80211_rate rates[2][12];
	struct ieee80211_sband_iftype_data iftype_data[2];
	struct cfg80211_scan_request *scan_request;
	struct work_struct scan_work;
	struct delayed_work scan_timeout;
	u8 scan_cookie;
	bool scan_passive;
	bool scan_more;
	struct centauri_connect_params *connect_params;
	struct cfg80211_bss *connect_bss;
	struct work_struct connect_work;
	struct delayed_work connect_timeout;
	bool connecting;
	bool connect_roaming;
	bool associated;
	bool connected_ht;
	u8 connected_bssid[ETH_ALEN];
	unsigned long connected_at;
	struct rtnl_link_stats64 connected_stats;
	u8 association_ie[260];
	size_t association_ie_bytes;
};

static void centauri_connection_cancel(struct centauri_radio *radio, u16 reason);

void centauri_radio_receive(void *owner, const u8 *frame, size_t bytes)
{
	struct centauri_radio *radio = owner;
	struct sk_buff *skb = NULL;
	int result;

	if (!radio->netdev || !READ_ONCE(radio->associated) || !netif_running(radio->netdev))
		return;
	result = centauri_linux_build_rx(frame, bytes, &radio->rx_filter, &skb);
	if (result > 0)
		return;
	if (result < 0 || !skb) {
		DEV_STATS_INC(radio->netdev, rx_dropped);
		return;
	}
	__skb_queue_tail(&radio->rx_batch, skb);
}

static void centauri_radio_drain_tx(struct centauri_radio *radio)
{
	bool tx_done = false;
	u32 pending = 0;

	for (int attempt = 0; attempt < 25; attempt++) {
		int ret;

		spin_lock_bh(&radio->data_lock);
		if (!radio->data_state || !READ_ONCE(radio->service_running)) {
			spin_unlock_bh(&radio->data_lock);
			return;
		}
		ret = centauri_wifi_data_poll(radio->data_state, 0, &tx_done);
		pending = centauri_wifi_data_pending_tx(radio->data_state);
		spin_unlock_bh(&radio->data_lock);
		if (ret < 0 || !pending)
			return;
		usleep_range(1000, 2000);
	}
	if (pending)
		dev_warn(&radio->pdev->dev, "TX drain finished with %u pending slots\n", pending);
}

static void centauri_radio_link_work(struct work_struct *work)
{
	struct centauri_radio *radio =
		container_of(work, struct centauri_radio, link_work);
	int error = 0;

	mutex_lock(&radio->state_lock);
	if (radio->shutting_down || !radio->associated ||
	    !READ_ONCE(radio->service_running) || !netif_running(radio->netdev))
		goto unlock;
	if (!radio->data_state) {
		void *data_state;

		error = centauri_wifi_data_create(radio->state, radio,
						  (void __force *)radio->bar,
						  radio->arena, radio->arena_dma,
						  radio->arena + CENTAURI_WIFI_DMA_BYTES,
						  radio->arena_dma + CENTAURI_WIFI_DMA_BYTES,
						  radio->arena_bytes - CENTAURI_WIFI_DMA_BYTES,
						  &data_state);
		if (error) {
			WRITE_ONCE(radio->service_running, false);
			pci_clear_master(radio->pdev);
			centauri_connection_cancel(radio, WLAN_REASON_UNSPECIFIED);
			dev_err(&radio->pdev->dev, "Ethernet queue creation failed: %d\n", error);
			goto unlock;
		}
		spin_lock_bh(&radio->data_lock);
		radio->data_state = data_state;
		spin_unlock_bh(&radio->data_lock);
	}
	/*255 correlates the final PMK-only status0 with bidirectional IP data;
	 * a deliberately wrong PMK produces status1 and never reaches this path.
	 */
	centauri_linux_link_ready(radio->netdev, radio->connected_bssid);
	napi_schedule(&radio->napi);
	queue_work(system_dfl_wq, &radio->service_work);
	dev_info(&radio->pdev->dev, "native Ethernet packet transport enabled\n");
unlock:
	mutex_unlock(&radio->state_lock);
	if (error)
		centauri_reset_request(radio->pdev);
}

static int centauri_radio_send_queued(struct centauri_radio *radio)
{
	struct sk_buff *skb;
	int error;

	if (!READ_ONCE(radio->associated) || !radio->data_state ||
	    !netif_running(radio->netdev))
		return 0;
	skb = skb_dequeue(&radio->tx_queue);
	if (!skb)
		return 0;
	error = centauri_wifi_data_xmit_skb(radio->data_state, skb);
	if (error == -EAGAIN) {
		skb_queue_head(&radio->tx_queue, skb);
		return 0;
	}
	if (!error) {
		DEV_STATS_INC(radio->netdev, tx_packets);
		DEV_STATS_ADD(radio->netdev, tx_bytes, skb->len);
	} else {
		DEV_STATS_INC(radio->netdev, tx_errors);
	}
	if (error)
		dev_kfree_skb_any(skb);
	else
		dev_consume_skb_any(skb);
	if (error == -EMSGSIZE || error == -EINVAL || error == -EFAULT)
		error = 0;
	return error ? error : 1;
}

static int centauri_napi_poll(struct napi_struct *napi, int budget)
{
	struct centauri_radio *radio = container_of(napi, struct centauri_radio, napi);
	struct sk_buff_head rx_deliver;
	struct sk_buff *skb;
	bool tx_done = false, tx_stalled = false, wake_tx = false;
	int done = 0, error = 0;

	__skb_queue_head_init(&rx_deliver);
	spin_lock(&radio->data_lock);
	if (READ_ONCE(radio->service_running) && radio->data_state &&
	    !READ_ONCE(radio->data_error)) {
		done = centauri_wifi_data_poll(radio->data_state, budget, &tx_done);
		if (done < 0) {
			error = done;
			done = 0;
		} else {
			for (int i = 0; i < CENTAURI_WIFI_SERVICE_BUDGET; i++) {
				int sent = centauri_radio_send_queued(radio);

				if (sent <= 0) {
					if (sent < 0)
						error = sent;
					else if (!skb_queue_empty(&radio->tx_queue))
						tx_stalled = true;
					break;
				}
			}
			if (!error && !tx_stalled && READ_ONCE(radio->associated) &&
			    netif_running(radio->netdev) &&
			    skb_queue_len(&radio->tx_queue) <= CENTAURI_TX_QUEUE_LOW)
				wake_tx = true;
		}
		if (error) {
			WRITE_ONCE(radio->data_error, error);
			queue_work(system_dfl_wq, &radio->service_work);
		}
	}
	skb_queue_splice_tail_init(&radio->rx_batch, &rx_deliver);
	spin_unlock(&radio->data_lock);
	if (wake_tx)
		netif_wake_queue(radio->netdev);
	/* Deliver prepared RX frames into GRO without holding any driver spinlock. */
	while ((skb = __skb_dequeue(&rx_deliver)) != NULL) {
		unsigned int len = skb->len;

		if (centauri_linux_gro_deliver(radio->netdev, napi, skb) < 0) {
			DEV_STATS_INC(radio->netdev, rx_dropped);
		} else {
			DEV_STATS_INC(radio->netdev, rx_packets);
			DEV_STATS_ADD(radio->netdev, rx_bytes, len);
		}
	}
	/* budget zero permits TX work but neither GRO nor NAPI completion. */
	if (budget && done < budget)
		napi_complete_done(napi, done);
	return done;
}

/* cfg80211 owns the scan request until exactly one completion. All protocol
 * calls and these callbacks share state_lock; Rust copies a bounded frame
 * before returning its DMA cookie to firmware.
 */
void centauri_radio_scan_frame(void *owner, u16 frequency, s8 signal,
			       const u8 *frame, size_t bytes)
{
	struct centauri_radio *radio = owner;
	struct cfg80211_inform_bss data = {};
	struct cfg80211_bss *bss;

	if (!radio || !radio->scan_request)
		return;
	data.chan = ieee80211_get_channel(radio->wiphy, frequency);
	if (!data.chan || data.chan->flags & IEEE80211_CHAN_DISABLED)
		return;
	data.signal = signal * 100; /* cfg80211 signal type is mBm. */
	data.boottime_ns = ktime_get_boottime_ns();
	bss = cfg80211_inform_bss_frame_data(radio->wiphy, &data,
					     (struct ieee80211_mgmt *)frame, bytes, GFP_KERNEL);
	if (bss)
		cfg80211_put_bss(radio->wiphy, bss);
}

void centauri_radio_scan_done(void *owner, bool aborted)
{
	struct centauri_radio *radio = owner;
	struct cfg80211_scan_request *request;

	if (!radio || !radio->scan_request)
		return;
	cancel_delayed_work(&radio->scan_timeout);
	if (!aborted && radio->scan_more) {
		radio->scan_passive = true;
		radio->scan_more = false;
		queue_work(system_dfl_wq, &radio->scan_work);
		return;
	}
	request = radio->scan_request;
	radio->scan_request = NULL;
	radio->scan_more = false;
	centauri_linux_scan_done(radio->wiphy, request, aborted);
}

static void centauri_scan_detach(struct centauri_radio *radio)
{
	centauri_wifi_scan_detach(radio->state);
	centauri_radio_scan_done(radio, true);
}

static void centauri_scan_cancel(struct centauri_radio *radio)
{
	int error = 0;

	if (!radio->scan_request)
		return;
	if (READ_ONCE(radio->service_running) && !radio->pm_suspended &&
	    !radio->shutting_down)
		error = centauri_wifi_scan_cancel(radio->state);
	/* A queued scan may not have started, or transport failure may prevent
	 * its completion. Retire the host request exactly once in either case.
	 */
	centauri_scan_detach(radio);
	if (error) {
		dev_warn(&radio->pdev->dev, "scan cancellation failed: %d\n", error);
		centauri_reset_request(radio->pdev);
	}
}

static void centauri_scan_timeout(struct work_struct *work)
{
	struct centauri_radio *radio =
		container_of(to_delayed_work(work), struct centauri_radio, scan_timeout);

	bool expired;

	mutex_lock(&radio->state_lock);
	expired = !!radio->scan_request;
	centauri_scan_cancel(radio);
	mutex_unlock(&radio->state_lock);
	/* A lost firmware completion cannot leave later requests fenced forever. */
	if (expired)
		centauri_reset_request(radio->pdev);
}

static void centauri_scan_work(struct work_struct *work)
{
	struct centauri_radio *radio =
		container_of(work, struct centauri_radio, scan_work);
	u32 channels[CENTAURI_SCAN_CHANNELS];
	struct centauri_scan_ssid ssids[CENTAURI_MAX_SCAN_SSIDS] = {};
	struct cfg80211_scan_request *request;
	size_t count = 0, ssid_count = 0;
	int error = 0;

	/* A prior phase's timeout may already be waiting for state_lock. */
	cancel_delayed_work_sync(&radio->scan_timeout);
	mutex_lock(&radio->state_lock);
	if (radio->shutting_down || !radio->scan_request)
		goto unlock;
	request = radio->scan_request;
	/* Active and NO_IR channels use separate firmware requests. Retain one
	 * cfg80211 request and report completion only after both phases.
	 */
	for (int i = 0; i < request->n_channels; i++) {
		struct ieee80211_channel *channel = request->channels[i];
		bool passive = !request->n_ssids ||
			       (channel->flags & IEEE80211_CHAN_NO_IR);

		if (passive == radio->scan_passive)
			channels[count++] = channel->hw_value;
		else if (passive)
			radio->scan_more = true;
	}
	if (!count && !radio->scan_passive) {
		/* An active request may contain only NO_IR channels. */
		radio->scan_passive = true;
		radio->scan_more = false;
		for (int i = 0; i < request->n_channels; i++)
			channels[count++] = request->channels[i]->hw_value;
	}
	if (!radio->scan_passive) {
		ssid_count = request->n_ssids;
		for (size_t i = 0; i < ssid_count; i++) {
			ssids[i].len = request->ssids[i].ssid_len;
			memcpy(ssids[i].bytes, request->ssids[i].ssid, ssids[i].len);
		}
	}

	/* Firmware rejects identifiers with the high bit set. */
	radio->scan_cookie = (radio->scan_cookie + 1) & 0x7f;
	error = centauri_wifi_scan_start(radio->state, radio, radio->scan_cookie,
					 channels, count, ssids, ssid_count);
	if (error) {
		dev_warn(&radio->pdev->dev, "scan start failed: %d\n", error);
		centauri_radio_scan_done(radio, true);
	} else if (radio->scan_request) {
		queue_delayed_work(system_dfl_wq, &radio->scan_timeout,
				   CENTAURI_SCAN_TIMEOUT);
	}
unlock:
	mutex_unlock(&radio->state_lock);
	if (error == -EIO || error == -ETIMEDOUT || error == -EPROTO)
		centauri_reset_request(radio->pdev);
}

static struct centauri_radio *centauri_wiphy_radio(struct wiphy *wiphy)
{
	return *(struct centauri_radio **)wiphy_priv(wiphy);
}

static int centauri_cfg_scan(struct wiphy *wiphy,
			     struct cfg80211_scan_request *request)
{
	struct centauri_radio *radio = centauri_wiphy_radio(wiphy);
	int error = 0;

	/* Firmware builds its own probe requests; ignore extra host scan IEs
	 * and benign scheduling flags from wpa_supplicant/NetworkManager.
	 */
	if (request->n_ssids > CENTAURI_MAX_SCAN_SSIDS ||
	    (request->flags & ~(NL80211_SCAN_FLAG_COLOCATED_6GHZ |
				NL80211_SCAN_FLAG_FLUSH |
				NL80211_SCAN_FLAG_LOW_PRIORITY |
				NL80211_SCAN_FLAG_MIN_PREQ_CONTENT)) ||
	    request->duration_mandatory ||
	    !request->n_channels || request->n_channels > CENTAURI_SCAN_CHANNELS)
		return -EOPNOTSUPP;
	for (int i = 0; i < request->n_channels; i++)
		if ((request->channels[i]->band != NL80211_BAND_2GHZ &&
		     request->channels[i]->band != NL80211_BAND_5GHZ) ||
		    request->channels[i]->flags & IEEE80211_CHAN_DISABLED)
			return -EOPNOTSUPP;
	/* A completed operation may still have a timeout worker waiting on
	 * state_lock. Do not let that worker observe a successor request.
	 * cfg80211 serializes start callbacks with the wiphy lock.
	 */
	mutex_lock(&radio->state_lock);
	if (radio->scan_request || radio->connecting || radio->connect_params) {
		mutex_unlock(&radio->state_lock);
		return -EBUSY;
	}
	mutex_unlock(&radio->state_lock);
	cancel_delayed_work_sync(&radio->scan_timeout);
	mutex_lock(&radio->state_lock);
	if (radio->shutting_down || !READ_ONCE(radio->service_running)) {
		error = -ENODEV;
	} else if (radio->regulatory_failed) {
		error = -EACCES;
	} else if (radio->scan_request || radio->connecting || radio->connect_params) {
		error = -EBUSY;
	} else {
		radio->scan_request = request;
		radio->scan_passive = !request->n_ssids;
		radio->scan_more = false;
		queue_work(system_dfl_wq, &radio->scan_work);
	}
	mutex_unlock(&radio->state_lock);
	return error;
}

static void centauri_cfg_abort_scan(struct wiphy *wiphy,
				    struct wireless_dev *wdev)
{
	struct centauri_radio *radio = centauri_wiphy_radio(wiphy);

	mutex_lock(&radio->state_lock);
	centauri_scan_cancel(radio);
	mutex_unlock(&radio->state_lock);
}

static void centauri_connection_cancel(struct centauri_radio *radio, u16 reason);

static void centauri_reg_notifier(struct wiphy *wiphy,
				  struct regulatory_request *request)
{
	struct centauri_radio *radio = centauri_wiphy_radio(wiphy);
	int error;
	bool recover = false;

	if (!request ||
	    (memcmp(request->alpha2, "00", 2) &&
	     (request->alpha2[0] < 'A' || request->alpha2[0] > 'Z' ||
	      request->alpha2[1] < 'A' || request->alpha2[1] > 'Z')))
		return;
	mutex_lock(&radio->state_lock);
	memcpy(radio->pending_country, request->alpha2, 2);
	radio->regulatory_pending = true;
	mutex_unlock(&radio->state_lock);
	error = pm_runtime_resume_and_get(&radio->pdev->dev);
	if (error < 0) {
		mutex_lock(&radio->state_lock);
		radio->regulatory_failed = true;
		recover = radio->associated || radio->connecting || radio->scan_request;
		centauri_scan_detach(radio);
		centauri_connection_cancel(radio, WLAN_REASON_UNSPECIFIED);
		mutex_unlock(&radio->state_lock);
		if (recover)
			centauri_reset_request(radio->pdev);
		return;
	}
	mutex_lock(&radio->state_lock);
	if (!radio->shutting_down && radio->pm_suspended) {
		memcpy(radio->pending_country, request->alpha2, 2);
		radio->regulatory_pending = true;
		radio->regulatory_failed = true;
	} else if (!radio->shutting_down) {
		error = centauri_wifi_set_country(radio->state, (const u8 *)request->alpha2);
		radio->regulatory_failed = error != 0;
		if (error) {
			dev_warn(&radio->pdev->dev, "firmware country request failed: %d\n", error);
			recover = radio->associated || radio->connecting || radio->scan_request;
			centauri_scan_detach(radio);
			centauri_connection_cancel(radio, WLAN_REASON_UNSPECIFIED);
		} else {
			radio->regulatory_pending = false;
			dev_info(&radio->pdev->dev, "firmware country readback verified\n");
		}
	}
	mutex_unlock(&radio->state_lock);
	pm_runtime_mark_last_busy(&radio->pdev->dev);
	pm_runtime_put_autosuspend(&radio->pdev->dev);
	if (recover)
		centauri_reset_request(radio->pdev);
}

void centauri_radio_connect_done(void *owner, const u8 *bssid, u16 status)
{
	struct centauri_radio *radio = owner;
	struct cfg80211_bss *bss;
	bool roaming;

	if (!radio || !radio->connecting)
		return;
	roaming = radio->connect_roaming;
	radio->connecting = false;
	radio->connect_roaming = false;
	spin_lock_bh(&radio->data_lock);
	WRITE_ONCE(radio->associated, status == 0);
	if (!status) {
		memcpy(radio->connected_bssid, bssid, ETH_ALEN);
		radio->connected_at = jiffies;
		dev_get_stats(radio->netdev, &radio->connected_stats);
	}
	spin_unlock_bh(&radio->data_lock);
	cancel_delayed_work(&radio->connect_timeout);
	bss = radio->connect_bss;
	radio->connect_bss = NULL;
	radio->connected_ht = false;
	if (!status && bss) {
		const u8 *ht;

		rcu_read_lock();
		ht = ieee80211_bss_get_ie(bss, WLAN_EID_HT_CAPABILITY);
		radio->connected_ht = ht && ht[1] >= sizeof(struct ieee80211_ht_cap);
		rcu_read_unlock();
	}
	/* Transfer the held BSS reference to cfg80211 with the result. Looking
	 * it up only now can lose a scan entry while firmware is connecting.
	 */
	centauri_linux_connect_result(radio->netdev, radio->wiphy, bssid, bss,
				      radio->association_ie, radio->association_ie_bytes,
				      status ? WLAN_STATUS_UNSPECIFIED_FAILURE :
				      WLAN_STATUS_SUCCESS);
	/* Queue setup may submit basic admin requests, so defer it until the
	 * current Rust management callback has returned and released state_lock.
	 */
	if (!status) {
		queue_work(system_dfl_wq, &radio->link_work);
	} else if (roaming) {
		/* Roaming tore down the prior firmware association while
		 * cfg80211 stayed connected; a failed connect_result alone does
		 * not clear wdev->connected, so follow with a disconnect event.
		 */
		centauri_linux_disconnected(radio->netdev, WLAN_REASON_DEAUTH_LEAVING, true);
		netif_tx_disable(radio->netdev);
		skb_queue_purge(&radio->tx_queue);
	}
	dev_info(&radio->pdev->dev, "cfg80211 connection outcome: %u\n", status);
}

/* Called by the serialized Rust queue owner for an unsolicited link end.
 * The qualified event has no reason body. Report an unspecified peer/firmware
 * link loss and leave a new connection to ordinary cfg80211 userspace.
 */
void centauri_radio_link_lost(void *owner)
{
	struct centauri_radio *radio = owner;

	if (!radio || !radio->associated)
		return;
	radio->connect_roaming = false;
	spin_lock_bh(&radio->data_lock);
	WRITE_ONCE(radio->associated, false);
	spin_unlock_bh(&radio->data_lock);
	centauri_linux_disconnected(radio->netdev, WLAN_REASON_UNSPECIFIED, false);
	netif_tx_disable(radio->netdev);
	skb_queue_purge(&radio->tx_queue);
}

static void centauri_connection_cancel(struct centauri_radio *radio, u16 reason)
{
	bool was_roaming = false;

	if (radio->state)
		centauri_wifi_connect_detach(radio->state);
	if (radio->connecting) {
		struct cfg80211_bss *bss = radio->connect_bss;

		was_roaming = radio->connect_roaming;
		radio->connecting = false;
		radio->connect_roaming = false;
		radio->connect_bss = NULL;
		centauri_linux_connect_result(radio->netdev, radio->wiphy, NULL,
					      bss, NULL, 0, WLAN_STATUS_UNSPECIFIED_FAILURE);
	}
	if (radio->associated || was_roaming) {
		spin_lock_bh(&radio->data_lock);
		WRITE_ONCE(radio->associated, false);
		spin_unlock_bh(&radio->data_lock);
		centauri_linux_disconnected(radio->netdev, reason, true);
	}
	if (radio->netdev) {
		netif_carrier_off(radio->netdev);
		netif_tx_disable(radio->netdev);
	}
	skb_queue_purge(&radio->tx_queue);
	cancel_delayed_work(&radio->connect_timeout);
}

static void centauri_connect_timeout(struct work_struct *work)
{
	struct centauri_radio *radio =
		container_of(to_delayed_work(work), struct centauri_radio, connect_timeout);

	bool expired;

	mutex_lock(&radio->state_lock);
	expired = radio->connecting;
	if (expired)
		centauri_connection_cancel(radio, WLAN_REASON_DEAUTH_LEAVING);
	mutex_unlock(&radio->state_lock);
	/* A lost firmware completion cannot leave later requests fenced forever. */
	if (expired)
		centauri_reset_request(radio->pdev);
}

static void centauri_connect_work(struct work_struct *work)
{
	struct centauri_radio *radio =
		container_of(work, struct centauri_radio, connect_work);
	bool teardown_failed = false;
	int error = 0;

	mutex_lock(&radio->state_lock);
	if (radio->shutting_down || !radio->connecting ||
	    !READ_ONCE(radio->service_running))
		goto release;
	if (radio->associated) {
		bool restart_napi = radio->napi_enabled;

		if (restart_napi) {
			WRITE_ONCE(radio->napi_enabled, false);
			napi_disable(&radio->napi);
		}
		centauri_wifi_connect_detach(radio->state);
		spin_lock_bh(&radio->data_lock);
		WRITE_ONCE(radio->associated, false);
		spin_unlock_bh(&radio->data_lock);
		netif_tx_disable(radio->netdev);
		skb_queue_purge(&radio->tx_queue);
		error = centauri_wifi_interface_stop(radio->state);
		if (!error) {
			centauri_radio_drain_tx(radio);
			error = centauri_wifi_interface_start(radio->state,
							      radio->netdev->dev_addr);
		}
		if (restart_napi && !error) {
			napi_enable(&radio->napi);
			WRITE_ONCE(radio->napi_enabled, true);
			napi_schedule(&radio->napi);
		}
		if (error) {
			teardown_failed = true;
			if (error == -EPROTO) {
				WRITE_ONCE(radio->service_running, false);
				pci_clear_master(radio->pdev);
			}
			dev_warn(&radio->pdev->dev, "roam teardown failed: %d\n", error);
			centauri_radio_connect_done(radio, radio->connect_params->bssid, 1);
			goto release;
		}
	}
	error = centauri_wifi_connect_start(radio->state, radio, radio->connect_params);
	if (error) {
		if (error == -EPROTO) {
			WRITE_ONCE(radio->service_running, false);
			pci_clear_master(radio->pdev);
		}
		dev_warn(&radio->pdev->dev, "connection start failed: %d\n", error);
		centauri_radio_connect_done(radio, radio->connect_params->bssid, 1);
	} else if (radio->connecting) {
		queue_delayed_work(system_dfl_wq, &radio->connect_timeout,
				   CENTAURI_CONNECT_TIMEOUT);
	}
	queue_work(system_dfl_wq, &radio->service_work);
release:
	kfree_sensitive(radio->connect_params);
	radio->connect_params = NULL;
	mutex_unlock(&radio->state_lock);
	if (teardown_failed || error == -EIO || error == -ETIMEDOUT || error == -EPROTO)
		centauri_reset_request(radio->pdev);
}

static bool centauri_bss_supports_h2e(struct cfg80211_bss *bss)
{
	const struct cfg80211_bss_ies *ies;
	const u8 *rsnxe;
	bool supported = false;

	rcu_read_lock();
	ies = rcu_dereference(bss->ies);
	if (ies) {
		rsnxe = cfg80211_find_ie(WLAN_EID_RSNX, ies->data, ies->len);
		if (rsnxe)
			supported = centauri_wifi_rsnxe_h2e(rsnxe + 2, rsnxe[1]);
	}
	rcu_read_unlock();
	return supported;
}

static int centauri_cfg_connect(struct wiphy *wiphy, struct net_device *netdev,
				struct cfg80211_connect_params *sme)
{
	struct centauri_radio *radio = centauri_wiphy_radio(wiphy);
	struct centauri_connect_params *input;
	struct cfg80211_bss *bss;
	struct ieee80211_channel *channel = sme->channel ?: sme->channel_hint;
	const u8 *bssid = sme->bssid ?: sme->bssid_hint;
	const u8 *rsn;
	bool has_sae = false, has_psk = false, sae = false;
	bool roaming = sme->prev_bssid != NULL;
	int error = 0;

	if (!sme->ssid_len || sme->ssid_len > 32 ||
	    (bssid && !is_valid_ether_addr(bssid)) ||
	    !sme->crypto.n_akm_suites ||
	    sme->crypto.n_ciphers_pairwise != 1 ||
	    sme->crypto.ciphers_pairwise[0] != WLAN_CIPHER_SUITE_CCMP ||
	    sme->crypto.cipher_group != WLAN_CIPHER_SUITE_CCMP ||
	    (sme->flags & ~(CONNECT_REQ_MLO_SUPPORT |
			    CONNECT_REQ_EXTERNAL_AUTH_SUPPORT |
			    ASSOC_REQ_USE_RRM |
			    ASSOC_REQ_DISABLE_VHT |
			    ASSOC_REQ_DISABLE_EHT |
			    ASSOC_REQ_DISABLE_UHR |
			    ASSOC_REQ_SPP_AMSDU))) {
		dev_warn(&radio->pdev->dev,
			 "connect rejected(1): ssid_len=%zu akm_n=%d pw_n=%d pw=0x%x grp=0x%x flags=0x%x\n",
			 sme->ssid_len, sme->crypto.n_akm_suites, sme->crypto.n_ciphers_pairwise,
			 sme->crypto.n_ciphers_pairwise ? sme->crypto.ciphers_pairwise[0] : 0,
			 sme->crypto.cipher_group, sme->flags);
		return -EOPNOTSUPP;
	}
	for (int i = 0; i < sme->crypto.n_akm_suites; i++) {
		if (sme->crypto.akm_suites[i] == WLAN_AKM_SUITE_SAE)
			has_sae = true;
		else if (sme->crypto.akm_suites[i] == WLAN_AKM_SUITE_PSK)
			has_psk = true;
	}
	if (has_sae && sme->crypto.sae_pwd && sme->crypto.sae_pwd_len &&
	    sme->mfp == NL80211_MFP_REQUIRED) {
		sae = true;
		if ((sme->crypto.wpa_versions != NL80211_WPA_VERSION_3 &&
		     sme->crypto.wpa_versions != NL80211_WPA_VERSION_2) ||
		    sme->crypto.sae_pwd_len > sizeof(input->password) ||
		    (sme->auth_type != NL80211_AUTHTYPE_SAE &&
		     sme->auth_type != NL80211_AUTHTYPE_AUTOMATIC))
			return -EOPNOTSUPP;
		/* Default/automatic PWE negotiation is offloaded. A reported H2E
		 * outcome does not establish enforcement of an H2E-only request;
		 * neither forced policy has a qualified firmware control yet.
		 */
		if (sme->crypto.sae_pwe != NL80211_SAE_PWE_UNSPECIFIED &&
		    sme->crypto.sae_pwe != NL80211_SAE_PWE_BOTH &&
		    sme->crypto.sae_pwe != NL80211_SAE_PWE_HASH_TO_ELEMENT)
			return -EOPNOTSUPP;
	} else if (!has_psk ||
		   !(sme->crypto.wpa_versions & NL80211_WPA_VERSION_2) ||
		   !sme->crypto.psk ||
		   (sme->auth_type != NL80211_AUTHTYPE_OPEN_SYSTEM &&
		    sme->auth_type != NL80211_AUTHTYPE_AUTOMATIC) ||
		   sme->mfp == NL80211_MFP_REQUIRED) {
		dev_warn(&radio->pdev->dev,
			 "connect rejected(psk): akm0=0x%x akm_n=%d wpa=0x%x psk=%d auth=%d mfp=%d\n",
			 sme->crypto.akm_suites[0], sme->crypto.n_akm_suites, sme->crypto.wpa_versions,
			 !!sme->crypto.psk, sme->auth_type, sme->mfp);
		return -EOPNOTSUPP;
	}
	/* These bits declare userspace capabilities. This offloaded connection
	 * selects one BSS and does not request MLO or external authentication.
	 */
	rsn = cfg80211_find_ie(WLAN_EID_RSN, sme->ie, sme->ie_len);
	/* The firmware constructs association frames from its own capabilities
	 * and the selected RSN element. Standard supplicants also supply optional
	 * extended-capability IEs. The offloaded four-way handshake owns EAPOL;
	 * packet queues/carrier remain stopped until port authorization completes.
	 */
	if (!rsn || !rsn[1])
		return -EOPNOTSUPP;
	bss = cfg80211_get_bss(wiphy, channel, bssid, sme->ssid,
			       sme->ssid_len, IEEE80211_BSS_TYPE_ESS, IEEE80211_PRIVACY_ON);
	/* Hints express a preference, rather than a mandatory BSS restriction. */
	if (!bss && (sme->channel_hint || sme->bssid_hint))
		bss = cfg80211_get_bss(wiphy, sme->channel, sme->bssid, sme->ssid,
				       sme->ssid_len, IEEE80211_BSS_TYPE_ESS,
				       IEEE80211_PRIVACY_ON);
	if (!bss)
		return -ENOENT;
	if (sae && sme->crypto.sae_pwe == NL80211_SAE_PWE_HASH_TO_ELEMENT &&
	    !centauri_bss_supports_h2e(bss)) {
		cfg80211_put_bss(wiphy, bss);
		return -EOPNOTSUPP;
	}
	if ((bss->channel->band != NL80211_BAND_2GHZ &&
	     bss->channel->band != NL80211_BAND_5GHZ) ||
	    bss->channel->flags & IEEE80211_CHAN_DISABLED) {
		cfg80211_put_bss(wiphy, bss);
		return -EOPNOTSUPP;
	}
	input = kzalloc_obj(*input);
	if (!input) {
		cfg80211_put_bss(wiphy, bss);
		return -ENOMEM;
	}
	memcpy(input->ssid, sme->ssid, sme->ssid_len);
	input->ssid_bytes = sme->ssid_len;
	ether_addr_copy(input->bssid, bss->bssid);
	input->channel = bss->channel->hw_value;
	input->security = sae ? CENTAURI_SECURITY_SAE : CENTAURI_SECURITY_PSK;
	if (sae) {
		input->h2e_only = sme->crypto.sae_pwe == NL80211_SAE_PWE_HASH_TO_ELEMENT;
		input->password_bytes = sme->crypto.sae_pwd_len;
		memcpy(input->password, sme->crypto.sae_pwd, input->password_bytes);
	} else {
		memcpy(input->pmk, sme->crypto.psk, sizeof(input->pmk));
	}
	memcpy(input->rsn, rsn + 2, rsn[1]);
	input->rsn_bytes = rsn[1];
	mutex_lock(&radio->state_lock);
	if (radio->connecting || (radio->associated && !roaming) || radio->connect_params ||
	    radio->scan_request) {
		mutex_unlock(&radio->state_lock);
		kfree_sensitive(input);
		cfg80211_put_bss(wiphy, bss);
		return -EBUSY;
	}
	mutex_unlock(&radio->state_lock);
	cancel_delayed_work_sync(&radio->connect_timeout);
	mutex_lock(&radio->state_lock);
	if (radio->shutting_down || !READ_ONCE(radio->service_running)) {
		error = -ENODEV;
	} else if (radio->regulatory_failed) {
		error = -EACCES;
	} else if (radio->connecting || (radio->associated && !roaming) ||
		   radio->connect_params || radio->scan_request) {
		error = -EBUSY;
	} else {
		radio->connect_params = input;
		radio->connect_bss = bss;
		radio->connecting = true;
		radio->connect_roaming = radio->associated;
		memcpy(radio->association_ie, rsn, 2 + rsn[1]);
		radio->association_ie_bytes = 2 + rsn[1];
		if (input->h2e_only) {
			size_t offset = radio->association_ie_bytes;

			radio->association_ie[offset++] = WLAN_EID_RSNX;
			radio->association_ie[offset++] = 1;
			radio->association_ie[offset++] = WLAN_RSNX_CAPA_SAE_H2E;
			radio->association_ie_bytes = offset;
		}
		queue_work(system_dfl_wq, &radio->connect_work);
	}
	mutex_unlock(&radio->state_lock);
	if (error) {
		kfree_sensitive(input);
		cfg80211_put_bss(wiphy, bss);
	}
	return error;
}

static int centauri_cfg_disconnect(struct wiphy *wiphy, struct net_device *netdev, u16 reason)
{
	struct centauri_radio *radio = centauri_wiphy_radio(wiphy);
	bool restart_napi;
	int error;

	mutex_lock(&radio->state_lock);
	if (radio->shutting_down || !READ_ONCE(radio->service_running)) {
		error = -ENODEV;
		goto unlock;
	}
	restart_napi = radio->napi_enabled;
	if (restart_napi) {
		WRITE_ONCE(radio->napi_enabled, false);
		napi_disable(&radio->napi);
	}
	centauri_scan_cancel(radio);
	centauri_wifi_connect_detach(radio->state);
	/* Rust completes the qualified disconnect20001/event80000004 before
	 * deactivation. Joined interfaces reject direct command3 (250).
	 * The firmware's zero-body fields do not yet encode the host reason;
	 * report the locally requested reason to cfg80211 after completion.
	 */
	error = centauri_wifi_interface_stop(radio->state);
	if (!error) {
		centauri_radio_drain_tx(radio);
		centauri_connection_cancel(radio, reason);
		error = centauri_wifi_interface_start(radio->state, netdev->dev_addr);
	}
	if (restart_napi && !error) {
		napi_enable(&radio->napi);
		WRITE_ONCE(radio->napi_enabled, true);
		napi_schedule(&radio->napi);
	}
unlock:
	mutex_unlock(&radio->state_lock);
	if (error && error != -ENODEV)
		centauri_reset_request(radio->pdev);
	return error;
}

/* Host Ethernet counters cover this association only. They do not describe
 * firmware retries, acknowledgment status or the negotiated physical rate.
 * state_lock serializes their baseline with packet service and link changes.
 */
static int centauri_read_link(struct centauri_radio *radio,
			      struct centauri_link_info *info)
{
	u8 peer[ETH_ALEN];
	int error;

	if (radio->shutting_down || !READ_ONCE(radio->service_running))
		return -ENODEV;
	if (!radio->associated)
		return -ENOENT;
	ether_addr_copy(peer, radio->connected_bssid);
	error = centauri_wifi_link_info(radio->state, peer, info);
	if (error && error != -ENODATA)
		centauri_reset_request(radio->pdev);
	if (!radio->associated || !ether_addr_equal(peer, radio->connected_bssid))
		return -ENOENT;
	return error;
}

static int centauri_station_info(struct centauri_radio *radio, struct station_info *sinfo)
{
	struct centauri_link_info info = {};
	struct rtnl_link_stats64 stats;
	int error;

	error = centauri_read_link(radio, &info);
	if (error && error != -ENODATA)
		return error;

	dev_get_stats(radio->netdev, &stats);
	sinfo->connected_time = (jiffies - radio->connected_at) / HZ;
	sinfo->rx_bytes = stats.rx_bytes - radio->connected_stats.rx_bytes;
	sinfo->tx_bytes = stats.tx_bytes - radio->connected_stats.tx_bytes;
	sinfo->rx_packets = stats.rx_packets - radio->connected_stats.rx_packets;
	sinfo->tx_packets = stats.tx_packets - radio->connected_stats.tx_packets;
	sinfo->filled = BIT_ULL(NL80211_STA_INFO_CONNECTED_TIME) |
			BIT_ULL(NL80211_STA_INFO_RX_BYTES64) |
			BIT_ULL(NL80211_STA_INFO_TX_BYTES64) |
			BIT_ULL(NL80211_STA_INFO_RX_PACKETS) |
			BIT_ULL(NL80211_STA_INFO_TX_PACKETS);
	if (info.valid & CENTAURI_LINK_SIGNAL) {
		sinfo->signal = info.signal;
		sinfo->filled |= BIT_ULL(NL80211_STA_INFO_SIGNAL);
	}
	return 0;
}

static int centauri_cfg_get_station(struct wiphy *wiphy, struct wireless_dev *wdev,
				    const u8 *mac, struct station_info *sinfo)
{
	struct centauri_radio *radio = centauri_wiphy_radio(wiphy);
	int error = 0;

	mutex_lock(&radio->state_lock);
	if (!radio->associated || !ether_addr_equal(mac, radio->connected_bssid))
		error = -ENOENT;
	else
		error = centauri_station_info(radio, sinfo);
	mutex_unlock(&radio->state_lock);
	return error;
}

static int centauri_cfg_dump_station(struct wiphy *wiphy, struct wireless_dev *wdev,
				     int idx, u8 *mac, struct station_info *sinfo)
{
	struct centauri_radio *radio = centauri_wiphy_radio(wiphy);
	int error = 0;

	if (idx)
		return -ENOENT;
	mutex_lock(&radio->state_lock);
	if (!radio->associated) {
		error = -ENOENT;
	} else {
		ether_addr_copy(mac, radio->connected_bssid);
		error = centauri_station_info(radio, sinfo);
	}
	mutex_unlock(&radio->state_lock);
	return error;
}

static int centauri_cfg_get_channel(struct wiphy *wiphy, struct wireless_dev *wdev,
				    unsigned int link_id,
				    struct cfg80211_chan_def *chandef)
{
	struct centauri_radio *radio = centauri_wiphy_radio(wiphy);
	struct centauri_link_info info;
	struct ieee80211_channel *channel;
	enum nl80211_band band;
	int frequency, error;

	if (link_id)
		return -EOPNOTSUPP;
	mutex_lock(&radio->state_lock);
	error = centauri_read_link(radio, &info);
	if (error)
		goto unlock;
	if (!(info.valid & CENTAURI_LINK_CHANNEL)) {
		error = -ENODATA;
		goto unlock;
	}
	band = info.band ? NL80211_BAND_5GHZ : NL80211_BAND_2GHZ;
	frequency = ieee80211_channel_to_frequency(info.primary, band);
	channel = ieee80211_get_channel(wiphy, frequency);
	if (!channel) {
		error = -ENODATA;
		goto unlock;
	}
	cfg80211_chandef_create(chandef, channel,
				info.valid & CENTAURI_LINK_HT || radio->connected_ht ?
				NL80211_CHAN_HT20 : NL80211_CHAN_NO_HT);
	switch (info.width_mhz) {
	case 20:
		break;
	case 40:
		chandef->width = NL80211_CHAN_WIDTH_40;
		break;
	case 80:
		chandef->width = NL80211_CHAN_WIDTH_80;
		break;
	case 160:
		chandef->width = NL80211_CHAN_WIDTH_160;
		break;
	default:
		error = -ENODATA;
		goto unlock;
	}
	chandef->center_freq1 = ieee80211_channel_to_frequency(info.center, band);
	if (!cfg80211_chandef_valid(chandef))
		error = -ENODATA;
unlock:
	mutex_unlock(&radio->state_lock);
	return error;
}

static int centauri_cfg_set_power_mgmt(struct wiphy *wiphy,
				       struct net_device *netdev,
				       bool enabled, int timeout)
{
	struct centauri_radio *radio = centauri_wiphy_radio(wiphy);
	int error;

	/* The firmware selects its dynamic sleep timing. */
	if (enabled && timeout >= 0)
		return -EOPNOTSUPP;
	mutex_lock(&radio->state_lock);
	if (radio->shutting_down || !READ_ONCE(radio->service_running))
		error = -ENODEV;
	else
		error = centauri_wifi_set_power_save(radio->state, enabled);
	mutex_unlock(&radio->state_lock);
	if (error && error != -ENODEV)
		centauri_reset_request(radio->pdev);
	return error;
}

static const struct cfg80211_ops centauri_cfg_ops = {
	.scan = centauri_cfg_scan,
	.abort_scan = centauri_cfg_abort_scan,
	.connect = centauri_cfg_connect,
	.disconnect = centauri_cfg_disconnect,
	.get_station = centauri_cfg_get_station,
	.dump_station = centauri_cfg_dump_station,
	.get_channel = centauri_cfg_get_channel,
	.set_power_mgmt = centauri_cfg_set_power_mgmt,
};

static int centauri_net_open(struct net_device *netdev)
{
	struct centauri_radio *radio = *(struct centauri_radio **)netdev_priv(netdev);
	int error;

	netif_carrier_off(netdev);
	netif_stop_queue(netdev);
	error = pm_runtime_resume_and_get(&radio->pdev->dev);
	if (error < 0)
		return error;
	mutex_lock(&radio->state_lock);
	if (radio->shutting_down || !READ_ONCE(radio->service_running))
		error = -ENODEV;
	else if (radio->regulatory_failed)
		error = -EACCES;
	else
		error = centauri_wifi_interface_start(radio->state, netdev->dev_addr);
	if (!error) {
		napi_enable(&radio->napi);
		WRITE_ONCE(radio->napi_enabled, true);
		napi_schedule(&radio->napi);
	}
	mutex_unlock(&radio->state_lock);
	if (error) {
		pm_runtime_put_autosuspend(&radio->pdev->dev);
		if (error == -EIO || error == -ETIMEDOUT || error == -EPROTO)
			centauri_reset_request(radio->pdev);
	}
	return error;
}

static int centauri_net_stop(struct net_device *netdev)
{
	struct centauri_radio *radio = *(struct centauri_radio **)netdev_priv(netdev);

	int error = 0;

	netif_stop_queue(netdev);
	mutex_lock(&radio->state_lock);
	if (radio->napi_enabled) {
		WRITE_ONCE(radio->napi_enabled, false);
		napi_disable(&radio->napi);
	}
	centauri_scan_cancel(radio);
	centauri_connection_cancel(radio, WLAN_REASON_DEAUTH_LEAVING);
	if (READ_ONCE(radio->service_running)) {
		error = centauri_wifi_interface_stop(radio->state);
		if (!error)
			centauri_radio_drain_tx(radio);
	}
	mutex_unlock(&radio->state_lock);
	flush_work(&radio->scan_work);
	flush_work(&radio->connect_work);
	cancel_work_sync(&radio->link_work);
	cancel_delayed_work_sync(&radio->scan_timeout);
	cancel_delayed_work_sync(&radio->connect_timeout);
	if (error)
		centauri_reset_request(radio->pdev);
	pm_runtime_mark_last_busy(&radio->pdev->dev);
	pm_runtime_put_autosuspend(&radio->pdev->dev);
	return 0;
}

static netdev_tx_t centauri_net_xmit(struct sk_buff *skb, struct net_device *netdev)
{
	struct centauri_radio *radio = *(struct centauri_radio **)netdev_priv(netdev);

	if (!READ_ONCE(radio->service_running) || !READ_ONCE(radio->associated)) {
		dev_kfree_skb_any(skb);
		DEV_STATS_INC(netdev, tx_dropped);
		return NETDEV_TX_OK;
	}
	/* NAPI owns atomic packet queue service; management stays sleepable. */
	skb_queue_tail(&radio->tx_queue, skb);
	if (skb_queue_len(&radio->tx_queue) >= CENTAURI_TX_QUEUE_HIGH)
		netif_stop_queue(netdev);
	napi_schedule(&radio->napi);
	return NETDEV_TX_OK;
}

static int centauri_set_rx_mode(struct net_device *netdev,
				struct netdev_hw_addr_list *uc,
				struct netdev_hw_addr_list *mc)
{
	struct centauri_radio *radio = *(struct centauri_radio **)netdev_priv(netdev);
	u8 addresses[CENTAURI_MULTICAST_ADDRESSES][ETH_ALEN];
	struct netdev_hw_addr *address;
	u32 count = 0;
	bool all = READ_ONCE(netdev->flags) & (IFF_ALLMULTI | IFF_PROMISC);

	/* The core supplies immutable address-list snapshots in process context.
	 * Firmware already admits multicast; filter the subscribed addresses in
	 * the host until a hardware filter format is known. Overflow safely uses
	 * the usual all-multicast fallback.
	 */
	if (!all) {
		netdev_hw_addr_list_for_each(address, mc) {
			if (count == ARRAY_SIZE(addresses)) {
				all = true;
				count = 0;
				break;
			}
			memcpy(addresses[count++], address->addr, ETH_ALEN);
		}
	}
	spin_lock_bh(&radio->data_lock);
	memcpy(radio->rx_filter.addresses, addresses, count * ETH_ALEN);
	radio->rx_filter.count = count;
	radio->rx_filter.all = all;
	spin_unlock_bh(&radio->data_lock);
	return 0;
}

static const struct net_device_ops centauri_radio_net_ops = {
	.ndo_open = centauri_net_open,
	.ndo_stop = centauri_net_stop,
	.ndo_start_xmit = centauri_net_xmit,
	.ndo_set_mac_address = eth_mac_addr,
	.ndo_validate_addr = eth_validate_addr,
	.ndo_set_rx_mode_async = centauri_set_rx_mode,
};

static int centauri_wireless_register(struct centauri_radio *radio, const u8 *address)
{
	static const u32 ciphers[] = { WLAN_CIPHER_SUITE_CCMP, WLAN_CIPHER_SUITE_AES_CMAC };
	static const u32 akms[] = { WLAN_AKM_SUITE_PSK, WLAN_AKM_SUITE_SAE };
	/* SCS (bit 54) and MSCS (bit 85) need userspace management-frame
	 * support, which this initial firmware-offloaded station lacks.
	 */
	static const u8 ext_caps[11];
	static const u8 ext_mask[11] = { [6] = BIT(6), [10] = BIT(5) };
	struct wiphy *wiphy;
	struct net_device *netdev;
	struct centauri_wifi_capabilities caps;
	int error;

	error = centauri_wifi_capabilities(radio->state, &caps);
	if (error)
		return error;
	wiphy = wiphy_new(&centauri_cfg_ops, sizeof(struct centauri_radio *));
	if (!wiphy)
		return -ENOMEM;
	*(struct centauri_radio **)wiphy_priv(wiphy) = radio;
	set_wiphy_dev(wiphy, &radio->pdev->dev);
	wiphy->interface_modes = BIT(NL80211_IFTYPE_STATION);
	wiphy->signal_type = CFG80211_SIGNAL_TYPE_MBM;
	wiphy->flags |= WIPHY_FLAG_PS_ON_BY_DEFAULT;
	wiphy->max_scan_ssids = CENTAURI_MAX_SCAN_SSIDS;
	wiphy->max_scan_ie_len = 512;
	wiphy->extended_capabilities = ext_caps;
	wiphy->extended_capabilities_mask = ext_mask;
	wiphy->extended_capabilities_len = sizeof(ext_caps);
	wiphy->cipher_suites = ciphers;
	wiphy->n_cipher_suites = ARRAY_SIZE(ciphers);
	wiphy->akm_suites = akms;
	wiphy->n_akm_suites = ARRAY_SIZE(akms);
	wiphy_ext_feature_set(wiphy, NL80211_EXT_FEATURE_4WAY_HANDSHAKE_STA_PSK);
	wiphy_ext_feature_set(wiphy, NL80211_EXT_FEATURE_SAE_OFFLOAD);
	wiphy->reg_notifier = centauri_reg_notifier;
	memcpy(wiphy->perm_addr, address, ETH_ALEN);
	for (int i = 0; i < caps.channel_count; i++) {
		u16 word = caps.channels[i];
		enum nl80211_band index = word & 0x100 ? NL80211_BAND_5GHZ : NL80211_BAND_2GHZ;
		struct ieee80211_supported_band *band = &radio->bands[index];
		struct ieee80211_channel *channel = &radio->channels[index][band->n_channels++];

		channel->band = index;
		channel->hw_value = word;
		channel->center_freq = ieee80211_channel_to_frequency(word & 0xff, index);
		/* Let cfg80211 regulatory rules control NO_IR/DFS per country. */
		channel->flags = 0;
	}
	for (int index = 0; index < 2; index++) {
		struct ieee80211_supported_band *band = &radio->bands[index];
		struct ieee80211_sta_he_cap *he = &radio->iftype_data[index].he_cap;

		if (!band->n_channels)
			continue;
		band->band = index;
		band->channels = radio->channels[index];
		band->bitrates = radio->rates[index];
		for (int i = 0; i < caps.rate_count; i++) {
			u8 rate = caps.rates[i];

			if (index == NL80211_BAND_5GHZ &&
			    (rate == 2 || rate == 4 || rate == 11 || rate == 22))
				continue;
			band->bitrates[band->n_bitrates++].bitrate = rate * 5;
		}
		if (caps.present & 1) {
			band->ht_cap.ht_supported = true;
			band->ht_cap.cap = get_unaligned_le16(caps.ht);
			band->ht_cap.ampdu_factor = caps.ht[2] & 3;
			band->ht_cap.ampdu_density = (caps.ht[2] >> 2) & 7;
			memcpy(&band->ht_cap.mcs, caps.ht + 3, sizeof(band->ht_cap.mcs));
		}
		if (index == NL80211_BAND_5GHZ && (caps.present & 2)) {
			band->vht_cap.vht_supported = true;
			band->vht_cap.cap = get_unaligned_le32(caps.vht);
			memcpy(&band->vht_cap.vht_mcs, caps.vht + 4,
			       sizeof(band->vht_cap.vht_mcs));
		}
		if (caps.present & 4) {
			he->has_he = true;
			memcpy(&he->he_cap_elem, caps.he, sizeof(he->he_cap_elem));
			memcpy(&he->he_mcs_nss_supp, caps.he + sizeof(he->he_cap_elem),
			       sizeof(he->he_mcs_nss_supp));
			radio->iftype_data[index].types_mask = BIT(NL80211_IFTYPE_STATION);
			band->iftype_data = &radio->iftype_data[index];
			band->n_iftype_data = 1;
		}
		wiphy->bands[index] = band;
	}
	radio->wiphy = wiphy;
	error = wiphy_register(wiphy);
	if (error)
		goto free_wiphy;
	netdev = alloc_netdev(sizeof(struct centauri_radio *), "wlan%d",
			      NET_NAME_ENUM, ether_setup);
	if (!netdev) {
		error = -ENOMEM;
		goto unregister_wiphy;
	}
	*(struct centauri_radio **)netdev_priv(netdev) = radio;
	radio->wdev.wiphy = wiphy;
	radio->wdev.iftype = NL80211_IFTYPE_STATION;
	radio->wdev.netdev = netdev;
	netdev->ieee80211_ptr = &radio->wdev;
	netdev->netdev_ops = &centauri_radio_net_ops;
	netdev->max_mtu = ETH_DATA_LEN;
	SET_NETDEV_DEV(netdev, &radio->pdev->dev);
	eth_hw_addr_set(netdev, address);
	netif_carrier_off(netdev);
	netif_napi_add(netdev, &radio->napi, centauri_napi_poll);
	radio->netdev = netdev;
	error = register_netdev(netdev);
	if (error) {
		netif_napi_del(&radio->napi);
		radio->netdev = NULL;
		free_netdev(netdev);
		goto unregister_wiphy;
	}
	return 0;
unregister_wiphy:
	wiphy_unregister(wiphy);
free_wiphy:
	wiphy_free(wiphy);
	radio->wiphy = NULL;
	return error;
}

static void centauri_wireless_unregister(struct centauri_radio *radio)
{
	mutex_lock(&radio->state_lock);
	radio->shutting_down = true;
	centauri_scan_cancel(radio);
	centauri_connection_cancel(radio, WLAN_REASON_DEAUTH_LEAVING);
	mutex_unlock(&radio->state_lock);
	cancel_work_sync(&radio->scan_work);
	cancel_delayed_work_sync(&radio->scan_timeout);
	cancel_work_sync(&radio->connect_work);
	cancel_work_sync(&radio->link_work);
	cancel_delayed_work_sync(&radio->connect_timeout);
	kfree_sensitive(radio->connect_params);
	radio->connect_params = NULL;
	if (radio->netdev) {
		unregister_netdev(radio->netdev);
		netif_napi_del(&radio->napi);
		free_netdev(radio->netdev);
		radio->netdev = NULL;
	}
	if (radio->wiphy) {
		wiphy_unregister(radio->wiphy);
		wiphy_free(radio->wiphy);
		radio->wiphy = NULL;
	}
}

static void centauri_radio_work(struct work_struct *work)
{
	struct centauri_radio *radio =
		container_of(work, struct centauri_radio, service_work);
	int basic_done, error = 0;

	/* Acquire the probe's release-store before using initialized queue state. */
	if (!smp_load_acquire(&radio->service_running))
		return;
	mutex_lock(&radio->state_lock);
	if (!READ_ONCE(radio->service_running)) {
		mutex_unlock(&radio->state_lock);
		return;
	}
	basic_done = centauri_wifi_queues_poll(radio->state, CENTAURI_WIFI_SERVICE_BUDGET);
	if (basic_done < 0) {
		error = basic_done;
		goto fault;
	}
	error = READ_ONCE(radio->data_error);
	if (error)
		goto fault;
	mutex_unlock(&radio->state_lock);
	if (basic_done == CENTAURI_WIFI_SERVICE_BUDGET &&
	    READ_ONCE(radio->service_running))
		queue_work(system_dfl_wq, &radio->service_work);
	return;
fault:
	WRITE_ONCE(radio->service_running, false);
	if (error == -EPROTO)
		centauri_connection_cancel(radio, WLAN_REASON_UNSPECIFIED);
	if (radio->netdev) {
		netif_carrier_off(radio->netdev);
		netif_tx_disable(radio->netdev);
	}
	pci_clear_master(radio->pdev);
	mutex_unlock(&radio->state_lock);
	dev_err(&radio->pdev->dev, "Wi-Fi queue service stopped: %d\n", error);
	centauri_reset_request(radio->pdev);
}

/* The Rust worker drains all owned queues, independent of MSI vector number. */
static irqreturn_t centauri_radio_irq(int irq, void *data)
{
	struct centauri_radio *radio = data;

	/* The state and its DMA buffers are live before IRQ dispatch starts. */
	/* Acquire the probe's initialized state before scheduling either owner. */
	if (smp_load_acquire(&radio->service_running)) {
		queue_work(system_dfl_wq, &radio->service_work);
		if (READ_ONCE(radio->napi_enabled))
			napi_schedule_irqoff(&radio->napi);
	}
	return IRQ_HANDLED;
}

int centauri_radio_enable_irqs(void *owner, unsigned int count)
{
	struct centauri_radio *radio = owner;
	int error, i;

	if (radio->vectors)
		return -EBUSY;
	error = pci_alloc_irq_vectors(radio->pdev, count, count, PCI_IRQ_MSI);
	if (error < 0)
		return error;
	radio->vectors = error;
	for (i = 0; i < radio->vectors; i++) {
		error = request_irq(pci_irq_vector(radio->pdev, i),
				    centauri_radio_irq, 0, "centauri-radio", radio);
		if (error)
			return error;
		radio->requested_irqs++;
	}
	return 0;
}

void centauri_radio_enable_dma(void *owner)
{
	struct centauri_radio *radio = owner;

	/* Publish both initialized coherent allocations before firmware can DMA. */
	dma_wmb();
	radio->dma_published = true;
	pci_set_master(radio->pdev);
}

int centauri_radio_config_read(void *owner, u16 offset, u32 *value)
{
	struct centauri_radio *radio = owner;

	if (offset & 3 || offset > PCI_CFG_SPACE_EXP_SIZE - sizeof(*value))
		return -EINVAL;
	return centauri_linux_config(&radio->pdev->dev, offset, value, false);
}

int centauri_radio_config_write(void *owner, u16 offset, u32 value)
{
	struct centauri_radio *radio = owner;

	if (offset & 3 || offset > PCI_CFG_SPACE_EXP_SIZE - sizeof(value))
		return -EINVAL;
	return centauri_linux_config(&radio->pdev->dev, offset, &value, true);
}

static void centauri_radio_free(struct centauri_radio *radio)
{
	bool drained;

	WRITE_ONCE(radio->service_running, false);
	centauri_wireless_unregister(radio);
	/* Stop the firmware interface while DMA still works. The worker shares
	 * this lock; the final IRQ/work drain below also covers previously queued
	 * callbacks which passed the running check before removal started.
	 */
	if (radio->state) {
		int error;

		mutex_lock(&radio->state_lock);
		error = centauri_wifi_interface_stop(radio->state);
		mutex_unlock(&radio->state_lock);
		if (error)
			dev_dbg(&radio->pdev->dev, "interface stop failed: %d\n", error);
	}
	pci_clear_master(radio->pdev);
	drained = pci_wait_for_pending_transaction(radio->pdev);
	for (int i = 0; i < radio->requested_irqs; i++)
		free_irq(pci_irq_vector(radio->pdev, i), radio);
	/* No IRQ can queue work after synchronization. The worker cannot retain
	 * protocol state or coherent pages after this drain completes.
	 */
	cancel_work_sync(&radio->service_work);
	if (radio->data_state)
		centauri_wifi_data_destroy(radio->data_state);
	skb_queue_purge(&radio->tx_queue);
	if (radio->state)
		centauri_wifi_queues_destroy(radio->state);
	if (radio->vectors)
		pci_free_irq_vectors(radio->pdev);
	/* A failed drain is a hardware fault. Keep coherent allocations alive
	 * rather than returning pages the device might still access. Ordinary
	 * teardown frees them below; recovery never adopts these old buffers.
	 */
	if (!drained) {
		dev_err(&radio->pdev->dev, "DMA did not quiesce; coherent buffers retained\n");
		return;
	}
	if (radio->arena)
		dma_free_coherent(&radio->pdev->dev, radio->arena_bytes,
				  radio->arena, radio->arena_dma);
	if (radio->resource)
		dma_free_coherent(&radio->pdev->dev, radio->resource_bytes,
				  radio->resource, radio->resource_dma);
}

static int centauri_pm_resume(struct device *dev);

static int centauri_pm_suspend(struct device *dev, bool system_sleep)
{
	struct pci_dev *pdev = to_pci_dev(dev);
	struct centauri_radio *radio = pci_get_drvdata(pdev);
	u16 pmcsr;
	int error;

	/* Retain the firmware and coherent queues across this function's D3hot
	 * transition. A function requiring a D3hot reset needs a cold-boot path.
	 */
	if (!pdev->pm_cap ||
	    pci_read_config_word(pdev, pdev->pm_cap + PCI_PM_CTRL, &pmcsr) ||
	    !(pmcsr & PCI_PM_CTRL_NO_SOFT_RESET))
		return -EOPNOTSUPP;
	mutex_lock(&radio->state_lock);
	if (radio->pm_suspended) {
		mutex_unlock(&radio->state_lock);
		return 0;
	}
	if (radio->shutting_down || !READ_ONCE(radio->service_running)) {
		mutex_unlock(&radio->state_lock);
		return -ENODEV;
	}
	if (!system_sleep && netif_running(radio->netdev)) {
		mutex_unlock(&radio->state_lock);
		return -EBUSY;
	}
	netif_device_detach(radio->netdev);
	radio->pm_was_up = radio->napi_enabled;
	if (radio->napi_enabled) {
		WRITE_ONCE(radio->napi_enabled, false);
		napi_disable(&radio->napi);
	}
	centauri_scan_cancel(radio);
	centauri_connection_cancel(radio, WLAN_REASON_DEAUTH_LEAVING);
	error = centauri_wifi_interface_stop(radio->state);
	if (!error) {
		centauri_radio_drain_tx(radio);
		WRITE_ONCE(radio->service_running, false);
		radio->pm_suspended = true;
	} else if (radio->pm_was_up) {
		napi_enable(&radio->napi);
		WRITE_ONCE(radio->napi_enabled, true);
	}
	mutex_unlock(&radio->state_lock);
	if (error) {
		netif_device_attach(radio->netdev);
		centauri_reset_request(pdev);
		return error;
	}
	for (int i = 0; i < radio->requested_irqs; i++)
		disable_irq(pci_irq_vector(pdev, i));
	/* Let cancelled connection work release its credential record. No
	 * callback may access the BAR after the PCI core powers the function down.
	 */
	flush_work(&radio->scan_work);
	cancel_delayed_work_sync(&radio->scan_timeout);
	flush_work(&radio->connect_work);
	cancel_delayed_work_sync(&radio->connect_timeout);
	cancel_work_sync(&radio->link_work);
	cancel_work_sync(&radio->service_work);
	/* Keep Bus Master enabled while PF1 remains in D0; clearing BME before
	 * the PCI core transitions the function to D3hot causes post-teardown
	 * N1 firmware DMA aborts (FIRMWARE_STATE=3).
	 */
	return 0;
}

static int centauri_pm_resume(struct device *dev)
{
	struct pci_dev *pdev = to_pci_dev(dev);
	struct centauri_radio *radio = pci_get_drvdata(pdev);
	int error;

	mutex_lock(&radio->state_lock);
	if (!radio->pm_suspended) {
		mutex_unlock(&radio->state_lock);
		return 0;
	}
	/* The PCI core has restored D0, configuration space and MSI state. */
	pci_set_master(pdev);
	error = centauri_wifi_queues_resume(radio->state);
	if (error)
		dev_err(&pdev->dev, "PM resume: queues_resume failed: %d\n", error);
	if (!error && radio->regulatory_pending) {
		error = centauri_wifi_set_country(radio->state, radio->pending_country);
		if (!error) {
			radio->regulatory_pending = false;
			radio->regulatory_failed = false;
		} else {
			dev_err(&pdev->dev, "PM resume: set_country failed: %d\n", error);
		}
	}
	if (error >= 0 && radio->pm_was_up) {
		error = centauri_wifi_interface_start(radio->state, radio->netdev->dev_addr);
		if (error < 0)
			dev_err(&pdev->dev, "PM resume: interface_start failed: %d\n", error);
	}
	if (error >= 0) {
		error = 0;
		if (radio->pm_was_up) {
			napi_enable(&radio->napi);
			WRITE_ONCE(radio->napi_enabled, true);
		}
		/* Publish the retained queue state to the IRQ/worker acquire loads. */
		smp_store_release(&radio->service_running, true);
	}
	radio->pm_was_up = false;
	radio->pm_suspended = false;
	mutex_unlock(&radio->state_lock);
	for (int i = 0; i < radio->requested_irqs; i++)
		enable_irq(pci_irq_vector(pdev, i));
	if (error) {
		centauri_reset_request(pdev);
	} else {
		netif_device_attach(radio->netdev);
		/* The core can skip receive-mode updates while a device is absent.
		 * Accept all groups until its next snapshot rather than dropping a
		 * newly joined group against a pre-suspend address list.
		 */
		spin_lock_bh(&radio->data_lock);
		radio->rx_filter.all = true;
		spin_unlock_bh(&radio->data_lock);
		netif_stop_queue(radio->netdev);
		queue_work(system_dfl_wq, &radio->service_work);
		if (READ_ONCE(radio->napi_enabled))
			napi_schedule(&radio->napi);
	}
	return error;
}

static int __maybe_unused centauri_runtime_suspend(struct device *dev)
{
	return centauri_pm_suspend(dev, false);
}

static int __maybe_unused centauri_system_suspend(struct device *dev)
{
	int ret = centauri_pm_suspend(dev, true);

	if (!ret && pm_suspend_target_state == PM_SUSPEND_TO_IDLE)
		device_set_wakeup_path(dev);
	return ret;
}

static int __maybe_unused centauri_hibernate_freeze(struct device *dev)
{
	/* Hibernation needs coordinated cold restoration of all PCI functions,
	 * rather than retention of this function's live firmware queues.
	 */
	return -EOPNOTSUPP;
}

static const struct dev_pm_ops centauri_radio_pm_ops = {
	.suspend = pm_sleep_ptr(centauri_system_suspend),
	.resume = pm_sleep_ptr(centauri_pm_resume),
	.freeze = pm_sleep_ptr(centauri_hibernate_freeze),
	.thaw = pm_sleep_ptr(centauri_pm_resume),
	RUNTIME_PM_OPS(centauri_runtime_suspend, centauri_pm_resume, NULL)
};

static int centauri_radio_probe(struct pci_dev *pdev,
				const struct pci_device_id *id)
{
	struct centauri_radio *radio;
	struct iommu_domain *domain;
	u8 address[ETH_ALEN];
	int error;

	if (pdev->dev.of_node && !of_device_is_available(pdev->dev.of_node))
		return -ENODEV;
	domain = iommu_get_domain_for_dev(&pdev->dev);
	if (!domain || !iommu_is_dma_domain(domain))
		return dev_err_probe(&pdev->dev, -EOPNOTSUPP,
				     "radio requires a Linux DMA IOMMU domain\n");
	if (!(pci_resource_flags(pdev, 0) & IORESOURCE_MEM) ||
	    pci_resource_len(pdev, 0) < CENTAURI_RADIO_BAR_MIN_SIZE)
		return -EINVAL;
	error = pcim_enable_device(pdev);
	if (error)
		return error;
	pci_clear_master(pdev);
	/* Both the radio resource and IPC arena share a single 32-bit
	 * WIFI_WINDOW_LENGTH span, and the resource requires 32-bit DMA.
	 * Keeping all PF1 allocations under the resource mask guarantees
	 * their combined window cannot overflow u32.
	 */
	error = dma_set_mask_and_coherent(&pdev->dev, centauri_wifi_resource_dma_mask());
	if (error)
		return error;
	radio = devm_kzalloc(&pdev->dev, sizeof(*radio), GFP_KERNEL);
	if (!radio)
		return -ENOMEM;
	radio->pdev = pdev;
	INIT_WORK(&radio->service_work, centauri_radio_work);
	INIT_WORK(&radio->link_work, centauri_radio_link_work);
	skb_queue_head_init(&radio->tx_queue);
	skb_queue_head_init(&radio->rx_batch);
	mutex_init(&radio->state_lock);
	spin_lock_init(&radio->data_lock);
	INIT_WORK(&radio->scan_work, centauri_scan_work);
	INIT_DELAYED_WORK(&radio->scan_timeout, centauri_scan_timeout);
	INIT_WORK(&radio->connect_work, centauri_connect_work);
	INIT_DELAYED_WORK(&radio->connect_timeout, centauri_connect_timeout);
	radio->bar = pcim_iomap_region(pdev, 0, KBUILD_MODNAME);
	if (IS_ERR(radio->bar))
		return PTR_ERR(radio->bar);
	error = centauri_control_copy_radio(pdev, &radio->resource,
					    &radio->resource_dma,
					    &radio->resource_bytes);
	if (error)
		return dev_err_probe(&pdev->dev, error, "radio firmware resource\n");
	radio->arena_bytes = CENTAURI_WIFI_DMA_BYTES + centauri_wifi_data_bytes();
	radio->arena = dma_alloc_coherent(&pdev->dev, radio->arena_bytes,
					  &radio->arena_dma, GFP_KERNEL);
	if (!radio->arena) {
		error = -ENOMEM;
		goto free;
	}
	error = centauri_wifi_start(radio, (void __force *)radio->bar,
				    radio->resource_dma, radio->resource_bytes,
				    radio->arena, radio->arena_dma,
				    radio->arena_bytes);
	if (error)
		goto free;
	error = centauri_wifi_queues_create((void __force *)radio->bar,
					    radio->arena, radio->arena_dma,
					    CENTAURI_WIFI_DMA_BYTES, &radio->state);
	if (error)
		goto free;
	/* Standard firmware MAC properties; no serial or board identity gate.
	 * The independently qualified address-template API also supports a
	 * generated local address when a platform omits its factory property.
	 */
	if (device_get_mac_address(&pdev->dev, (char *)address))
		eth_random_addr(address);
	error = centauri_wifi_interface_start(radio->state, address);
	if (error)
		goto free;
	pci_set_drvdata(pdev, radio);
	/* The shared controller must retain firmware while a runtime function
	 * sleeps. Configure PM and publish service state before exposing the
	 * wiphy/netdev so immediate open/regulatory callbacks never race probe.
	 */
	radio->d3cold_was_disabled = pdev->no_d3cold;
	pci_d3cold_disable(pdev);
	pm_runtime_set_autosuspend_delay(&pdev->dev, 1000);
	pm_runtime_use_autosuspend(&pdev->dev);
	/* Publish initialized radio state before IRQs or cfg80211 callbacks run. */
	smp_store_release(&radio->service_running, true);
	queue_work(system_dfl_wq, &radio->service_work);
	error = centauri_wireless_register(radio, address);
	if (error) {
		pm_runtime_dont_use_autosuspend(&pdev->dev);
		if (!radio->d3cold_was_disabled)
			pci_d3cold_enable(pdev);
		pci_set_drvdata(pdev, NULL);
		goto free;
	}
	pm_runtime_put_noidle(&pdev->dev);
	dev_info(&pdev->dev, "Wi-Fi cfg80211 scan interface registered\n");
	return 0;
free:
	centauri_radio_free(radio);
	if (radio->dma_published)
		centauri_reset_request(pdev);
	return error;
}

static void centauri_radio_remove(struct pci_dev *pdev)
{
	struct centauri_radio *radio = pci_get_drvdata(pdev);

	/* Restore the PCI core's probe reference before its remove epilogue. */
	pm_runtime_get_noresume(&pdev->dev);
	centauri_radio_free(radio);
	pm_runtime_dont_use_autosuspend(&pdev->dev);
	if (!radio->d3cold_was_disabled)
		pci_d3cold_enable(pdev);
	pci_set_drvdata(pdev, NULL);
	centauri_reset_request(pdev);
}

static const struct pci_device_id centauri_radio_ids[] = {
	{ PCI_DEVICE(PCI_VENDOR_ID_APPLE, 0x1902) },
	{}
};
MODULE_DEVICE_TABLE(pci, centauri_radio_ids);

static struct pci_driver centauri_radio_driver = {
	.name = "centauri-radio",
	.id_table = centauri_radio_ids,
	.probe = centauri_radio_probe,
	.remove = centauri_radio_remove,
	.driver.pm = pm_ptr(&centauri_radio_pm_ops),
};

int centauri_radio_register(void)
{
	return pci_register_driver(&centauri_radio_driver);
}

void centauri_radio_unregister(void)
{
	pci_unregister_driver(&centauri_radio_driver);
}
