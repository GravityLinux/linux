// SPDX-License-Identifier: GPL-2.0-only

#include <linux/netdevice.h>

#ifdef CONFIG_NET
__rust_helper void rust_helper_skb_set_protocol(struct sk_buff *skb, __be16 protocol)
{
	skb->protocol = protocol;
}

__rust_helper void rust_helper_netif_stop_queue(struct net_device *dev)
{
	netif_stop_queue(dev);
}

__rust_helper void rust_helper_netif_wake_queue(struct net_device *dev)
{
	netif_wake_queue(dev);
}

__rust_helper gro_result_t rust_helper_napi_gro_receive(struct napi_struct *napi,
					       struct sk_buff *skb)
{
	return napi_gro_receive(napi, skb);
}

#endif
