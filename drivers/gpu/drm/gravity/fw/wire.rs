// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Driver-local declarative macro for generating versioned `#[repr(C)]`
//! firmware wire structures across Apple Silicon AGX generations.
//!
//! By design this macro only generates byte-aligned wire record definitions,
//! their [`Default`] initializers, `SIZE`, `as_bytes()`, and compile-time
//! `align_of` / `SIZE` / `offset_of!` assertions—it cannot be used to branch
//! runtime logic or control flow.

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

        impl $name {
            pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

            pub(crate) fn as_bytes(&self) -> &[u8] {
                // SAFETY: Every field is a byte array or `align == 1` wire record.
                unsafe {
                    core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE)
                }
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
