/* SPDX-License-Identifier: GPL-2.0-only OR MIT */
#ifndef _LINUX_APPLE_DART_H_
#define _LINUX_APPLE_DART_H_

#include <linux/types.h>

struct device;

/* Caller holds client runtime power and has stopped every DMA issuer. */
int apple_dart_retained_streams(struct device *dev, bool enable);
int apple_dart_retained_state(struct device *dev, u32 *enabled);

/* Snapshot the cumulative number of errors on the consumer's DART streams. */
int apple_dart_fault_count(struct device *dev, u64 *count);

#endif
