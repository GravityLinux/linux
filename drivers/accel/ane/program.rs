// SPDX-License-Identifier: GPL-2.0
// Copyright 2026 The Gravity Linux Contributors

//! Validator and resource layouts for the verified T8142 FP16 tasks.

use kernel::prelude::*;

mod cnn;

const TENSOR_SIZE: usize = 0x4000;
const POINTWISE_BYTES: usize = 308;
pub(crate) const MAX_TEXT_BYTES: usize = cnn::CONV_RELU.len() * 4;
pub(crate) const MAX_BINDINGS: usize = 3;
pub(crate) const TENSOR_PAGES: usize = 10;

#[derive(Clone, Copy)]
pub(crate) struct Resource {
    pub(crate) id: u32,
    pub(crate) selector: u32,
    pub(crate) size: usize,
    pub(crate) span: usize,
    pub(crate) page: usize,
    pub(crate) output: bool,
}

const INPUT: Resource = Resource {
    id: 1,
    selector: 6,
    size: TENSOR_SIZE,
    span: TENSOR_SIZE,
    page: 1,
    output: false,
};
const OUTPUT: Resource = Resource {
    id: 0,
    selector: 5,
    size: TENSOR_SIZE,
    span: TENSOR_SIZE,
    page: 6,
    output: true,
};
const POINTWISE: [Resource; 2] = [INPUT, OUTPUT];
const POOLING: [Resource; 2] = [
    INPUT,
    Resource {
        span: TENSOR_SIZE / 2,
        ..OUTPUT
    },
];
const CONVOLUTION: [Resource; 3] = [
    Resource {
        size: 0x10000,
        span: 0x10000,
        ..INPUT
    },
    Resource {
        id: 4,
        selector: 7,
        size: 0x2000,
        span: 0x2000,
        page: 5,
        output: false,
    },
    Resource {
        size: 0x10000,
        span: 0x10000,
        ..OUTPUT
    },
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Program {
    Double,
    Square,
    ConvRelu,
    MaxPool,
}

impl Program {
    /// Verify the entire stream before regenerating it for DMA. All address
    /// selectors, strides, external spans and SRAM ranges have fixed bounds.
    ///
    /// GEM binding checks authorize the host buffers. This check confines
    /// the native task's accesses to verified DMA and SRAM ranges.
    /// See `Documentation/accel/apple-ane.rst` for the isolation requirements.
    pub(crate) fn validate(bytes: &[u8]) -> Result<Self> {
        for program in [Self::Double, Self::Square, Self::ConvRelu, Self::MaxPool] {
            if program
                .text()
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .eq(bytes.iter().copied())
            {
                return Ok(program);
            }
        }
        Err(EOPNOTSUPP)
    }

    pub(crate) fn resources(self) -> &'static [Resource] {
        match self {
            Self::Double | Self::Square => &POINTWISE,
            Self::ConvRelu => &CONVOLUTION,
            Self::MaxPool => &POOLING,
        }
    }

    pub(crate) fn uses_zero_resource(self) -> bool {
        matches!(self, Self::Double | Self::Square)
    }

    pub(crate) fn text(self) -> &'static [u32] {
        const DOUBLE: [u32; POINTWISE_BYTES / 4] = pointwise_text(false);
        const SQUARE: [u32; POINTWISE_BYTES / 4] = pointwise_text(true);
        match self {
            Self::Double => &DOUBLE,
            Self::Square => &SQUARE,
            Self::ConvRelu => &cnn::CONV_RELU,
            Self::MaxPool => &cnn::MAX_POOL,
        }
    }
}

const fn pointwise_text(square: bool) -> [u32; POINTWISE_BYTES / 4] {
    // Packet headers select contiguous registers, a masked register set,
    // or an address with the given binding selector.
    const fn contiguous(reg: u32, words: u32) -> u32 {
        reg | ((words - 1) << 15)
    }
    const fn masked(reg: u32, mask: u32) -> u32 {
        0x80000000 | (mask << 15) | reg
    }
    const fn qualified(reg: u32, selector: u32, words: u32) -> u32 {
        0x20000000 | (selector << 23) | contiguous(reg, words)
    }

    let row = 64;
    let plane = row * 16;
    let packed_row = 32;
    let packed_plane = packed_row * 16;
    let tile_pitch = 0x210;
    let tile_size = tile_pitch * 16;
    let alu = 0x80000 | if square { 4 } else { 0 };

    [
        // One task, followed by the nine-word task header.
        1,
        0,
        0,
        0,
        ((POINTWISE_BYTES / 4 - 4) as u32) << 16,
        0,
        0x04000068,
        0,
        0x00fff868,
        0,
        0,
        0,
        9,
        contiguous(0x1540, 1),
        0x80,
        contiguous(1, 2),
        16,
        16,
        masked(5, 0x2a81),
        16,
        16,
        16,
        0x30,
        0x44,
        0,
        masked(0x1342, 0x619),
        0xce,
        0xce,
        row,
        plane,
        row,
        plane,
        contiguous(0x135a, 2),
        0x01002031,
        0x01002031,
        contiguous(0x1041, 2),
        0x00500172,
        0x00500172,
        masked(0x1045, 0x30ff),
        packed_row,
        tile_pitch,
        packed_plane,
        packed_plane,
        tile_size,
        packed_row,
        tile_pitch,
        packed_plane,
        packed_plane,
        0x0050017a,
        2 * tile_size,
        contiguous(0x1140, 1),
        alu,
        masked(0x1444, 0x201),
        row,
        plane,
        0x01302031,
        masked(0x1640, 0x621),
        0x12,
        0x00a000a0,
        0,
        0x007f0000,
        0x20010701,
        qualified(0x1344, 6, 2),
        0,
        0,
        qualified(0x134a, 6, 2),
        0,
        0,
        qualified(0x1442, 5, 2),
        0,
        0,
        qualified(0x1340, 4, 1),
        0x21,
        qualified(0x1341, 4, 1),
        0x21,
        qualified(0x1440, 4, 1),
        0x01000021,
    ]
}
