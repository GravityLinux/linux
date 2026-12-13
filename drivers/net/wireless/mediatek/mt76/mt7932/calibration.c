// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Intrinsic context1 D6 results. No RF payload or selector construction. */
#include <linux/slab.h>
#include <linux/unaligned.h>
#include "mt7932.h"
#include "mcu.h"
#include "calibration.h"

struct mt7932_cal_ack {
	spinlock_t lock;
	int error;
	u8 seq;
	bool waiting;
};

/* CAL_ACK_PROTOCOL_BEGIN: also exercised by the host sanitizer test. */
int mt7932_cal_ack_shape(const void *data, size_t len, bool *final)
{
	const u8 *p = data;
	u8 count, index;

	if (len < 4 || p[3] != 1)
		return 0;
	if (len < 20 || get_unaligned_le32(p + 4) != len - 20)
		return -EINVAL;
	count = p[2] >> 4;
	index = p[2] & 15;
	if (p[0] > 3 || !count || index >= count)
		return -EINVAL;
	*final = index == count - 1;
	return 1;
}

static int mt7932_cal_ack_status(const struct sk_buff *skb)
{
	const struct mt76_connac2_mcu_rxd *rxd = (const void *)skb->data;

	if (skb->len != sizeof(*rxd) + 20 ||
	    le16_to_cpu(rxd->pkt_type_id) != MT7932_RUNTIME_PACKET_TYPE ||
	    le16_to_cpu(rxd->len) != skb->len - offsetof(typeof(*rxd), len) ||
	    rxd->eid != MT7932_CMD_PRECAL || rxd->ext_eid || rxd->tlv[3] != 1)
		return -EPROTO;
	return get_unaligned_le32(rxd->tlv + 8) ? -EIO : 0;
}
/* CAL_ACK_PROTOCOL_END */

int mt7932_cal_ack_init(struct mt792x_dev *dev)
{
	struct mt7932_cal_ack *ack;

	ack = devm_kzalloc(dev->mt76.dev, sizeof(*ack), GFP_KERNEL);
	if (!ack)
		return -ENOMEM;
	spin_lock_init(&ack->lock);
	/* Caller has completed WFSYS reset; IRQ/DMA have not been installed. */
	mt7932_priv(dev)->cal_ack = ack;
	return 0;
}

int mt7932_cal_ack_error(struct mt792x_dev *dev)
{
	struct mt7932_cal_ack *ack = mt7932_priv(dev)->cal_ack;

	return ack ? READ_ONCE(ack->error) : -ENODEV;
}

static void mt7932_cal_ack_latch(struct mt7932_cal_ack *ack, int error)
{
	lockdep_assert_held(&ack->lock);
	if (!ack->error)
		WRITE_ONCE(ack->error, error);
}

void mt7932_cal_ack_abort(struct mt792x_dev *dev)
{
	struct mt7932_cal_ack *ack = mt7932_priv(dev)->cal_ack;

	if (!ack)
		return;
	spin_lock_bh(&ack->lock);
	mt7932_cal_ack_latch(ack, -ECANCELED);
	spin_unlock_bh(&ack->lock);
	/* Caller sets MCU_RESET before waking the actual MCU wait predicate. */
}

int mt7932_cal_ack_new_epoch(struct mt792x_dev *dev)
{
	struct mt7932_cal_ack *ack = mt7932_priv(dev)->cal_ack;
	int ret = 0;

	/* Caller joined old RX/TX NAPI, reset WFSYS/DMA successfully, purged
	 * res_q after joining, and joined any old MCU waiter via mcu.mutex.
	 */
	lockdep_assert_held(&dev->mt76.mcu.mutex);
	spin_lock_bh(&ack->lock);
	if (ack->waiting)
		ret = -EBUSY;
	else
		WRITE_ONCE(ack->error, 0);
	spin_unlock_bh(&ack->lock);
	return ret;
}

int mt7932_cal_ack_prepare(struct mt792x_dev *dev, u8 seq)
{
	struct mt7932_cal_ack *ack = mt7932_priv(dev)->cal_ack;
	int ret;

	lockdep_assert_held(&dev->mt76.mcu.mutex);
	if (!ack)
		return -ENODEV;
	spin_lock_bh(&ack->lock);
	ret = ack->error;
	if (!ret && ack->waiting)
		ret = -EBUSY;
	if (!ret) {
		ack->seq = seq;
		ack->waiting = true;
	}
	spin_unlock_bh(&ack->lock);
	return ret;
}

void mt7932_cal_ack_sent(struct mt792x_dev *dev, int error)
{
	struct mt7932_cal_ack *ack = mt7932_priv(dev)->cal_ack;

	if (!error)
		return;
	spin_lock_bh(&ack->lock);
	mt7932_cal_ack_latch(ack, error);
	ack->waiting = false;
	spin_unlock_bh(&ack->lock);
}

bool mt7932_cal_ack_parse(struct mt792x_dev *dev, int cmd, struct sk_buff *skb,
			  int seq, int *result)
{
	struct mt7932_cal_ack *ack = mt7932_priv(dev)->cal_ack;
	const struct mt76_connac2_mcu_rxd *rxd;
	int ret;

	if (cmd != MT7932_CMD_PRECAL || !ack)
		return false;
	spin_lock_bh(&ack->lock);
	if (!ack->waiting || ack->seq != seq) {
		spin_unlock_bh(&ack->lock);
		return false;
	}
	/* Earlier fragment errors can have a different sequence. Read the
	 * sticky result before the generic MCU parser can discard that skb.
	 */
	ret = ack->error;
	if (!ret && !skb)
		ret = -ETIMEDOUT;
	if (!ret) {
		rxd = (const void *)skb->data;
		if (skb->len < sizeof(*rxd) || rxd->seq != seq ||
		    rxd->eid != MT7932_CMD_PRECAL || rxd->ext_eid ||
		    (skb->len >= sizeof(*rxd) + 4 && rxd->tlv[3] != 1))
			ret = -EAGAIN;
		else
			ret = mt7932_cal_ack_status(skb);
	}
	if (ret != -EAGAIN) {
		if (ret)
			mt7932_cal_ack_latch(ack, ret);
		ack->waiting = false;
	}
	spin_unlock_bh(&ack->lock);
	*result = ret;
	return true;
}

bool mt7932_cal_ack_rx(struct mt792x_dev *dev, struct sk_buff *skb)
{
	struct mt7932_cal_ack *ack = mt7932_priv(dev)->cal_ack;
	const struct mt76_connac2_mcu_rxd *rxd = (const void *)skb->data;
	bool forward;
	int ret;

	if (!ack || skb->len < sizeof(*rxd) ||
	    le16_to_cpu(rxd->pkt_type_id) != MT7932_RUNTIME_PACKET_TYPE ||
	    rxd->eid != MT7932_CMD_PRECAL || rxd->ext_eid)
		return false;
	spin_lock_bh(&ack->lock);
	/* Query contexts0/2 (and manual10) are not APPLY status. A truncated
	 * owned result cannot identify a query and fails the owned wait closed.
	 */
	if (skb->len >= sizeof(*rxd) + 4 ?
		    rxd->tlv[3] != 1 :
		    !ack->waiting || rxd->seq != ack->seq) {
		spin_unlock_bh(&ack->lock);
		return false;
	}
	ret = mt7932_cal_ack_status(skb);
	if (ret)
		mt7932_cal_ack_latch(ack, ret);
	forward = ack->waiting && (ret || rxd->seq == ack->seq);
	spin_unlock_bh(&ack->lock);
	/* Real skb makes mt76_mcu_get_response's wait predicate true. Outside
	 * an owned wait, consume APPLY status without poisoning another command.
	 * A late success alone is harmless and does not clear a sticky error.
	 */
	if (forward)
		mt76_mcu_rx_event(&dev->mt76, skb);
	else
		dev_kfree_skb(skb);
	return true;
}

int mt7932_cal_send(struct mt792x_dev *dev, const void *data, size_t len)
{
	bool final;
	int ret;

	ret = mt7932_cal_ack_shape(data, len, &final);
	if (ret <= 0)
		return ret ?: -EOPNOTSUPP;
	ret = mt7932_cal_ack_error(dev);
	if (ret)
		return ret;
	ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_PRECAL, data, len,
				final);
	if (ret)
		return ret;
	/* This observes errors received so far, not a proof that firmware
	 * serializes every earlier fragment result before final success.
	 */
	return mt7932_cal_ack_error(dev);
}
