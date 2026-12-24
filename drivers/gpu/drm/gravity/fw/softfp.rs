// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Minimal integer-only IEEE-754 single-precision (`f32`) arithmetic for
//! firmware power-controller calibration during GPU cold boot.
//!
//! Kernel code on `arm64` cannot touch hardware FP/SIMD registers during normal
//! probe execution. Since power-controller PID coefficients are computed once
//! during firmware bringup, simple software arithmetic avoids FPU context
//! switching while producing firmware-compatible `f32` bit patterns.

#![expect(dead_code)]

use core::ops;

/// Software IEEE-754 binary32 value stored as raw little-endian bits.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct SoftF32(u32);

#[derive(Copy, Clone, Debug)]
struct Unpacked {
    sign: bool,
    exp: i32,
    frac: i64,
}

impl SoftF32 {
    pub(crate) const ZERO: Self = Self(0x0000_0000);
    pub(crate) const ONE: Self = Self(0x3f80_0000);
    pub(crate) const NEG_INF: Self = Self(0xff80_0000);
    pub(crate) const POS_INF: Self = Self(0x7f80_0000);

    #[inline]
    pub(crate) const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    #[inline]
    pub(crate) const fn to_bits(self) -> u32 {
        self.0
    }

    #[inline]
    pub(crate) const fn is_finite(self) -> bool {
        (self.0 & 0x7f80_0000) != 0x7f80_0000
    }

    /// Construct from a nonnegative 32-bit integer without hardware FPU.
    pub(crate) const fn from_u32(val: u32) -> Self {
        if val == 0 {
            return Self::ZERO;
        }
        Unpacked {
            sign: false,
            exp: 31,
            frac: (val as i64) << 1,
        }
        .pack()
    }

    /// Truncate a finite nonnegative value to `u32`, returning `None` on
    /// negative, infinite, NaN, or overflowing inputs.
    pub(crate) const fn to_u32_checked(self) -> Option<u32> {
        if !self.is_finite() {
            return None;
        }
        if (self.0 & 0x8000_0000) != 0 && (self.0 & 0x7fff_ffff) != 0 {
            return None;
        }
        let exp = ((self.0 >> 23) & 0xff) as i32 - 127;
        if exp < 0 {
            return Some(0);
        }
        if exp > 31 {
            return None;
        }
        let frac = (self.0 & 0x007f_ffff) | 0x0080_0000;
        Some(if exp >= 23 {
            frac << (exp - 23)
        } else {
            frac >> (23 - exp)
        })
    }

    const fn unpack(self) -> Unpacked {
        if (self.0 & 0x7fff_ffff) == 0 {
            return Unpacked {
                sign: (self.0 & 0x8000_0000) != 0,
                exp: 0,
                frac: 0,
            };
        }
        Unpacked {
            sign: (self.0 & 0x8000_0000) != 0,
            exp: ((self.0 >> 23) & 0xff) as i32 - 127,
            frac: (((self.0 & 0x007f_ffff) | 0x0080_0000) as i64) << 9,
        }
        .norm()
    }
}

impl Unpacked {
    const fn is_zero(&self) -> bool {
        self.frac == 0 || self.exp < -126
    }

    const fn is_inf(&self) -> bool {
        self.exp > 127
    }

    const fn norm(mut self) -> Self {
        if self.frac == 0 {
            return Self {
                sign: self.sign,
                exp: 0,
                frac: 0,
            };
        }
        let lz = self.frac.leading_zeros() as i32;
        if lz > 31 {
            self.frac <<= lz - 31;
            self.exp -= lz - 31;
        } else if lz < 31 {
            self.frac >>= 31 - lz;
            self.exp += 31 - lz;
        }
        if self.is_zero() {
            return Self {
                sign: self.sign,
                exp: 0,
                frac: 0,
            };
        }
        self
    }

    const fn align(a: &mut Self, b: &mut Self) {
        if a.is_zero() {
            a.exp = b.exp;
        } else if b.is_zero() {
            b.exp = a.exp;
        } else if a.exp > b.exp {
            let d = a.exp - b.exp;
            if d > 32 {
                b.frac = 0;
            } else {
                b.frac >>= d;
            }
            b.exp = a.exp;
        } else if b.exp > a.exp {
            let d = b.exp - a.exp;
            if d > 32 {
                a.frac = 0;
            } else {
                a.frac >>= d;
            }
            a.exp = b.exp;
        }
    }

    const fn add(mut self, mut other: Self) -> Self {
        Self::align(&mut self, &mut other);
        if self.sign == other.sign {
            self.frac += other.frac;
        } else {
            self.frac -= other.frac;
        }
        if self.frac < 0 {
            self.sign = !self.sign;
            self.frac = -self.frac;
        }
        self
    }

    const fn mul(self, other: Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self {
                sign: self.sign != other.sign,
                exp: 0,
                frac: 0,
            };
        }
        Self {
            sign: self.sign != other.sign,
            exp: self.exp + other.exp,
            frac: ((self.frac >> 8) * (other.frac >> 8)) >> 16,
        }
    }

    const fn div(self, other: Self) -> Self {
        if other.frac == 0 || self.is_inf() {
            return Self {
                sign: self.sign != other.sign,
                exp: 128,
                frac: 1,
            };
        }
        if self.is_zero() {
            return Self {
                sign: self.sign != other.sign,
                exp: 0,
                frac: 0,
            };
        }
        Self {
            sign: self.sign != other.sign,
            exp: self.exp - other.exp,
            frac: (self.frac << 24) / (other.frac >> 8),
        }
    }

    const fn pack(mut self) -> SoftF32 {
        self = self.norm();
        if !self.is_zero() {
            self.frac += 0x100;
            self = self.norm();
        }
        if self.is_inf() {
            return if self.sign {
                SoftF32::NEG_INF
            } else {
                SoftF32::POS_INF
            };
        }
        if self.is_zero() {
            return if self.sign {
                SoftF32(0x8000_0000)
            } else {
                SoftF32::ZERO
            };
        }
        let sign_bit = if self.sign { 1u32 << 31 } else { 0 };
        let exp_bits = ((self.exp + 127) as u32) << 23;
        let mant_bits = ((self.frac >> 9) & 0x007f_ffff) as u32;
        SoftF32(sign_bit | exp_bits | mant_bits)
    }
}

impl ops::Neg for SoftF32 {
    type Output = Self;

    #[inline]
    fn neg(self) -> Self {
        Self(self.0 ^ 0x8000_0000)
    }
}

impl ops::Add for SoftF32 {
    type Output = Self;

    #[inline]
    fn add(self, rhs: Self) -> Self {
        self.unpack().add(rhs.unpack()).pack()
    }
}

impl ops::Sub for SoftF32 {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: Self) -> Self {
        self.unpack().add((-rhs).unpack()).pack()
    }
}

impl ops::Mul for SoftF32 {
    type Output = Self;

    #[inline]
    fn mul(self, rhs: Self) -> Self {
        self.unpack().mul(rhs.unpack()).pack()
    }
}

impl ops::Div for SoftF32 {
    type Output = Self;

    #[inline]
    fn div(self, rhs: Self) -> Self {
        self.unpack().div(rhs.unpack()).pack()
    }
}
