/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * EXPERIMENTAL: T6040 HDMI and Type-C DP, native J616c 26.6.2 MMIO.
 *
 * CIO4 has different PLL/PMA register blocks from T8130. Retain iBoot's
 * board calibration and update only bits changed by the native sequence.
 * Request/acknowledge transitions and PLL lock are checked before proceeding.
 * Fixed HDMI supports four-lane HBR3. Type-C supports Pin-D (two-lane HBR2)
 * in both normal (lane bank 1) and reversed (lane bank 0) orientations;
 * SuperSpeed USB is not enabled here.
 */
struct t6040_dp_step {
	u32 reg, mask, value;
	bool wait;
};

static const struct t6040_dp_step t6040_dp_common[] = {
	{ 0x0d094, 0x00080000, 0x00080000, false },
	{ 0x0d098, 0x00080000, 0x00080000, false },
	{ 0x0d0a4, 0x00800000, 0x00800000, false },
	{ 0x0d0a8, 0x00200000, 0x00200000, false },
	{ 0x1d094, 0x00080000, 0x00080000, false },
	{ 0x1d098, 0x00080000, 0x00080000, false },
	{ 0x1d0a4, 0x00800000, 0x00800000, false },
	{ 0x1d0a8, 0x00200000, 0x00200000, false },
	{ 0x00800, 0x00000200, 0x00000000, false },
	{ 0x00818, 0x00003000, 0x00003000, false },
	{ 0x03888, 0x0000000c, 0x00000004, false },
	{ 0x28004, 0x00000008, 0x00000008, false },
	{ 0x03adc, 0x000001d0, 0x00000140, false },
	{ 0x0e0cc, 0x00380000, 0x00380000, false },
	{ 0x1e0cc, 0x00380000, 0x00380000, false },
	{ 0x0d090, 0x00380000, 0x00380000, false },
	{ 0x1d090, 0x00380000, 0x00380000, false },
	{ 0x03224, 0x00000800, 0x00000800, false },
	{ 0x03230, 0x00000007, 0x00000007, false },
	{ 0x03240, 0x00000009, 0x00000009, false },
	{ 0x032b0, 0x09800000, 0x01800000, false },
	{ 0x0006c, 0x0300006c, 0x00000048, false },
	{ 0x00078, 0x0000001e, 0x00000014, false },
	{ 0x00078, 0x00022020, 0x00022000, false },
	{ 0x0000c, 0x0000002a, 0x00000000, false },
	{ 0x28400, 0x00000002, 0x00000002, false },
	{ 0x28400, 0x00000008, 0x00000008, false },
	{ 0x28400, 0x00000200, 0x00000000, false },
};

static const struct t6040_dp_step t6040_dp_hbr3[] = {
	{ 0x07000, 0x00001110, 0x00001110, false },
	{ 0x03234, 0x00000001, 0x00000000, false },
	{ 0x03080, 0x37838333, 0x16020223, false },
	{ 0x03084, 0x0bff7ffc, 0x0bff7ffc, false },
	{ 0x03088, 0x00034000, 0x00024000, false },
	{ 0x03208, 0x001f0000, 0x00070000, false },
	{ 0x03218, 0x00000001, 0x00000001, false },
	{ 0x03200, 0x00000aaa, 0x00000aaa, false },
	{ 0x01030, 0x00004000, 0x00004000, false },
	{ 0x01018, 0x00002000, 0x00002000, false },
	{ 0x0101c, 0x00000007, 0x00000007, false },
	{ 0x0101c, 0x00000008, 0x00000008, false },
	{ 0x0102c, 0x0000011f, 0x0000011f, true },
	{ 0x0101c, 0x00000008, 0x00000000, false },
	{ 0x0102c, 0x00000100, 0x00000000, true },
	{ 0x07034, 0x00000008, 0x00000008, true },
	{ 0x0c03c, 0x00010000, 0x00010000, false },
	{ 0x1c03c, 0x00010000, 0x00010000, false },
	{ 0x07000, 0x0000000c, 0x0000000c, false },
	{ 0x00120, 0x00000010, 0x00000010, false },
	{ 0x00120, 0x00010000, 0x00010000, true },
	{ 0x00120, 0x00000001, 0x00000001, false },
	{ 0x00120, 0x00020000, 0x00020000, true },
	{ 0x00120, 0x00000100, 0x00000000, false },
	{ 0x0f044, 0x0aafa880, 0x0aafa800, false },
	{ 0x0f044, 0x01000000, 0x01000000, false },
	{ 0x0f044, 0x04000000, 0x04000000, false },
	{ 0x0f044, 0x00000300, 0x00000300, false },
	{ 0x0f044, 0x00068000, 0x00000000, false },
	{ 0x0e100, 0x00100000, 0x00100000, false },
	{ 0x0e104, 0x20000000, 0x20000000, false },
	{ 0x0e100, 0x00001f81, 0x00000001, false },
	{ 0x0f004, 0x02000000, 0x02000000, false },
	{ 0x0f004, 0x30000000, 0x30000000, false },
	{ 0x0f00c, 0x04000000, 0x04000000, false },
	{ 0x0f008, 0x00000002, 0x00000002, false },
	{ 0x0f010, 0x00000600, 0x00000600, false },
	{ 0x0f01c, 0x00800000, 0x00800000, false },
	{ 0x00120, 0x00000020, 0x00000020, false },
	{ 0x00120, 0x00000002, 0x00000002, false },
	{ 0x00120, 0x00000200, 0x00000000, false },
	{ 0x1f044, 0x0aafa880, 0x0aafa800, false },
	{ 0x1f044, 0x01000000, 0x01000000, false },
	{ 0x1f044, 0x04000000, 0x04000000, false },
	{ 0x1f044, 0x00000300, 0x00000300, false },
	{ 0x1f044, 0x00068000, 0x00000000, false },
	{ 0x1e100, 0x00100000, 0x00100000, false },
	{ 0x1e104, 0x20000000, 0x20000000, false },
	{ 0x1e100, 0x00001f81, 0x00000001, false },
	{ 0x1f004, 0x02000000, 0x02000000, false },
	{ 0x1f004, 0x30000000, 0x30000000, false },
	{ 0x1f00c, 0x04000000, 0x04000000, false },
	{ 0x1f008, 0x00000002, 0x00000002, false },
	{ 0x1f010, 0x00000600, 0x00000600, false },
	{ 0x1f01c, 0x00800000, 0x00800000, false },
	{ 0x0c0f4, 0x00003000, 0x00003000, false },
	{ 0x09188, 0x00000001, 0x00000001, false },
	{ 0x091d4, 0x00000300, 0x00000300, false },
	{ 0x0c024, 0x003f0000, 0x002a0000, false },
	{ 0x0c078, 0x00080000, 0x00080000, false },
	{ 0x0c07c, 0x00000080, 0x00000080, false },
	{ 0x0c084, 0x0000c000, 0x00008000, false },
	{ 0x0c0d4, 0x00400000, 0x00400000, false },
	{ 0x0c0d8, 0x00000300, 0x00000200, false },
	{ 0x0c040, 0x00000800, 0x00000800, false },
	{ 0x0c048, 0x00000400, 0x00000400, false },
	{ 0x0c028, 0x0019c020, 0x0011c020, false },
	{ 0x0c02c, 0x000000b0, 0x000000b0, false },
	{ 0x0c028, 0x00000800, 0x00000800, false },
	{ 0x0c028, 0x000001c0, 0x00000180, false },
	{ 0x00010, 0x00000010, 0x00000010, false },
	{ 0x00010, 0x00000040, 0x00000040, false },
	{ 0x00010, 0x00000001, 0x00000001, false },
	{ 0x00010, 0x00000004, 0x00000004, false },
	{ 0x0000c, 0x00000400, 0x00000400, false },
	{ 0x0000c, 0x00800000, 0x00800000, true },
	{ 0x0000c, 0x00000040, 0x00000040, false },
	{ 0x0000c, 0x01000000, 0x01000000, true },
	{ 0x0000c, 0x00004000, 0x00000000, false },
	{ 0x091d0, 0x00000001, 0x00000001, false },
	{ 0x091d0, 0x00000002, 0x00000002, false },
	{ 0x0c040, 0x00030000, 0x00030000, false },
	{ 0x0c040, 0x00008000, 0x00008000, false },
	{ 0x0c028, 0x00001010, 0x00001010, false },
	{ 0x0c028, 0x00000200, 0x00000200, false },
	{ 0x0c028, 0x00001000, 0x00000000, false },
	{ 0x0c024, 0x30000000, 0x30000000, false },
	{ 0x0c024, 0xc0000000, 0xc0000000, false },
	{ 0x0c028, 0x00000400, 0x00000400, false },
	{ 0x0c028, 0x00000200, 0x00000000, false },
	{ 0x0c028, 0x00000400, 0x00000000, false },
	{ 0x0c044, 0x18000000, 0x18000000, false },
	{ 0x0c040, 0x00000020, 0x00000020, false },
	{ 0x0c044, 0x40000000, 0x40000000, false },
	{ 0x0c044, 0x06000000, 0x06000000, false },
	{ 0x0c040, 0x00004000, 0x00000000, false },
	{ 0x0d0ac, 0x20000000, 0x20000000, false },
	{ 0x0d0a8, 0x00001f81, 0x00000001, false },
	{ 0x0d018, 0x00000028, 0x00000020, false },
	{ 0x1c0f4, 0x00003000, 0x00003000, false },
	{ 0x19188, 0x00000001, 0x00000001, false },
	{ 0x191d4, 0x00000300, 0x00000300, false },
	{ 0x1c024, 0x003f0000, 0x002a0000, false },
	{ 0x1c078, 0x00080000, 0x00080000, false },
	{ 0x1c07c, 0x00000080, 0x00000080, false },
	{ 0x1c084, 0x0000c000, 0x00008000, false },
	{ 0x1c0d4, 0x00400000, 0x00400000, false },
	{ 0x1c0d8, 0x00000300, 0x00000200, false },
	{ 0x1c040, 0x00000800, 0x00000800, false },
	{ 0x1c048, 0x00000400, 0x00000400, false },
	{ 0x1c028, 0x0019c020, 0x0011c020, false },
	{ 0x1c02c, 0x000000b0, 0x000000b0, false },
	{ 0x1c028, 0x00000800, 0x00000800, false },
	{ 0x1c028, 0x000001c0, 0x00000180, false },
	{ 0x00010, 0x00000020, 0x00000020, false },
	{ 0x00010, 0x00000080, 0x00000080, false },
	{ 0x00010, 0x00000002, 0x00000002, false },
	{ 0x00010, 0x00000008, 0x00000008, false },
	{ 0x0000c, 0x00000800, 0x00000800, false },
	{ 0x0000c, 0x00000080, 0x00000080, false },
	{ 0x0000c, 0x00008000, 0x00000000, false },
	{ 0x191d0, 0x00000001, 0x00000001, false },
	{ 0x191d0, 0x00000002, 0x00000002, false },
	{ 0x1c040, 0x00030000, 0x00030000, false },
	{ 0x1c040, 0x00008000, 0x00008000, false },
	{ 0x1c028, 0x00001010, 0x00001010, false },
	{ 0x1c028, 0x00000200, 0x00000200, false },
	{ 0x1c028, 0x00001000, 0x00000000, false },
	{ 0x1c024, 0x30000000, 0x30000000, false },
	{ 0x1c024, 0xc0000000, 0xc0000000, false },
	{ 0x1c028, 0x00000400, 0x00000400, false },
	{ 0x1c028, 0x00000200, 0x00000000, false },
	{ 0x1c028, 0x00000400, 0x00000000, false },
	{ 0x1c044, 0x18000000, 0x18000000, false },
	{ 0x1c040, 0x00000020, 0x00000020, false },
	{ 0x1c044, 0x40000000, 0x40000000, false },
	{ 0x1c044, 0x06000000, 0x06000000, false },
	{ 0x1c040, 0x00004000, 0x00000000, false },
	{ 0x1d0ac, 0x20000000, 0x20000000, false },
	{ 0x1d0a8, 0x00001f81, 0x00000001, false },
	{ 0x1d018, 0x00000028, 0x00000020, false },
	{ 0x07000, 0x00000001, 0x00000000, false },
};

/* J616c right-port native-4 reference: PMA0, two DP lanes, HBR2.
 * Masked writes preserve board calibration; request acknowledgements are polled.
 */
static const struct t6040_dp_step t6040_dp_typec_common_base[] = {
	{ 0x0d094, 0x00080000, 0x00080000, false },
	{ 0x0d098, 0x00080000, 0x00080000, false },
	{ 0x0d0a4, 0x00800000, 0x00800000, false },
	{ 0x0d0a8, 0x00200000, 0x00200000, false },
	{ 0x1d094, 0x00080000, 0x00080000, false },
	{ 0x1d098, 0x00080000, 0x00080000, false },
	{ 0x1d0a4, 0x00800000, 0x00800000, false },
	{ 0x1d0a8, 0x00200000, 0x00200000, false },
	{ 0x00a04, 0x00000010, 0x00000010, false },
	{ 0x03224, 0x00000800, 0x00000800, false },
	{ 0x03230, 0x00000007, 0x00000007, false },
	{ 0x03240, 0x00000079, 0x00000049, false },
	{ 0x032b0, 0x09800000, 0x01800000, false },
	{ 0x03a30, 0x0000001b, 0x0000000b, false },
	{ 0x03a4c, 0x0000501f, 0x0000501f, false },
	{ 0x03ae8, 0x00060000, 0x00020000, false },
	{ 0x00800, 0x00000200, 0x00000000, false },
	{ 0x00818, 0x00003000, 0x00003000, false },
	{ 0x03888, 0x0000000c, 0x00000004, false },
	{ 0x28004, 0x00000008, 0x00000008, false },
	{ 0x03adc, 0x000001d0, 0x00000140, false },
	{ 0x0e0cc, 0x00380000, 0x00380000, false },
	{ 0x1e0cc, 0x00380000, 0x00380000, false },
	{ 0x0d090, 0x00380000, 0x00380000, false },
	{ 0x1d090, 0x00380000, 0x00380000, false },
};

static const struct t6040_dp_step t6040_dp_typec_common_reverse[] = {
	{ 0x0006c, 0x0100000c, 0x00000008, false },
	{ 0x00078, 0x0000013b, 0x00000111, false },
	{ 0x0000c, 0x0000002a, 0x00000000, false },
	{ 0x0000c, 0x00020000, 0x00000000, false },
	{ 0x0000c, 0x00000200, 0x00000000, false },
	{ 0x0000c, 0x00002000, 0x00000000, false },
	{ 0x00120, 0x00000080, 0x00000000, false },
	{ 0x00120, 0x00000008, 0x00000000, false },
	{ 0x00120, 0x00000800, 0x00000000, false },
	{ 0x28400, 0x00000002, 0x00000002, false },
	{ 0x28400, 0x00000008, 0x00000008, false },
	{ 0x28400, 0x00000200, 0x00000000, false },
};

static const struct t6040_dp_step t6040_dp_typec_common_normal[] = {
	{ 0x0006c, 0x02000060, 0x00000040, false },
	{ 0x00078, 0x0000013b, 0x00000110, false },
	{ 0x0000c, 0x0000002a, 0x00000000, false },
	{ 0x0000c, 0x00010000, 0x00000000, false },
	{ 0x0000c, 0x00000100, 0x00000000, false },
	{ 0x0000c, 0x00001000, 0x00000000, false },
	{ 0x00120, 0x00000040, 0x00000000, false },
	{ 0x00120, 0x00000004, 0x00000000, false },
	{ 0x00120, 0x00000400, 0x00000000, false },
	{ 0x28400, 0x00000002, 0x00000002, false },
	{ 0x28400, 0x00000008, 0x00000008, false },
	{ 0x28400, 0x00000200, 0x00000000, false },
};

static const struct t6040_dp_step t6040_dp_typec_common_4lane[] = {
	{ 0x0d094, 0x00080000, 0x00080000, false },
	{ 0x0d098, 0x00080000, 0x00080000, false },
	{ 0x0d0a4, 0x00800000, 0x00800000, false },
	{ 0x0d0a8, 0x00200000, 0x00200000, false },
	{ 0x1d094, 0x00080000, 0x00080000, false },
	{ 0x1d098, 0x00080000, 0x00080000, false },
	{ 0x1d0a4, 0x00800000, 0x00800000, false },
	{ 0x1d0a8, 0x00200000, 0x00200000, false },
	{ 0x00800, 0x00000200, 0x00000000, false },
	{ 0x00818, 0x00003000, 0x00003000, false },
	{ 0x03888, 0x0000000c, 0x00000004, false },
	{ 0x28004, 0x00000008, 0x00000008, false },
	{ 0x03adc, 0x000001d0, 0x00000140, false },
	{ 0x0e0cc, 0x00380000, 0x00380000, false },
	{ 0x1e0cc, 0x00380000, 0x00380000, false },
	{ 0x0d090, 0x00380000, 0x00380000, false },
	{ 0x1d090, 0x00380000, 0x00380000, false },
	{ 0x03224, 0x00000800, 0x00000800, false },
	{ 0x03230, 0x00000007, 0x00000007, false },
	{ 0x03240, 0x00000009, 0x00000009, false },
	{ 0x032b0, 0x09800000, 0x01800000, false },
	{ 0x0006c, 0x0300006c, 0x00000048, false },
	{ 0x00078, 0x0000001e, 0x00000014, false },
	{ 0x00078, 0x00000120, 0x00000100, false },
	{ 0x0000c, 0x0000002a, 0x00000000, false },
	{ 0x28400, 0x00000002, 0x00000002, false },
	{ 0x28400, 0x00000008, 0x00000008, false },
	{ 0x28400, 0x00000200, 0x00000000, false },
};

static const struct t6040_dp_step t6040_dp_typec_hbr2_pll[] = {
	{ 0x07000, 0x00001110, 0x00001110, false },
	{ 0x03234, 0x00000001, 0x00000000, false },
	{ 0x03080, 0xffffffff, 0x1e0e01c2, false },
	{ 0x03084, 0x0fffffff, 0x07fffffe, false },
	{ 0x03088, 0x007fffff, 0x00554800, false },
	{ 0x03208, 0x001f0000, 0x00070000, false },
	{ 0x03218, 0x00000001, 0x00000001, false },
	{ 0x03200, 0x00000aaa, 0x00000aaa, false },
	{ 0x01030, 0x00004000, 0x00004000, false },
	{ 0x01018, 0x00002000, 0x00002000, false },
	{ 0x0101c, 0x00000007, 0x00000007, false },
	{ 0x0101c, 0x00000008, 0x00000008, false },
	{ 0x0102c, 0x0000011f, 0x0000011f, true },
	{ 0x0101c, 0x00000008, 0x00000000, false },
	{ 0x0102c, 0x00000100, 0x00000000, true },
	{ 0x07034, 0x00000008, 0x00000008, true },
};

static const struct t6040_dp_step t6040_dp_typec_hbr2_tx[] = {
	{ 0x0f044, 0x0aafa880, 0x0aafa800, false },
	{ 0x0f044, 0x01000000, 0x01000000, false },
	{ 0x0f044, 0x04000000, 0x04000000, false },
	{ 0x0f044, 0x00000300, 0x00000300, false },
	{ 0x0f044, 0x00068000, 0x00000000, false },
	{ 0x0e100, 0x00100000, 0x00100000, false },
	{ 0x0e104, 0x20000000, 0x20000000, false },
	{ 0x0e100, 0x00001f81, 0x00000001, false },
	{ 0x0f044, 0x00100000, 0x00100000, false },
	{ 0x0f044, 0x00400000, 0x00400000, false },
	{ 0x0f004, 0x02000000, 0x02000000, false },
	{ 0x0f004, 0x30000000, 0x30000000, false },
	{ 0x0f00c, 0x04000000, 0x04000000, false },
	{ 0x0f008, 0x00000002, 0x00000002, false },
	{ 0x0f010, 0x00000600, 0x00000600, false },
	{ 0x0f01c, 0x00800000, 0x00800000, false },
	{ 0x0c0f4, 0x00003000, 0x00003000, false },
	{ 0x09188, 0x00000001, 0x00000001, false },
	{ 0x091d4, 0x00000300, 0x00000300, false },
	{ 0x0c024, 0x003f0000, 0x002a0000, false },
	{ 0x0c078, 0x00080000, 0x00080000, false },
	{ 0x0c07c, 0x00000080, 0x00000080, false },
	{ 0x0c084, 0x0000c000, 0x00008000, false },
	{ 0x0c0d4, 0x00400000, 0x00400000, false },
	{ 0x0c0d8, 0x00000300, 0x00000200, false },
	{ 0x0c040, 0x00000800, 0x00000800, false },
	{ 0x0c048, 0x00000400, 0x00000400, false },
	{ 0x0c028, 0x0019c020, 0x0011c020, false },
	{ 0x0c02c, 0x000000b0, 0x000000b0, false },
	{ 0x0c028, 0x00000800, 0x00000800, false },
	{ 0x0c028, 0x000001c0, 0x00000180, false },
};

static const struct t6040_dp_step t6040_dp_typec_hbr2_post[] = {
	{ 0x091d0, 0x00000001, 0x00000001, false },
	{ 0x091d0, 0x00000002, 0x00000002, false },
	{ 0x0c040, 0x00030000, 0x00030000, false },
	{ 0x0c040, 0x00008000, 0x00008000, false },
	{ 0x0c028, 0x00001010, 0x00001010, false },
	{ 0x0c028, 0x00000200, 0x00000200, false },
	{ 0x0c028, 0x00001000, 0x00000000, false },
	{ 0x0c024, 0x30000000, 0x30000000, false },
	{ 0x0c024, 0xc0000000, 0xc0000000, false },
	{ 0x0c028, 0x00000400, 0x00000400, false },
	{ 0x0c028, 0x00000200, 0x00000000, false },
	{ 0x0c028, 0x00000400, 0x00000000, false },
	{ 0x0c044, 0x18000000, 0x18000000, false },
	{ 0x0c040, 0x00000020, 0x00000020, false },
	{ 0x0c044, 0x40000000, 0x40000000, false },
	{ 0x0c044, 0x06000000, 0x06000000, false },
	{ 0x0c040, 0x00004000, 0x00000000, false },
	{ 0x0d0ac, 0x20000000, 0x20000000, false },
	{ 0x0d0a8, 0x00001f81, 0x00000001, false },
	{ 0x0d018, 0x00000028, 0x00000020, false },
};

static int t6040_dp_apply_offset(struct apple_atcphy *atcphy,
				 const struct t6040_dp_step *steps,
				 size_t count, u32 offset)
{
	u32 value;
	int ret;

	for (size_t i = 0; i < count; i++) {
		const struct t6040_dp_step *step = &steps[i];
		u32 reg = step->reg + offset;

		if (step->wait) {
			ret = readl_poll_timeout(atcphy->regs.core + reg, value,
					 (value & step->mask) == step->value, 1, 10000);
			if (ret) {
				dev_err(atcphy->dev, "CIO4 DP register %#x: timeout (%#x, mask %#x, expected %#x)\n",
					reg, value, step->mask, step->value);
				return ret;
			}
		} else {
			core_mask32(atcphy, reg, step->mask, step->value);
		}
	}
	return 0;
}

static int t6040_dp_apply(struct apple_atcphy *atcphy,
			   const struct t6040_dp_step *steps, size_t count)
{
	return t6040_dp_apply_offset(atcphy, steps, count, 0);
}

static int t6040_dp_apply_typec_hbr2(struct apple_atcphy *atcphy, bool four_lane)
{
	unsigned int bank = atcphy->swap_lanes ? 0 : 1;
	u32 off = bank * 0x10000;
	const struct t6040_dp_step bank0_pre[] = {
		{ 0x0c03c, 0x00010000, 0x00010000, false },
		{ 0x07000, 0x0000000c, 0x0000000c, false },
		{ 0x00120, 0x00000010, 0x00000010, false },
		{ 0x00120, 0x00010000, 0x00010000, true },
		{ 0x00120, 0x00000001, 0x00000001, false },
		{ 0x00120, 0x00030000, 0x00030000, true },
		{ 0x00120, 0x00000100, 0x00000000, false },
		{ 0x00120, 0x00030000, 0x00030000, true },
	};
	/*
	 * 0x00120[17:16] and 0x0000c[24:23] reflect bank 0 only (matching
	 * four-lane HDMI's unpolled bank 1 steps).
	 */
	const struct t6040_dp_step bank1_pre[] = {
		{ 0x1c03c, 0x00010000, 0x00010000, false },
		{ 0x07000, 0x0000000c, 0x0000000c, false },
		{ 0x00120, 0x00000020, 0x00000020, false },
		{ 0x00120, 0x00000002, 0x00000002, false },
		{ 0x00120, 0x00000200, 0x00000000, false },
	};
	const struct t6040_dp_step bank0_mid[] = {
		{ 0x00010, 0x00000010, 0x00000010, false },
		{ 0x00010, 0x00000040, 0x00000040, false },
		{ 0x00010, 0x00000001, 0x00000001, false },
		{ 0x00010, 0x00000004, 0x00000004, false },
		{ 0x0000c, 0x00000400, 0x00000400, false },
		{ 0x0000c, 0x00800000, 0x00800000, true },
		{ 0x0000c, 0x00000040, 0x00000040, false },
		{ 0x0000c, 0x01800000, 0x01800000, true },
		{ 0x0000c, 0x00004000, 0x00000000, false },
		{ 0x0000c, 0x01800000, 0x01800000, true },
	};
	const struct t6040_dp_step bank1_mid[] = {
		{ 0x00010, 0x00000020, 0x00000020, false },
		{ 0x00010, 0x00000080, 0x00000080, false },
		{ 0x00010, 0x00000002, 0x00000002, false },
		{ 0x00010, 0x00000008, 0x00000008, false },
		{ 0x0000c, 0x00000800, 0x00000800, false },
		{ 0x0000c, 0x00000080, 0x00000080, false },
		{ 0x0000c, 0x00008000, 0x00000000, false },
	};
	const struct t6040_dp_step finish[] = {
		{ 0x07000, 0x00000001, 0x00000000, false },
	};
	const struct t6040_dp_step *pre = bank ? bank1_pre : bank0_pre;
	size_t pre_len = bank ? ARRAY_SIZE(bank1_pre) : ARRAY_SIZE(bank0_pre);
	const struct t6040_dp_step *mid = bank ? bank1_mid : bank0_mid;
	size_t mid_len = bank ? ARRAY_SIZE(bank1_mid) : ARRAY_SIZE(bank0_mid);
	int ret;

	ret = t6040_dp_apply(atcphy, t6040_dp_typec_hbr2_pll,
			     ARRAY_SIZE(t6040_dp_typec_hbr2_pll));
	if (four_lane) {
		if (!ret)
			ret = t6040_dp_apply(atcphy, bank0_pre, ARRAY_SIZE(bank0_pre));
		if (!ret)
			ret = t6040_dp_apply_offset(atcphy, t6040_dp_typec_hbr2_tx,
						    ARRAY_SIZE(t6040_dp_typec_hbr2_tx), 0);
		if (!ret)
			ret = t6040_dp_apply(atcphy, bank0_mid, ARRAY_SIZE(bank0_mid));
		if (!ret)
			ret = t6040_dp_apply_offset(atcphy, t6040_dp_typec_hbr2_post,
						    ARRAY_SIZE(t6040_dp_typec_hbr2_post), 0);
		if (!ret)
			ret = t6040_dp_apply(atcphy, bank1_pre, ARRAY_SIZE(bank1_pre));
		if (!ret)
			ret = t6040_dp_apply_offset(atcphy, t6040_dp_typec_hbr2_tx,
						    ARRAY_SIZE(t6040_dp_typec_hbr2_tx), 0x10000);
		if (!ret)
			ret = t6040_dp_apply(atcphy, bank1_mid, ARRAY_SIZE(bank1_mid));
		if (!ret)
			ret = t6040_dp_apply_offset(atcphy, t6040_dp_typec_hbr2_post,
						    ARRAY_SIZE(t6040_dp_typec_hbr2_post), 0x10000);
	} else {
		if (!ret)
			ret = t6040_dp_apply(atcphy, pre, pre_len);
		if (!ret)
			ret = t6040_dp_apply_offset(atcphy, t6040_dp_typec_hbr2_tx,
						    ARRAY_SIZE(t6040_dp_typec_hbr2_tx), off);
		if (!ret)
			ret = t6040_dp_apply(atcphy, mid, mid_len);
		if (!ret)
			ret = t6040_dp_apply_offset(atcphy, t6040_dp_typec_hbr2_post,
						    ARRAY_SIZE(t6040_dp_typec_hbr2_post), off);
	}
	if (!ret)
		ret = t6040_dp_apply(atcphy, finish, ARRAY_SIZE(finish));
	return ret;
}

static int t6040_cio4_domain_on(struct apple_atcphy *atcphy, unsigned int i);
static void t6040_cio4_domain_off(struct apple_atcphy *atcphy, unsigned int i);
static int t6040_cio4_power_off(struct apple_atcphy *atcphy);
static int t6040_cio4_disable(struct apple_atcphy *atcphy);

static int t6040_dp_power_on(struct apple_atcphy *atcphy)
{
	static const u32 fabric_ungate[] = {
		0x010, 0x024, 0x038, 0x048, 0x058, 0x068, 0x074, 0x08c,
		0x09c, 0x0a8, 0x0b8, 0x0c8, 0x0e0, 0x0ec, 0x0f8, 0x108,
		0x110, 0x118, 0x128, 0x134, 0x144, 0x154, 0x15c, 0x16c,
		0x17c, 0x18c,
	};
	void __iomem *power = atcphy->regs.cio4_power;
	u32 value;
	int ret;

	if (!atcphy->cio4_powered) {
		/* Hold the common/APB supplies while PHYMXWRAP is still reset. */
		for (unsigned int i = 0; i < atcphy->cio4_pd_list->num_pds; i++) {
			if (i == 2)
				continue;
			ret = t6040_cio4_domain_on(atcphy, i);
			if (ret)
				goto err_domains;
		}
		atcphy->cio4_powered = true;
	}

	/* CIO4 moved the PHY power/APB controls outside the analog core. */
	set32(power, BIT(0));
	ret = readl_poll_timeout(power + 4, value, value & BIT(0), 1, 10000);
	if (ret) {
		dev_err(atcphy->dev, "CIO4 DP power BIT(0) timeout: ctrl=%#x sts=%#x reg8=%#x reg28=%#x\n",
			readl(power), value, readl(power + 8), readl(power + atcphy->hw->cio4_iso_reg));
		goto err_power;
	}
	set32(power, BIT(1));
	ret = readl_poll_timeout(power + 4, value, value & BIT(1), 1, 10000);
	if (ret) {
		dev_err(atcphy->dev, "CIO4 DP power BIT(1) timeout: ctrl=%#x sts=%#x reg8=%#x reg28=%#x\n",
			readl(power), value, readl(power + 8), readl(power + atcphy->hw->cio4_iso_reg));
		goto err_power;
	}
	clear32(power, BIT(2));
	if (!atcphy->cio4_pd_list->pd_links[2]) {
		ret = t6040_cio4_domain_on(atcphy, 2);
		if (ret)
			goto err_power;
	}
	clear32(power + atcphy->hw->cio4_iso_reg, BIT(0));
	set32(power, BIT(3));
	for (size_t i = 0; i < ARRAY_SIZE(fabric_ungate); i++)
		clear32(atcphy->regs.cio4_fabric + fabric_ungate[i], BIT(15));
	set32(atcphy->regs.cio4_common + 8, BIT(0));
	return 0;

err_power:
	t6040_cio4_power_off(atcphy);
	return ret;
err_domains:
	for (int i = atcphy->cio4_pd_list->num_pds - 1; i >= 0; i--)
		t6040_cio4_domain_off(atcphy, i);
	return ret;
}

static int t6040_dp_enable(struct apple_atcphy *atcphy, enum atcphy_mode target_mode)
{
	int ret;

	if (atcphy->mode == target_mode)
		return 0;
	if (!atcphy->fixed_dp && atcphy->cio4_powered) {
		ret = t6040_cio4_disable(atcphy);
		if (ret)
			return ret;
	}
	ret = t6040_dp_power_on(atcphy);
	if (ret)
		return ret;
	if (atcphy->fixed_dp) {
		ret = t6040_dp_apply(atcphy, t6040_dp_common, ARRAY_SIZE(t6040_dp_common));
		if (!ret)
			set32(atcphy->regs.cio4_power, BIT(4));
	} else if (target_mode == APPLE_ATCPHY_MODE_DP) {
		apple_tunable_apply(atcphy->regs.cio4_fabric, atcphy->tunables.cio4_fabric);
		apple_tunable_apply(atcphy->regs.cio4_common, atcphy->tunables.cio4_common);
		apple_tunable_apply(atcphy->regs.core, atcphy->tunables.cio4_analog);
		ret = t6040_dp_apply(atcphy, t6040_dp_typec_common_4lane,
				     ARRAY_SIZE(t6040_dp_typec_common_4lane));
		if (!ret) {
			set32(atcphy->regs.cio4_power, BIT(4));
			if (atcphy->hw->cio4_iso_reg == 0x2c) {
				writel(0, atcphy->regs.cio4_power + 0x14);
				writel(1, atcphy->regs.cio4_power + 0x18);
			}
		}
	} else {
		const struct t6040_dp_step *orient = atcphy->swap_lanes ?
			t6040_dp_typec_common_reverse : t6040_dp_typec_common_normal;
		size_t orient_len = atcphy->swap_lanes ?
			ARRAY_SIZE(t6040_dp_typec_common_reverse) :
			ARRAY_SIZE(t6040_dp_typec_common_normal);

		apple_tunable_apply(atcphy->regs.cio4_fabric, atcphy->tunables.cio4_fabric);
		apple_tunable_apply(atcphy->regs.cio4_common, atcphy->tunables.cio4_common);
		apple_tunable_apply(atcphy->regs.core, atcphy->tunables.cio4_analog);
		ret = t6040_dp_apply(atcphy, t6040_dp_typec_common_base,
				     ARRAY_SIZE(t6040_dp_typec_common_base));
		if (!ret)
			ret = t6040_dp_apply(atcphy, orient, orient_len);
		if (!ret) {
			mask32(atcphy->regs.cio4_power + 8, BIT(1),
			       atcphy->swap_lanes ? BIT(1) : 0);
			set32(atcphy->regs.cio4_power, BIT(4));
			if (atcphy->hw->cio4_iso_reg == 0x2c) {
				writel(0, atcphy->regs.cio4_power + 0x14);
				writel(1, atcphy->regs.cio4_power + 0x18);
			}
		}
	}
	if (!ret) {
		atcphy->mode = target_mode;
		atcphy->dp_link_rate = -1;
		dev_info(atcphy->dev, "CIO4 DP enabled (mode=%d fixed=%u swap=%u)\n",
			 target_mode, atcphy->fixed_dp, atcphy->swap_lanes);
	}
	return ret;
}

static int t6040_dp_configure(struct apple_atcphy *atcphy,
			       struct phy_configure_opts_dp *opts)
{
	bool four_lane;
	unsigned int lanes;
	enum atcphy_dp_link_rate target_lr;
	int ret;

	guard(mutex)(&atcphy->lock);
	if (atcphy->mode != APPLE_ATCPHY_MODE_DP &&
	    atcphy->mode != APPLE_ATCPHY_MODE_USB3_DP) {
		if (opts->set_rate && !opts->link_rate) {
			if (atcphy->cio4_powered)
				core_set32(atcphy, 0x7000, BIT(0));
			atcphy->dp_link_rate = -1;
			return 0;
		}
		dev_warn(atcphy->dev, "CIO4 DP configure in non-DP mode %d\n", atcphy->mode);
		return -EPIPE;
	}
	four_lane = (atcphy->mode == APPLE_ATCPHY_MODE_DP);
	lanes = four_lane ? 4 : 2;

	if (opts->set_voltages ||
	    (opts->set_lanes && opts->lanes != lanes)) {
		dev_warn(atcphy->dev, "CIO4 DP unsupported opts (set_voltages=%u set_lanes=%u lanes=%u expected=%u)\n",
			 opts->set_voltages, opts->set_lanes, opts->lanes, lanes);
		return -EOPNOTSUPP;
	}
	if (!opts->set_rate)
		return 0;
	if (!opts->link_rate) {
		/* Native rate-zero disconnect leaves board calibration intact. */
		if (atcphy->cio4_powered)
			core_set32(atcphy, 0x7000, BIT(0));
		atcphy->dp_link_rate = -1;
		return 0;
	}
	if (opts->link_rate == 8100 && four_lane) {
		target_lr = ATCPHY_DP_LINK_RATE_HBR3;
	} else if (opts->link_rate == 5400) {
		target_lr = ATCPHY_DP_LINK_RATE_HBR2;
	} else {
		dev_warn(atcphy->dev, "CIO4 DP unsupported link rate %u Mb/s (lanes=%u fixed=%u)\n",
			 opts->link_rate, lanes, atcphy->fixed_dp);
		return -EOPNOTSUPP;
	}
	if (atcphy->dp_link_rate == target_lr)
		return 0;
	dev_info(atcphy->dev, "CIO4 DP configuring %u Mb/s (%u lanes, swap=%u, fixed=%u)\n",
		 opts->link_rate, lanes, atcphy->swap_lanes, atcphy->fixed_dp);
	if (target_lr == ATCPHY_DP_LINK_RATE_HBR3)
		ret = t6040_dp_apply(atcphy, t6040_dp_hbr3, ARRAY_SIZE(t6040_dp_hbr3));
	else
		ret = t6040_dp_apply_typec_hbr2(atcphy, four_lane);
	if (!ret) {
		atcphy->dp_link_rate = target_lr;
		dev_info(atcphy->dev, "CIO4 DP %u Mb/s PLL locked; %u lanes configured\n",
			 opts->link_rate, lanes);
	}
	return ret;
}
