// SPDX-License-Identifier: GPL-2.0-only

#include <linux/skbuff.h>
#include <linux/netdevice.h>

#ifdef CONFIG_NET
__rust_helper void rust_helper_dev_consume_skb_any(struct sk_buff *skb)
{
	dev_consume_skb_any(skb);
}

__rust_helper void rust_helper_dev_kfree_skb_any_reason(struct sk_buff *skb,
							enum skb_drop_reason reason)
{
	dev_kfree_skb_any_reason(skb, reason);
}

__rust_helper struct sk_buff *rust_helper_alloc_skb(unsigned int size, gfp_t flags)
{
	return alloc_skb(size, flags);
}

__rust_helper void rust_helper_skb_reserve(struct sk_buff *skb, unsigned int len)
{
	skb_reserve(skb, len);
}

__rust_helper void *rust_helper_skb_put_data(struct sk_buff *skb,
					     const void *data, unsigned int len)
{
	return skb_put_data(skb, data, len);
}
#endif
