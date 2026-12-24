// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Driver-local declarative macro for generating versioned `#[repr(C)]`
//! firmware wire structures across Apple Silicon AGX generations.
//!
//! By design this macro only generates byte-aligned wire record definitions,
//! their [`Default`] initializers, `SIZE`, `as_bytes()`, and compile-time
//! `align_of` / `SIZE` / `offset_of!` assertions—it cannot be used to branch
//! runtime logic or control flow.


use core::marker::PhantomData;

/// Byte-aligned (`align == 1`) little-endian `u16` wire field.
#[derive(Copy, Clone, Default, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct Le16([u8; 2]);

impl Le16 {
    #[inline]
    pub(crate) const fn new(v: u16) -> Self {
        Self(v.to_le_bytes())
    }
    #[inline]
    #[allow(dead_code)]
    pub(crate) const fn get(self) -> u16 {
        u16::from_le_bytes(self.0)
    }
}
impl From<u16> for Le16 {
    #[inline]
    fn from(v: u16) -> Self {
        Self::new(v)
    }
}

/// Byte-aligned (`align == 1`) little-endian `u32` wire field.
#[derive(Copy, Clone, Default, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct Le32([u8; 4]);

impl Le32 {
    #[inline]
    pub(crate) const fn new(v: u32) -> Self {
        Self(v.to_le_bytes())
    }
    #[inline]
    #[allow(dead_code)]
    pub(crate) const fn get(self) -> u32 {
        u32::from_le_bytes(self.0)
    }
}
impl From<u32> for Le32 {
    #[inline]
    fn from(v: u32) -> Self {
        Self::new(v)
    }
}

/// Byte-aligned (`align == 1`) little-endian `u64` wire field.
#[derive(Copy, Clone, Default, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct Le64([u8; 8]);

impl Le64 {
    #[inline]
    pub(crate) const fn new(v: u64) -> Self {
        Self(v.to_le_bytes())
    }
    #[inline]
    #[allow(dead_code)]
    pub(crate) const fn get(self) -> u64 {
        u64::from_le_bytes(self.0)
    }
}
impl From<u64> for Le64 {
    #[inline]
    fn from(v: u64) -> Self {
        Self::new(v)
    }
}

/// Byte-aligned (`align == 1`) 64-bit little-endian firmware GPU virtual-address
/// pointer referencing a firmware-visible structure of type `T`.
#[repr(C)]
pub(crate) struct FwPtr<T: ?Sized> {
    raw: [u8; 8],
    _marker: PhantomData<*const T>,
}

impl<T: ?Sized> Copy for FwPtr<T> {}
impl<T: ?Sized> Clone for FwPtr<T> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}
impl<T: ?Sized> Default for FwPtr<T> {
    #[inline]
    fn default() -> Self {
        Self::null()
    }
}
impl<T: ?Sized> Eq for FwPtr<T> {}
impl<T: ?Sized> PartialEq for FwPtr<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
}
impl<T: ?Sized> core::fmt::Debug for FwPtr<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "FwPtr({:#x})", self.va())
    }
}

impl<T: ?Sized> FwPtr<T> {
    #[inline]
    pub(crate) const fn null() -> Self {
        Self {
            raw: [0; 8],
            _marker: PhantomData,
        }
    }
    #[inline]
    pub(crate) const fn from_va(va: u64) -> Self {
        Self {
            raw: va.to_le_bytes(),
            _marker: PhantomData,
        }
    }
    #[inline]
    pub(crate) const fn va(self) -> u64 {
        u64::from_le_bytes(self.raw)
    }
    #[inline]
    #[allow(dead_code)]
    pub(crate) const fn is_null(self) -> bool {
        self.va() == 0
    }
    #[inline]
    #[allow(dead_code)]
    pub(crate) const fn cast<U: ?Sized>(self) -> FwPtr<U> {
        FwPtr {
            raw: self.raw,
            _marker: PhantomData,
        }
    }
}

const _: () = {
    assert!(core::mem::size_of::<Le16>() == 2 && core::mem::align_of::<Le16>() == 1);
    assert!(core::mem::size_of::<Le32>() == 4 && core::mem::align_of::<Le32>() == 1);
    assert!(core::mem::size_of::<Le64>() == 8 && core::mem::align_of::<Le64>() == 1);
    assert!(core::mem::size_of::<FwPtr<u8>>() == 8 && core::mem::align_of::<FwPtr<u8>>() == 1);
};

/// Marker trait for `#[repr(C)]`, `align == 1` byte-array wire structures safe
/// for direct in-place typed mutation inside firmware DMA or staging buffers.
///
/// # Safety
/// Implementors MUST be `#[repr(C)]` with `align_of::<Self>() == 1` and contain
/// only byte arrays, `Le16`/`Le32`/`Le64`, `FwPtr<T>`, or nested `WireStruct`
/// fields where every bit pattern (including all-zeroes) is valid.
pub(crate) unsafe trait WireStruct: Sized {
    const WIRE_SIZE: usize = core::mem::size_of::<Self>();

    #[inline]
    fn wire_as_bytes(&self) -> &[u8] {
        // SAFETY: Guaranteed by the `WireStruct` contract.
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::WIRE_SIZE) }
    }

    #[inline]
    #[allow(dead_code)]
    fn wire_as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: Guaranteed by the `WireStruct` contract.
        unsafe {
            core::slice::from_raw_parts_mut(core::ptr::from_mut(self).cast(), Self::WIRE_SIZE)
        }
    }

    #[inline]
    #[allow(dead_code)]
    fn wire_init_in_slice(buf: &mut [u8]) -> Result<&mut Self, crate::fw::WireError> {
        if buf.len() < Self::WIRE_SIZE {
            return Err(crate::fw::WireError::InvalidSize);
        }
        buf[..Self::WIRE_SIZE].fill(0);
        // SAFETY: `align_of::<Self>() == 1` and all-zero is valid for `WireStruct`.
        Ok(unsafe { &mut *buf.as_mut_ptr().cast::<Self>() })
    }

    #[inline]
    #[allow(dead_code)]
    fn wire_from_bytes(buf: &[u8]) -> Result<&Self, crate::fw::WireError> {
        if buf.len() < Self::WIRE_SIZE {
            return Err(crate::fw::WireError::InvalidSize);
        }
        // SAFETY: `align_of::<Self>() == 1` and all bit patterns are valid for `WireStruct`.
        Ok(unsafe { &*buf.as_ptr().cast::<Self>() })
    }

    #[inline]
    #[allow(dead_code)]
    fn wire_from_bytes_mut(buf: &mut [u8]) -> Result<&mut Self, crate::fw::WireError> {
        if buf.len() < Self::WIRE_SIZE {
            return Err(crate::fw::WireError::InvalidSize);
        }
        // SAFETY: `align_of::<Self>() == 1` and all bit patterns are valid for `WireStruct`.
        Ok(unsafe { &mut *buf.as_mut_ptr().cast::<Self>() })
    }
}

/// Invoke `$t` when `$tag` matches the tag predicate, else `$f`.
///
/// Supported predicates:
/// - `[! Tag]` — matches any variant other than `Tag`.
/// - `[Tag1, Tag2, ...]` — matches when `$tag` is listed.
macro_rules! __wire_match_tags {
    (G13,  [! G13],  { $($t:tt)* }, { $($f:tt)* }) => { $($f)* };
    (G14,  [! G14],  { $($t:tt)* }, { $($f:tt)* }) => { $($f)* };
    (G14X, [! G14X], { $($t:tt)* }, { $($f:tt)* }) => { $($f)* };
    (G16G, [! G16G], { $($t:tt)* }, { $($f:tt)* }) => { $($f)* };
    (G16S, [! G16S], { $($t:tt)* }, { $($f:tt)* }) => { $($f)* };
    (G16C, [! G16C], { $($t:tt)* }, { $($f:tt)* }) => { $($f)* };
    (G17P, [! G17P], { $($t:tt)* }, { $($f:tt)* }) => { $($f)* };
    (G17G, [! G17G], { $($t:tt)* }, { $($f:tt)* }) => { $($f)* };
    ($tag:ident, [! $other:ident], { $($t:tt)* }, { $($f:tt)* }) => { $($t)* };

    (G13,  [G13  $(, $rest:ident)* $(,)?], { $($t:tt)* }, { $($f:tt)* }) => { $($t)* };
    (G14,  [G14  $(, $rest:ident)* $(,)?], { $($t:tt)* }, { $($f:tt)* }) => { $($t)* };
    (G14X, [G14X $(, $rest:ident)* $(,)?], { $($t:tt)* }, { $($f:tt)* }) => { $($t)* };
    (G16G, [G16G $(, $rest:ident)* $(,)?], { $($t:tt)* }, { $($f:tt)* }) => { $($t)* };
    (G16S, [G16S $(, $rest:ident)* $(,)?], { $($t:tt)* }, { $($f:tt)* }) => { $($t)* };
    (G16C, [G16C $(, $rest:ident)* $(,)?], { $($t:tt)* }, { $($f:tt)* }) => { $($t)* };
    (G17P, [G17P $(, $rest:ident)* $(,)?], { $($t:tt)* }, { $($f:tt)* }) => { $($t)* };
    (G17G, [G17G $(, $rest:ident)* $(,)?], { $($t:tt)* }, { $($f:tt)* }) => { $($t)* };

    ($tag:ident, [$head:ident, $($rest:ident),+ $(,)?], { $($t:tt)* }, { $($f:tt)* }) => {
        __wire_match_tags!($tag, [$($rest),+], { $($t)* }, { $($f)* });
    };
    ($tag:ident, [$head:ident $(,)?], { $($t:tt)* }, { $($f:tt)* }) => {
        $($f)*
    };
}

/// Filter a field table for one concrete chip variant and emit the `#[repr(C)]`
/// struct, [`Default`], `SIZE`, `as_bytes()`, and compile-time layout assertions.
macro_rules! __wire_filter_fields {
    (
        @emit $name:ident,
        size: $sz:expr,
        offsets: [ $( $off_field:ident == $off_val:expr ),* $(,)? ],
        acc: [ $( ( $(#[$fmeta:meta])* $fvis:vis $fname:ident : $fty:ty = $fdef:expr ) ),* $(,)? ],
        rest: {}
    ) => {
        #[derive(Copy, Clone)]
        #[repr(C)]
        pub(crate) struct $name {
            $(
                $(#[$fmeta])*
                $fvis $fname : $fty,
            )*
        }

        impl Default for $name {
            fn default() -> Self {
                Self {
                    $( $fname : $fdef, )*
                }
            }
        }

        // SAFETY: Compile-time asserted `align_of == 1` and all fields are byte arrays / `WireStruct`.
        unsafe impl crate::fw::wire::WireStruct for $name {}

        impl $name {
            pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

            pub(crate) fn as_bytes(&self) -> &[u8] {
                <Self as crate::fw::wire::WireStruct>::wire_as_bytes(self)
            }

            #[allow(dead_code)]
            pub(crate) fn init_in_slice(buf: &mut [u8]) -> Result<&mut Self, crate::fw::WireError> {
                <Self as crate::fw::wire::WireStruct>::wire_init_in_slice(buf)
            }
        }

        const _: () = {
            assert!(core::mem::align_of::<$name>() == 1);
            assert!(<$name>::SIZE == $sz);
            $( assert!(core::mem::offset_of!($name, $off_field) == $off_val); )*
        };
    };

    // Conditional field: `[Tag1, Tag2]` or `[! Tag]`
    (
        @step $name:ident, $tag:ident,
        size: $sz:expr,
        offsets: $offs:tt,
        acc: [ $($acc:tt)* ],
        rest: {
            [ $($pred:tt)+ ]
            $(#[$fmeta:meta])* $fvis:vis $fname:ident : $fty:ty = $fdef:expr,
            $($tail:tt)*
        }
    ) => {
        __wire_match_tags!(
            $tag,
            [$($pred)+],
            {
                __wire_filter_fields!(
                    @step $name, $tag,
                    size: $sz,
                    offsets: $offs,
                    acc: [ $($acc)* ( $(#[$fmeta])* $fvis $fname : $fty = $fdef ), ],
                    rest: { $($tail)* }
                );
            },
            {
                __wire_filter_fields!(
                    @step $name, $tag,
                    size: $sz,
                    offsets: $offs,
                    acc: [ $($acc)* ],
                    rest: { $($tail)* }
                );
            }
        );
    };

    // Unconditional field: `$(#[$meta])* $vis $field: $ty = $def,`
    (
        @step $name:ident, $tag:ident,
        size: $sz:expr,
        offsets: $offs:tt,
        acc: [ $($acc:tt)* ],
        rest: {
            $(#[$fmeta:meta])* $fvis:vis $fname:ident : $fty:ty = $fdef:expr,
            $($tail:tt)*
        }
    ) => {
        __wire_filter_fields!(
            @step $name, $tag,
            size: $sz,
            offsets: $offs,
            acc: [ $($acc)* ( $(#[$fmeta])* $fvis $fname : $fty = $fdef ), ],
            rest: { $($tail)* }
        );
    };

    // End of field list: transition to `@emit`.
    (
        @step $name:ident, $tag:ident,
        size: $sz:expr,
        offsets: $offs:tt,
        acc: [ $($acc:tt)* ],
        rest: {}
    ) => {
        __wire_filter_fields!(
            @emit $name,
            size: $sz,
            offsets: $offs,
            acc: [ $($acc)* ],
            rest: {}
        );
    };
}

/// Generate one `#[repr(C)]` wire struct per named chip variant from a single
/// field table, including [`Default`], `SIZE`, `as_bytes()`, and compile-time
/// size and offset assertions.
macro_rules! wire_struct_variants {
    (
        variants: [
            $(
                $name:ident => $tag:ident {
                    size: $sz:expr,
                    offsets: [ $( $off_field:ident == $off_val:expr ),* $(,)? ] $(,)?
                }
            ),+ $(,)?
        ];
        fields: $fields:tt
    ) => {
        $(
            __wire_filter_fields!(
                @step $name, $tag,
                size: $sz,
                offsets: [ $( $off_field == $off_val ),* ],
                acc: [],
                rest: $fields
            );
        )+
    };
}
