// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Original per-radio factory objects, without a channel-specific replay map. */
#include <linux/firmware.h>
#include <linux/slab.h>
#include <linux/unaligned.h>
#include "mt7932.h"
#include "eeprom.h"
#include "station.h"
#include "mcu.h"

#define MT7932_OCA2_VERSION 12
#define MT7932_OCA2_HEADER_BYTES 16
#define MT7932_OCA2_ENTRY_BYTES 20
#define MT7932_OCA2_SECTION_HEADER_BYTES 8
#define MT7932_OCA2_MAX_SECTIONS 1024
#define MT7932_OCA2_MAX_BYTES (400 * 1024)
#define MT7932_WCAL_VERSION 1
#define MT7932_WCAL_MAX_BYTES 1024
#define MT7932_FACTORY_STARTUP_RECORDS 21
#define MT7932_FACTORY_MAX_RF_BYTES 1080
#define MT7932_FACTORY_STARTUP_OPERATION 0xff
#define MT7932_FACTORY_ENABLE_6GHZ_SCAN 1
#define MT7932_FACTORY_GROUP_BASE 0x2000
#define MT7932_FACTORY_GROUP_COUNT 35
#define MT7932_FACTORY_GROUP_BLOCKS 2
#define MT7932_FACTORY_GROUP0_BYTES 792
#define MT7932_FACTORY_GROUP_BYTES 1080
#define MT7932_FACTORY_FAMILY_MASK 0xf000
#define MT7932_FACTORY_INFO_FAMILY 0x4000
#define MT7932_FACTORY_DPD_FAMILY 0x3000
#define MT7932_FACTORY_INFO_PREFIX_BYTES 4
#define MT7932_FACTORY_INFO_BYTES 16
#define MT7932_FACTORY_DPD_PREFIX_BYTES 8
#define MT7932_FACTORY_DPD_BYTES 604
#define MT7932_FACTORY_2G_SELECTOR_BAND 0
#define MT7932_FACTORY_5G_SELECTOR_BAND 0x1000
#define MT7932_FACTORY_6G_SELECTOR_BAND 0x2000
#define MT7932_FACTORY_FIRST_WIDE_GROUP 24
#define MT7932_FACTORY_FIRST_5G_MHZ 5170
#define MT7932_FACTORY_DPD_APPLY BIT(31)
#define MT7932_FACTORY_OPERATING_CENTER_SHIFT 17
#define MT7932_FACTORY_DPD_STA BIT(25)
#define MT7932_FACTORY_GROUP_PRELOAD BIT(26)
#define MT7932_FACTORY_DPD_LANE0 BIT(24)
#define MT7932_FACTORY_DPD_LANE1 (BIT(24) | BIT(28))
#define MT7932_FACTORY_OPERATING_RECORDS 7
#define MT7932_FACTORY_OPERATING_STA 0
#define MT7932_FACTORY_OPERATING_MANUAL 3
#define MT7932_FACTORY_CONTEXT_RESULT 1
#define MT7932_FACTORY_FRAGMENT_COUNT_SHIFT 4
#define MT7932_FACTORY_CONTEXT_SHIFT 8

/* FACTORY_LAYOUT_BEGIN */
enum mt7932_factory_class {
	MT7932_FACTORY_STATIC = 0,
	MT7932_FACTORY_GROUP = 1,
	MT7932_FACTORY_DPD = 2,
	MT7932_FACTORY_INFO = 3,
};

struct mt7932_factory_record {
	const u8 *data;
	u16 len, id;
	u8 class;
	u32 selector;
	__le32 frequency, control;
};

struct mt7932_factory {
	const struct firmware *oca2;
	const struct firmware *wcal;
	u16 sections;
	struct mt7932_factory_record startup[MT7932_FACTORY_STARTUP_RECORDS];
};

/* Source section, full section length, offset, RF length, firmware ID,
 * class and selector for the qualified startup profile. This describes the
 * wire conversion; all RF bytes come from this radio's factory objects.
 * Operating-channel groups and DPD selection are a separate protocol.
 */
struct mt7932_factory_chunk {
	u16 section, section_bytes, offset, len, id;
	u8 class;
	u32 selector;
};

static const struct mt7932_factory_chunk mt7932_factory_startup[] = {
	{ 0x1001, 328, 0, 328, 0x130, MT7932_FACTORY_STATIC, 0 },
	{ 0x1002, 20, 0, 20, 0x131, MT7932_FACTORY_STATIC, 0 },
	{ 0x1003, 20, 0, 20, 0x132, MT7932_FACTORY_STATIC, 0 },
	{ 0x1011, 336, 0, 336, 0x120, MT7932_FACTORY_STATIC, 1 },
	{ 0x1012, 320, 0, 320, 0x121, MT7932_FACTORY_STATIC, 1 },
	{ 0x1021, 336, 0, 336, 0x120, MT7932_FACTORY_STATIC, 2 },
	{ 0x1022, 600, 0, 600, 0x121, MT7932_FACTORY_STATIC, 2 },
	{ 0x2000, 1584, 0, 792, 0x120, MT7932_FACTORY_GROUP, 0 },
	{ 0x2000, 1584, 792, 792, 0x121, MT7932_FACTORY_GROUP, 0 },
	{ 0x2080, 712, 0, 712, 0x110, MT7932_FACTORY_GROUP, 0x00010000 },
	{ 0x2008, 2160, 0, 1080, 0x120, MT7932_FACTORY_GROUP, 8 },
	{ 0x2008, 2160, 1080, 1080, 0x121, MT7932_FACTORY_GROUP, 8 },
	{ 0x2010, 2160, 0, 1080, 0x120, MT7932_FACTORY_GROUP, 16 },
	{ 0x2010, 2160, 1080, 1080, 0x121, MT7932_FACTORY_GROUP, 16 },
	{ 0x2000, 1584, 0, 792, 0x120, MT7932_FACTORY_GROUP, 0x10000000 },
	{ 0x2000, 1584, 792, 792, 0x121, MT7932_FACTORY_GROUP, 0x10000000 },
	{ 0x4006, 20, 0, 16, 0x110, MT7932_FACTORY_INFO, 0x10000006 },
	{ 0x3086, 2448, 0, 604, 0x110, MT7932_FACTORY_DPD, 0x100d0006 },
	{ 0x3006, 4896, 0, 604, 0x130, MT7932_FACTORY_DPD, 0x100c0006 },
	{ 0x3006, 4896, 612, 604, 0x131, MT7932_FACTORY_DPD, 0x100c0006 },
	{ 0x3006, 4896, 1224, 604, 0x132, MT7932_FACTORY_DPD, 0x100c0006 },
};
static_assert(ARRAY_SIZE(mt7932_factory_startup) ==
	      MT7932_FACTORY_STARTUP_RECORDS);
/* FACTORY_LAYOUT_END */

/* OCA2_PARSE_BEGIN: also exercise this implementation in host tests. */
static int mt7932_oca2_validate(const u8 *data, size_t size, u16 *sections)
{
	u32 header, offset, length, sum;
	size_t expected, j;
	u16 count, id, i, previous;
	const u8 *entry, *body;

	if (!data || size < MT7932_OCA2_HEADER_BYTES ||
	    size > MT7932_OCA2_MAX_BYTES || memcmp(data, "BLOB", 4))
		return -EINVAL;
	header = get_unaligned_be32(data + 4);
	count = get_unaligned_be16(data + 10);
	if (get_unaligned_be16(data + 8) != MT7932_OCA2_VERSION || !count ||
	    count > MT7932_OCA2_MAX_SECTIONS || get_unaligned_be32(data + 12) ||
	    header != MT7932_OCA2_HEADER_BYTES +
			      count * MT7932_OCA2_ENTRY_BYTES ||
	    header > size)
		return -EINVAL;

	expected = header;
	for (i = 0; i < count; i++) {
		entry = data + MT7932_OCA2_HEADER_BYTES +
			i * MT7932_OCA2_ENTRY_BYTES;
		id = get_unaligned_be16(entry);
		offset = get_unaligned_be32(entry + 4);
		length = get_unaligned_be32(entry + 8);
		if (get_unaligned_be16(entry + 2) != MT7932_OCA2_VERSION ||
		    get_unaligned_be32(entry + 16) || offset != expected ||
		    length < MT7932_OCA2_SECTION_HEADER_BYTES ||
		    length > size - expected)
			return -EINVAL;
		/* IDs need not be sorted; duplicate objects are ambiguous. */
		for (previous = 0; previous < i; previous++)
			if (id == get_unaligned_be16(
					  data + MT7932_OCA2_HEADER_BYTES +
					  previous * MT7932_OCA2_ENTRY_BYTES))
				return -EINVAL;
		body = data + offset;
		if (get_unaligned_be16(body) != id ||
		    get_unaligned_be16(body + 2) != MT7932_OCA2_VERSION ||
		    get_unaligned_be32(body + 4) != length)
			return -EINVAL;
		sum = 0;
		for (j = 0; j < length; j++)
			sum += body[j];
		if (get_unaligned_be32(entry + 12) != sum)
			return -EINVAL;
		expected += length;
	}
	if (expected != size)
		return -EINVAL;
	*sections = count;
	return 0;
}

/* WCAL_PARSE_BEGIN: the section payloads remain opaque calibration data. */
struct mt7932_wcal_header {
	u8 magic[4];
	__le32 bytes;
	__le16 version, count;
	__le32 reserved;
} __packed;

struct mt7932_wcal_entry {
	__le16 id, version;
	__le32 offset, bytes, checksum, reserved;
} __packed;

struct mt7932_wcal_section {
	__le16 id, version;
	__le32 bytes;
} __packed;

static_assert(sizeof(struct mt7932_wcal_header) == 16);
static_assert(sizeof(struct mt7932_wcal_entry) == 20);
static_assert(sizeof(struct mt7932_wcal_section) == 8);
static_assert(offsetof(struct mt7932_wcal_header, count) == 10);
static_assert(offsetof(struct mt7932_wcal_entry, offset) == 4);
static_assert(offsetof(struct mt7932_wcal_entry, checksum) == 12);

static int mt7932_wcal_validate(const u8 *data, size_t size)
{
	const struct mt7932_wcal_header *header = (const void *)data;
	const struct mt7932_wcal_entry *entries;
	size_t expected, j;
	u16 count, id, i, previous;

	if (!data || size < sizeof(*header) || size > MT7932_WCAL_MAX_BYTES ||
	    memcmp(header->magic, "BLOB", sizeof(header->magic)))
		return -EINVAL;
	count = get_unaligned_le16(&header->count);
	if (get_unaligned_le16(&header->version) != MT7932_WCAL_VERSION ||
	    !count || count > (size - sizeof(*header)) / sizeof(*entries) ||
	    get_unaligned_le32(&header->reserved))
		return -EINVAL;
	expected = sizeof(*header) + count * sizeof(*entries);
	if (get_unaligned_le32(&header->bytes) != expected)
		return -EINVAL;

	entries = (const void *)(data + sizeof(*header));
	for (i = 0; i < count; i++) {
		const struct mt7932_wcal_entry *entry = &entries[i];
		const struct mt7932_wcal_section *section;
		u32 length = get_unaligned_le32(&entry->bytes);
		u32 sum = 0;
		const u8 *body;

		id = get_unaligned_le16(&entry->id);
		if (get_unaligned_le16(&entry->version) !=
			    MT7932_WCAL_VERSION ||
		    get_unaligned_le32(&entry->reserved) ||
		    get_unaligned_le32(&entry->offset) != expected ||
		    length < sizeof(*section) || length > size - expected)
			return -EINVAL;
		for (previous = 0; previous < i; previous++)
			if (id == get_unaligned_le16(&entries[previous].id))
				return -EINVAL;
		body = data + expected;
		section = (const void *)body;
		if (get_unaligned_le16(&section->id) != id ||
		    get_unaligned_le16(&section->version) !=
			    MT7932_WCAL_VERSION ||
		    get_unaligned_le32(&section->bytes) != length)
			return -EINVAL;
		for (j = 0; j < length; j++)
			sum += body[j];
		if (get_unaligned_le32(&entry->checksum) != sum)
			return -EINVAL;
		expected += length;
	}
	return expected == size ? 0 : -EINVAL;
}
/* WCAL_PARSE_END */
/* OCA2_PARSE_END */

/* FACTORY_PLAN_BEGIN */
static int mt7932_factory_plan(struct mt7932_factory *factory)
{
	const u8 *data = factory->oca2->data;
	unsigned int i, j;

	/* Validate every required section before submitting any RF command. */
	for (i = 0; i < ARRAY_SIZE(mt7932_factory_startup); i++) {
		const struct mt7932_factory_chunk *chunk =
			&mt7932_factory_startup[i];
		struct mt7932_factory_record *record = &factory->startup[i];
		unsigned int prefix = chunk->class == MT7932_FACTORY_DPD  ? 8 :
				      chunk->class == MT7932_FACTORY_INFO ? 4 :
									    0;
		const u8 *entry, *body = NULL;
		u32 length;

		for (j = 0; j < factory->sections; j++) {
			entry = data + MT7932_OCA2_HEADER_BYTES +
				j * MT7932_OCA2_ENTRY_BYTES;
			if (get_unaligned_be16(entry) != chunk->section)
				continue;
			length = get_unaligned_be32(entry + 8) -
				 MT7932_OCA2_SECTION_HEADER_BYTES;
			if (length != chunk->section_bytes ||
			    chunk->offset > length ||
			    prefix + chunk->len > length - chunk->offset ||
			    chunk->len > MT7932_FACTORY_MAX_RF_BYTES)
				return -EINVAL;
			body = data + get_unaligned_be32(entry + 4) +
			       MT7932_OCA2_SECTION_HEADER_BYTES + chunk->offset;
			break;
		}
		if (!body)
			return -ENOENT;
		record->class = chunk->class;
		record->id = chunk->id;
		record->len = chunk->len;
		record->selector = chunk->selector;
		record->frequency = 0;
		record->control = 0;
		if (prefix)
			memcpy(&record->frequency, body,
			       sizeof(record->frequency));
		if (prefix == 8)
			memcpy(&record->control, body + 4,
			       sizeof(record->control));
		record->data = body + prefix;
	}
	return 0;
}

static size_t mt7932_factory_encode(const struct mt7932_factory_record *source,
				    struct mt7932_cal_record *record)
{
	record->class = source->class;
	record->operation = MT7932_FACTORY_STARTUP_OPERATION;
	record->id = cpu_to_le16(source->id);
	record->len = cpu_to_le32(source->len);
	record->selector = cpu_to_le32(source->selector);
	record->frequency = source->frequency;
	record->control = source->control;
	memcpy(record->data, source->data, source->len);
	return sizeof(*record) + source->len;
}
/* FACTORY_PLAN_END */

int mt7932_factory_upload(struct mt792x_dev *dev)
{
	struct mt7932_factory *factory = mt7932_priv(dev)->factory;
	u8 buffer[sizeof(struct mt7932_cal_record) +
		  MT7932_FACTORY_MAX_RF_BYTES];
	struct mt7932_cal_ext_fragment *overlay = (void *)buffer;
	struct mt7932_cal_record *record = (void *)buffer;
	u8 enable_scan = MT7932_FACTORY_ENABLE_6GHZ_SCAN;
	size_t length;
	unsigned int i;
	int ret;

	if (!factory)
		return -ENOENT;
	ret = mt76_mcu_send_msg(&dev->mt76, MT7932_CMD_CAL_D7, &enable_scan,
				sizeof(enable_scan), false);
	if (ret)
		return ret;
	overlay->type = MT7932_CAL_EXT_FRAGMENT;
	overlay->reserved = 0;
	overlay->len = cpu_to_le16(factory->wcal->size);
	memcpy(overlay->data, factory->wcal->data, factory->wcal->size);
	ret = mt76_mcu_send_msg(&dev->mt76,
				MT7932_CMD_CAL_EXT_21 | __MCU_CMD_FIELD_QUERY,
				overlay, sizeof(*overlay) + factory->wcal->size,
				true);
	if (ret)
		return ret;
	for (i = 0; i < ARRAY_SIZE(factory->startup); i++) {
		length = mt7932_factory_encode(&factory->startup[i], record);
		ret = mt7932_cal_send(dev, record, length);
		if (ret)
			return ret;
	}
	return 0;
}

static void mt7932_factory_release(void *data)
{
	struct mt7932_factory *factory = data;

	release_firmware(factory->wcal);
	release_firmware(factory->oca2);
	kfree(factory);
}

int mt7932_factory_prepare(struct mt792x_dev *dev)
{
	struct mt7932_factory *factory;
	char name[80];
	int ret;

	if (mt7932_priv(dev)->factory)
		return 0;
	factory = kzalloc(sizeof(*factory), GFP_KERNEL);
	if (!factory)
		return -ENOMEM;
	snprintf(name, sizeof(name), "mediatek/mt7932/oca2-%pm.bin",
		 dev->mphy.macaddr);
	ret = request_firmware_direct(&factory->oca2, name, dev->mt76.dev);

	if (ret)
		goto fail;
	ret = mt7932_oca2_validate(factory->oca2->data, factory->oca2->size,
				   &factory->sections);
	if (ret)
		goto fail;
	snprintf(name, sizeof(name), "mediatek/mt7932/wcal-%pm.bin",
		 dev->mphy.macaddr);
	ret = request_firmware_direct(&factory->wcal, name, dev->mt76.dev);
	if (ret)
		goto fail;
	ret = mt7932_wcal_validate(factory->wcal->data, factory->wcal->size);
	if (ret)
		goto fail;
	ret = mt7932_factory_plan(factory);
	if (ret)
		goto fail;
	ret = devm_add_action_or_reset(dev->mt76.dev, mt7932_factory_release,
				       factory);
	if (ret)
		return ret;
	mt7932_priv(dev)->factory = factory;
	return 0;
fail:
	mt7932_factory_release(factory);
	return ret;
}

/* FACTORY_LOOKUP_BEGIN: opaque objects; no channel or wire-phase policy. */
struct mt7932_factory_slice {
	const u8 *data;
	u16 len;
	u32 control;
};

/* The caller supplies a normal group and block, not a packed wire selector.
 * In particular, the special startup group 2080 is not normal group zero.
 */
static int mt7932_factory_group(struct mt7932_factory *factory,
				unsigned int group, unsigned int block,
				struct mt7932_factory_slice *result)
{
	unsigned int bytes, i;

	if (group >= MT7932_FACTORY_GROUP_COUNT ||
	    block >= MT7932_FACTORY_GROUP_BLOCKS)
		return -EINVAL;
	bytes = group ? MT7932_FACTORY_GROUP_BYTES :
			MT7932_FACTORY_GROUP0_BYTES;
	for (i = 0; i < factory->sections; i++) {
		const u8 *entry = factory->oca2->data +
				  MT7932_OCA2_HEADER_BYTES +
				  i * MT7932_OCA2_ENTRY_BYTES;

		if (get_unaligned_be16(entry) !=
		    MT7932_FACTORY_GROUP_BASE + group)
			continue;
		if (get_unaligned_be32(entry + 8) !=
		    MT7932_OCA2_SECTION_HEADER_BYTES +
			    MT7932_FACTORY_GROUP_BLOCKS * bytes)
			return -EINVAL;
		*result = (struct mt7932_factory_slice){
			.data = factory->oca2->data +
				get_unaligned_be32(entry + 4) +
				MT7932_OCA2_SECTION_HEADER_BYTES +
				block * bytes,
			.len = bytes,
		};
		return 0;
	}
	return -ENOENT;
}

/* The container has already passed mt7932_oca2_validate(). Full frequency
 * and control words are factory keys, including their high bits. INFO has
 * no control prefix. A duplicate key is ambiguous even if RF bytes agree.
 * A NULL control selects a unique frequency and retains its control word.
 * This lookup does not infer a class, group, phase, or complementary lane.
 */
static int mt7932_factory_find(struct mt7932_factory *factory, u8 class,
			       u32 frequency, const u32 *control,
			       struct mt7932_factory_slice *result)
{
	struct mt7932_factory_slice match = {};
	unsigned int family, prefix, bytes, i;

	switch (class) {
	case MT7932_FACTORY_INFO:
		if (control && *control)
			return -EINVAL;
		family = MT7932_FACTORY_INFO_FAMILY;
		prefix = MT7932_FACTORY_INFO_PREFIX_BYTES;
		bytes = MT7932_FACTORY_INFO_BYTES;
		break;
	case MT7932_FACTORY_DPD:
		family = MT7932_FACTORY_DPD_FAMILY;
		prefix = MT7932_FACTORY_DPD_PREFIX_BYTES;
		bytes = MT7932_FACTORY_DPD_BYTES;
		break;
	default:
		return -EINVAL;
	}

	for (i = 0; i < factory->sections; i++) {
		const u8 *entry = factory->oca2->data +
				  MT7932_OCA2_HEADER_BYTES +
				  i * MT7932_OCA2_ENTRY_BYTES;
		const u8 *body;
		unsigned int length, offset, lanes;

		if ((get_unaligned_be16(entry) & MT7932_FACTORY_FAMILY_MASK) !=
		    family)
			continue;
		length = get_unaligned_be32(entry + 8) -
			 MT7932_OCA2_SECTION_HEADER_BYTES;
		if (length % (prefix + bytes))
			return -EINVAL;
		lanes = length / (prefix + bytes);
		if (class == MT7932_FACTORY_INFO ?
			    lanes != 1 :
			    lanes != 2 && lanes != 4 && lanes != 8)
			return -EINVAL;
		body = factory->oca2->data + get_unaligned_be32(entry + 4) +
		       MT7932_OCA2_SECTION_HEADER_BYTES;
		for (offset = 0; offset < length; offset += prefix + bytes) {
			const u8 *lane = body + offset;

			if (get_unaligned_le32(lane) != frequency ||
			    (class == MT7932_FACTORY_DPD && control &&
			     get_unaligned_le32(lane + sizeof(__le32)) !=
				     *control))
				continue;
			if (match.data)
				return -EINVAL;
			match.data = lane + prefix;
			match.len = bytes;
			match.control = class == MT7932_FACTORY_DPD ?
						get_unaligned_le32(
							lane + sizeof(__le32)) :
						0;
		}
	}
	if (!match.data)
		return -ENOENT;
	*result = match;
	return 0;
}
static int mt7932_factory_lookup(struct mt7932_factory *factory, u8 class,
				 u32 frequency, u32 control,
				 struct mt7932_factory_slice *result)
{
	return mt7932_factory_find(factory, class, frequency, &control, result);
}
/* FACTORY_LOOKUP_END */

struct mt7932_factory_operating_profile {
	enum nl80211_chan_width width;
	u8 primary, center;
	u8 operation;
	u8 group, preload_group, preload_center;
	u16 selector_band;
	u32 frequency, dpd_frequency;
};

/* RF calibration groups are shared by the 5 and 6 GHz channel namespaces.
 * The separate 160 MHz bank is keyed by exact center frequency.
 */
static const u16 mt7932_factory_group_limits[] = {
	5250, 5330, 5490, 5570, 5650, 5734, 5815, 5925, 6025, 6105, 6185, 6265,
	6345, 6425, 6505, 6585, 6665, 6745, 6825, 6905, 6985, 7065, 7125,
};
static const u16 mt7932_factory_wide_centers[] = {
	5250, 5410, 5570, 5815, 6025, 6185, 6345, 6505, 6665, 6825, 6985,
};

static int mt7932_factory_channel_group(int frequency,
					enum nl80211_chan_width width)
{
	unsigned int i;

	if (width == NL80211_CHAN_WIDTH_160) {
		for (i = 0; i < ARRAY_SIZE(mt7932_factory_wide_centers); i++)
			if (frequency == mt7932_factory_wide_centers[i])
				return MT7932_FACTORY_FIRST_WIDE_GROUP + i;
		return -EOPNOTSUPP;
	}
	if (frequency < MT7932_FACTORY_FIRST_5G_MHZ)
		return -EOPNOTSUPP;
	for (i = 0; i < ARRAY_SIZE(mt7932_factory_group_limits); i++)
		if (frequency <= mt7932_factory_group_limits[i])
			return i + 1;
	return -EOPNOTSUPP;
}

static int mt7932_factory_grid_center(const struct cfg80211_chan_def *ch,
				      enum nl80211_chan_width width)
{
	static const struct {
		u8 first, last;
	} regions[] = {
		{ 36, 64 },
		{ 100, 144 },
		{ 149, 181 },
	};
	unsigned int primary = ch->chan->hw_value;
	unsigned int first = 0, last = 0, count, block, i;
	int mhz = nl80211_chan_width_to_mhz(width);

	if (mhz != 20 && mhz != 40 && mhz != 80 && mhz != 160)
		return -EOPNOTSUPP;
	if (ch->chan->band == NL80211_BAND_2GHZ)
		return mhz == 20 && primary >= 1 && primary <= 13 ?
			       ch->chan->center_freq :
			       -EOPNOTSUPP;
	if (ch->chan->band == NL80211_BAND_6GHZ) {
		if (primary == 2)
			return mhz == 20 ? ch->chan->center_freq : -EOPNOTSUPP;
		first = 1;
		last = 233;
	} else {
		for (i = 0; i < ARRAY_SIZE(regions); i++)
			if (primary >= regions[i].first &&
			    primary <= regions[i].last) {
				first = regions[i].first;
				last = regions[i].last;
				break;
			}
	}
	if (!first || primary < first || (primary - first) % 4)
		return -EOPNOTSUPP;
	count = mhz / 20;
	block = first + ((primary - first) / (4 * count)) * (4 * count);
	if (block + 4 * (count - 1) > last)
		return -EOPNOTSUPP;
	return ieee80211_channel_to_frequency(block + 2 * (count - 1),
					      ch->chan->band);
}

static int mt7932_factory_dpd_frequency(const struct cfg80211_chan_def *ch,
					enum nl80211_chan_width width)
{
	/* Unpaired 20 MHz edge channels borrow the adjacent 40 MHz DPD bank:
	 * 6 GHz ch 233 -> ch 227, 5 GHz ch 181 -> ch 175. 6 GHz ch 2 has its
	 * own direct 20 MHz DPD bank without remapping.
	 */
	if (ch->chan->band == NL80211_BAND_6GHZ) {
		if (ch->chan->hw_value == 2)
			return ch->chan->center_freq;
		if (ch->chan->hw_value == 233)
			return ieee80211_channel_to_frequency(
				227, NL80211_BAND_6GHZ);
	} else if (ch->chan->band == NL80211_BAND_5GHZ &&
		   ch->chan->hw_value == 181) {
		return ieee80211_channel_to_frequency(175, NL80211_BAND_5GHZ);
	}

	/* 2.4 GHz has a DPD bank for each primary. In 5/6 GHz a 20 MHz
	 * operating plan uses its containing 40 MHz DPD bank.
	 */
	return mt7932_factory_grid_center(
		ch, width == NL80211_CHAN_WIDTH_20 &&
				    ch->chan->band != NL80211_BAND_2GHZ ?
			    NL80211_CHAN_WIDTH_40 :
			    width);
}

static bool
mt7932_factory_profile(const struct cfg80211_chan_def *ch,
		       struct mt7932_factory_operating_profile *profile)
{
	enum nl80211_chan_width width = ch->width;
	int center, group, dpd_frequency;

	if (!ch->chan ||
	    (ch->chan->band != NL80211_BAND_2GHZ &&
	     ch->chan->band != NL80211_BAND_5GHZ &&
	     ch->chan->band != NL80211_BAND_6GHZ) ||
	    ch->center_freq2 || ch->freq1_offset || ch->chan->freq_offset ||
	    ch->punctured || !cfg80211_chandef_valid(ch))
		return false;
	if (ieee80211_channel_to_frequency(ch->chan->hw_value,
					   ch->chan->band) !=
	    ch->chan->center_freq)
		return false;
	if (width == NL80211_CHAN_WIDTH_20_NOHT)
		width = NL80211_CHAN_WIDTH_20;
	if (width != NL80211_CHAN_WIDTH_20 && width != NL80211_CHAN_WIDTH_40 &&
	    width != NL80211_CHAN_WIDTH_80 && width != NL80211_CHAN_WIDTH_160)
		return false;
	center = mt7932_factory_grid_center(ch, width);
	if (center < 0 || (u32)center != ch->center_freq1)
		return false;
	group = ch->chan->band == NL80211_BAND_2GHZ ?
			0 :
			mt7932_factory_channel_group(ch->center_freq1, width);
	dpd_frequency = mt7932_factory_dpd_frequency(ch, width);
	if (group < 0 || dpd_frequency < 0)
		return false;
	*profile = (struct mt7932_factory_operating_profile){
		.width = width,
		.primary = ch->chan->hw_value,
		.center = ieee80211_frequency_to_channel(ch->center_freq1),
		.operation = width == NL80211_CHAN_WIDTH_20 ||
					     width == NL80211_CHAN_WIDTH_40 ?
				     MT7932_FACTORY_OPERATING_MANUAL :
				     MT7932_FACTORY_OPERATING_STA,
		.group = group,
		.selector_band = ch->chan->band == NL80211_BAND_2GHZ ?
					 MT7932_FACTORY_2G_SELECTOR_BAND :
				 ch->chan->band == NL80211_BAND_5GHZ ?
					 MT7932_FACTORY_5G_SELECTOR_BAND :
					 MT7932_FACTORY_6G_SELECTOR_BAND,
		.frequency = ch->center_freq1 * 1000,
		.dpd_frequency = dpd_frequency * 1000,
	};
	if (width == NL80211_CHAN_WIDTH_80 || width == NL80211_CHAN_WIDTH_160) {
		profile->preload_group = group;
		profile->preload_center = profile->center;
	}
	return true;
}

bool mt7932_factory_operating_supported(const struct cfg80211_chan_def *ch)
{
	struct mt7932_factory_operating_profile profile;

	return mt7932_factory_profile(ch, &profile);
}

bool mt7932_factory_band_channel(const struct ieee80211_channel *channel)
{
	struct cfg80211_chan_def ch;
	struct ieee80211_channel primary = *channel;

	cfg80211_chandef_create(&ch, &primary, NL80211_CHAN_NO_HT);
	return mt7932_factory_operating_supported(&ch);
}

static int mt7932_factory_plan_operating(
	struct mt7932_factory *factory,
	const struct mt7932_factory_operating_profile *profile,
	struct mt7932_factory_record *records, u8 context, u32 dbdc_en,
	bool dpd_apply)
{
	static const u32 dpd_flags[] = { MT7932_FACTORY_DPD_LANE0,
					 MT7932_FACTORY_DPD_LANE1 };
	unsigned int group_records, i;
	u32 frequency, dpd_frequency, selector, dbdc_bit = (dbdc_en ? BIT(16) : 0);

	frequency = profile->frequency;
	dpd_frequency = profile->dpd_frequency;
	selector = dbdc_bit | profile->selector_band |
		   ((u32)profile->center << MT7932_FACTORY_OPERATING_CENTER_SHIFT) |
		   ieee80211_frequency_to_channel(dpd_frequency / 1000);
	if (dpd_apply)
		selector |= MT7932_FACTORY_DPD_APPLY;
	if (profile->operation == MT7932_FACTORY_OPERATING_STA)
		selector |= MT7932_FACTORY_DPD_STA;
	group_records =
		MT7932_FACTORY_GROUP_BLOCKS * (profile->preload_center ? 2 : 1);
	for (i = 0; i < group_records + 1 + ARRAY_SIZE(dpd_flags); i++) {
		struct mt7932_factory_record r = {};
		struct mt7932_factory_slice body;
		unsigned int count, index;
		int ret;

		if (i < group_records) {
			bool preload = profile->preload_center &&
				       i < MT7932_FACTORY_GROUP_BLOCKS;
			u8 group = preload ? profile->preload_group :
					     profile->group;

			r.class = MT7932_FACTORY_GROUP;
			r.selector = dbdc_bit | group;
			if (preload)
				r.selector |=
					MT7932_FACTORY_GROUP_PRELOAD |
					((u32)profile->preload_center
					 << MT7932_FACTORY_OPERATING_CENTER_SHIFT);
			index = i % MT7932_FACTORY_GROUP_BLOCKS;
			count = MT7932_FACTORY_GROUP_BLOCKS;
			ret = mt7932_factory_group(factory, group, index,
						   &body);
		} else if (i == group_records) {
			u32 info_freq = frequency;

			r.class = MT7932_FACTORY_INFO;
			r.selector = dbdc_bit | profile->selector_band |
				     profile->center;
			count = 1;
			index = 0;
			ret = mt7932_factory_lookup(factory, r.class, info_freq,
						    0, &body);
			if (ret == -ENOENT && dpd_frequency != info_freq) {
				info_freq = dpd_frequency;
				ret = mt7932_factory_lookup(factory, r.class,
							    info_freq, 0,
							    &body);
			}
			r.frequency = cpu_to_le32(info_freq);
		} else {
			index = i - group_records - 1;
			count = ARRAY_SIZE(dpd_flags);
			r.class = MT7932_FACTORY_DPD;
			r.selector = selector;
			r.frequency = cpu_to_le32(
				dpd_frequency | dpd_flags[index] |
				(profile->width == NL80211_CHAN_WIDTH_160 ?
					 BIT(31) :
					 0));
			/* Each lane retains the control word supplied by this radio.
			 * A repeated frequency with differing controls is ambiguous.
			 */
			ret = mt7932_factory_find(factory, r.class,
						  le32_to_cpu(r.frequency),
						  NULL, &body);
			if (!ret)
				r.control = cpu_to_le32(body.control);
		}
		if (ret)
			return ret;
		r.id = ((u16)context << MT7932_FACTORY_CONTEXT_SHIFT) |
		       (count << MT7932_FACTORY_FRAGMENT_COUNT_SHIFT) | index;
		r.data = body.data;
		r.len = body.len;
		records[i] = r;
	}
	return i;
}

static int mt7932_factory_send_plan(struct mt792x_dev *dev,
				    const struct mt7932_factory_record *plan,
				    int count, u8 operation, u8 context,
				    unsigned int epoch, u8 band, u8 channel)
{
	struct mt7932_cal_record *record;
	int i, ret = 0;

	record = kmalloc(sizeof(*record) + MT7932_FACTORY_MAX_RF_BYTES,
			 GFP_KERNEL);
	if (!record)
		return -ENOMEM;

	for (i = 0; i < count; i++) {
		size_t len;

		if (!mt7932_host_calibration_pending(dev, epoch)) {
			ret = -ESHUTDOWN;
			break;
		}
		len = mt7932_factory_encode(&plan[i], record);
		record->operation = operation;
		ret = mt7932_cal_send(dev, record, len);
		if (ret) {
			dev_err(dev->mt76.dev,
				"calibration upload failed: band=%u channel=%u record=%d/%d class=%u operation=%u context=%u selector=%#x frequency=%#x control=%#x error=%d\n",
				band, channel, i, count, record->class,
				record->operation, context,
				le32_to_cpu(record->selector),
				le32_to_cpu(record->frequency),
				le32_to_cpu(record->control), ret);
			break;
		}
	}

	kfree(record);
	return ret;
}

static int mt7932_factory_upload_channel(struct mt792x_dev *dev,
					 const struct cfg80211_chan_def *ch,
					 unsigned int epoch, bool preload)
{
	struct mt7932_factory_record plan[MT7932_FACTORY_OPERATING_RECORDS];
	struct mt7932_factory_operating_profile profile;
	int count;

	if (!mt7932_priv(dev)->factory)
		return -ENODATA;
	if (!mt7932_factory_profile(ch, &profile))
		return -EOPNOTSUPP;
	/* Firmware channel manager consumes cached station group banks for
	 * temporary scan visits; issuing INFO/DPD apply during a scan band
	 * transition asserts firmware on the final DPD lane.
	 */
	if (preload) {
		profile.operation = MT7932_FACTORY_OPERATING_STA;
		if (ch->chan->band != NL80211_BAND_2GHZ) {
			profile.preload_group = profile.group;
			profile.preload_center = profile.center;
		}
	}
	count = mt7932_factory_plan_operating(mt7932_priv(dev)->factory,
					      &profile, plan,
					      MT7932_FACTORY_CONTEXT_RESULT, 0,
					      true);
	if (count < 0)
		return count;
	if (preload)
		count = profile.preload_center ? MT7932_FACTORY_GROUP_BLOCKS : 0;

	return mt7932_factory_send_plan(dev, plan, count, profile.operation,
					MT7932_FACTORY_CONTEXT_RESULT, epoch,
					ch->chan->band, ch->chan->hw_value);
}

int mt7932_factory_handle_d7(struct mt792x_dev *dev, u32 dbdc_en, u32 band,
			     u32 channel, unsigned int epoch)
{
	struct mt7932_factory_record plan[MT7932_FACTORY_OPERATING_RECORDS];
	struct mt7932_factory_operating_profile profile = {};
	enum nl80211_band nl_band;
	int freq_mhz, dpd_freq_mhz, group, count;
	unsigned int i;

	if (!mt7932_priv(dev)->factory)
		return -ENODATA;

	switch (band) {
	case 0:
		nl_band = NL80211_BAND_2GHZ;
		profile.selector_band = MT7932_FACTORY_2G_SELECTOR_BAND;
		break;
	case 1:
		nl_band = NL80211_BAND_5GHZ;
		profile.selector_band = MT7932_FACTORY_5G_SELECTOR_BAND;
		break;
	case 2:
		nl_band = NL80211_BAND_6GHZ;
		profile.selector_band = MT7932_FACTORY_6G_SELECTOR_BAND;
		break;
	default:
		return -EINVAL;
	}

	if (!channel || channel > 233)
		return -EINVAL;

	freq_mhz = ieee80211_channel_to_frequency(channel, nl_band);
	if (!freq_mhz)
		return -EINVAL;

	profile.width = NL80211_CHAN_WIDTH_20;
	if (nl_band != NL80211_BAND_2GHZ) {
		for (i = 0; i < ARRAY_SIZE(mt7932_factory_wide_centers); i++) {
			if (freq_mhz == mt7932_factory_wide_centers[i]) {
				profile.width = NL80211_CHAN_WIDTH_160;
				break;
			}
		}
	}

	group = nl_band == NL80211_BAND_2GHZ ?
			0 :
			mt7932_factory_channel_group(freq_mhz, profile.width);
	if (group < 0)
		return group;

	if (nl_band == NL80211_BAND_2GHZ ||
	    profile.width == NL80211_CHAN_WIDTH_160) {
		dpd_freq_mhz = freq_mhz;
	} else if (nl_band == NL80211_BAND_6GHZ && channel == 2) {
		dpd_freq_mhz = freq_mhz;
	} else if (nl_band == NL80211_BAND_6GHZ && channel == 233) {
		dpd_freq_mhz = ieee80211_channel_to_frequency(
			227, NL80211_BAND_6GHZ);
	} else if (nl_band == NL80211_BAND_5GHZ && channel == 181) {
		dpd_freq_mhz = ieee80211_channel_to_frequency(
			175, NL80211_BAND_5GHZ);
	} else if ((nl_band == NL80211_BAND_6GHZ && (channel % 4) == 3) ||
		   (nl_band == NL80211_BAND_5GHZ &&
		    ((channel <= 64 && (channel % 4) == 2) ||
		     (channel >= 100 && channel <= 144 && (channel % 4) == 2) ||
		     (channel >= 149 && (channel % 4) == 3)))) {
		/* Wide-BW (40/80 MHz) center channel requested directly. */
		dpd_freq_mhz = freq_mhz;
	} else {
		struct ieee80211_channel chan = {
			.band = nl_band,
			.hw_value = channel,
			.center_freq = freq_mhz,
		};
		struct cfg80211_chan_def chdef;

		cfg80211_chandef_create(&chdef, &chan, NL80211_CHAN_NO_HT);
		dpd_freq_mhz = mt7932_factory_grid_center(
			&chdef, NL80211_CHAN_WIDTH_40);
		if (dpd_freq_mhz < 0)
			dpd_freq_mhz = freq_mhz;
	}

	profile.primary = channel;
	profile.center = channel;
	profile.operation = MT7932_FACTORY_STARTUP_OPERATION;
	profile.group = group;
	profile.frequency = (u32)freq_mhz * 1000;
	profile.dpd_frequency = (u32)dpd_freq_mhz * 1000;

	count = mt7932_factory_plan_operating(mt7932_priv(dev)->factory,
					      &profile, plan,
					      MT7932_FACTORY_CONTEXT_RESULT,
					      dbdc_en, false);
	if (count < 0)
		return count;

	return mt7932_factory_send_plan(dev, plan, count,
					MT7932_FACTORY_STARTUP_OPERATION,
					MT7932_FACTORY_CONTEXT_RESULT, epoch,
					nl_band, channel);
}

int mt7932_factory_apply_operating(struct mt792x_dev *dev,
				   const struct cfg80211_chan_def *ch,
				   unsigned int epoch)
{
	return mt7932_factory_upload_channel(dev, ch, epoch, false);
}

int mt7932_factory_preload_scan(struct mt792x_dev *dev,
				const struct cfg80211_chan_def *ch,
				unsigned int epoch)
{
	return mt7932_factory_upload_channel(dev, ch, epoch, true);
}
