/* SPDX-License-Identifier: BSD-3-Clause-Clear */
/* Copyright (c) 2026 The Gravity Linux Contributors */
#ifndef __MT7932_FACTORY_H
#define __MT7932_FACTORY_H

#include <linux/types.h>

struct cfg80211_chan_def;
struct ieee80211_channel;
struct mt792x_dev;
int mt7932_factory_prepare(struct mt792x_dev *dev);
int mt7932_factory_upload(struct mt792x_dev *dev);
bool mt7932_factory_operating_supported(const struct cfg80211_chan_def *ch);
bool mt7932_factory_band_channel(const struct ieee80211_channel *channel);
int mt7932_factory_apply_operating(struct mt792x_dev *dev,
				   const struct cfg80211_chan_def *ch,
				   unsigned int epoch);

int mt7932_factory_preload_scan(struct mt792x_dev *dev,
				const struct cfg80211_chan_def *ch,
				unsigned int epoch);
int mt7932_factory_handle_d7(struct mt792x_dev *dev, u32 dbdc_en, u32 band,
			     u32 channel, unsigned int epoch);
#endif
