// SPDX-License-Identifier: GPL-2.0-only

#include <net/cfg80211.h>

#ifdef CONFIG_RUST_CFG80211_ABSTRACTIONS
__rust_helper void rust_helper_cfg80211_connect_bss(struct net_device *dev,
						    const u8 *bssid, struct cfg80211_bss *bss,
						    const u8 *req_ie, size_t req_ie_len,
						    const u8 *resp_ie, size_t resp_ie_len,
						    u16 status, gfp_t flags)
{
	cfg80211_connect_bss(dev, bssid, bss, req_ie, req_ie_len, resp_ie,
			     resp_ie_len, status, flags,
			     NL80211_TIMEOUT_UNSPECIFIED);
}
#endif
