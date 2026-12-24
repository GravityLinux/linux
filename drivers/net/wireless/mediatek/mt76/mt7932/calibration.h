/* SPDX-License-Identifier: BSD-3-Clause-Clear */
/* Copyright (c) 2026 The Gravity Linux Contributors */
#ifndef __MT7932_CAL_ACK_H
#define __MT7932_CAL_ACK_H

struct mt792x_dev;
struct sk_buff;

/* Ordinary context1 only. Queries and manual context10 have other contracts. */
int mt7932_cal_ack_shape(const void *data, size_t len, bool *final);
int mt7932_cal_ack_init(struct mt792x_dev *dev);
void mt7932_cal_ack_abort(struct mt792x_dev *dev);
int mt7932_cal_ack_new_epoch(struct mt792x_dev *dev);
int mt7932_cal_ack_error(struct mt792x_dev *dev);
int mt7932_cal_ack_prepare(struct mt792x_dev *dev, u8 seq);
void mt7932_cal_ack_sent(struct mt792x_dev *dev, int error);
bool mt7932_cal_ack_parse(struct mt792x_dev *dev, int cmd, struct sk_buff *skb,
			  int seq, int *result);
/* Returns true after consuming or queueing the original skb. */
bool mt7932_cal_ack_rx(struct mt792x_dev *dev, struct sk_buff *skb);
int mt7932_cal_send(struct mt792x_dev *dev, const void *data, size_t len);
#endif
