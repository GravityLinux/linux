// SPDX-License-Identifier: GPL-2.0
//! Exclusive reset controls for bound devices.

use crate::{
    bindings,
    device::{Bound, Device},
    error::{from_err_ptr, to_result},
    prelude::*,
    str::CStr,
};
use core::{marker::PhantomData, ptr::NonNull};

/// An exclusive reference to a reset control.
pub struct Reset<'a> {
    control: NonNull<bindings::reset_control>,
    _device: PhantomData<&'a Device<Bound>>,
}

impl<'a> Reset<'a> {
    /// Request an exclusive reset controlled by this device.
    pub fn exclusive(dev: &'a Device<Bound>, name: &CStr) -> Result<Self> {
        // SAFETY: The consumer and NUL-terminated name are valid.
        let control = from_err_ptr(unsafe {
            bindings::__reset_control_get(
                dev.as_raw(),
                name.as_char_ptr(),
                0,
                bindings::reset_control_flags_RESET_CONTROL_EXCLUSIVE,
            )
        })?;
        Ok(Self {
            control: NonNull::new(control).ok_or(ENODEV)?,
            _device: PhantomData,
        })
    }

    /// Pulse the reset line. The caller must serialize access to the hardware.
    pub fn reset(&mut self) -> Result {
        // SAFETY: The object owns an exclusive reset control.
        to_result(unsafe { bindings::reset_control_reset(self.control.as_ptr()) })
    }
}

impl Drop for Reset<'_> {
    fn drop(&mut self) {
        // SAFETY: Self owns exactly one reference to the control.
        unsafe { bindings::reset_control_put(self.control.as_ptr()) };
    }
}

// SAFETY: The reset controller core serializes operations on its references,
// and operating this exclusive control requires a mutable reference.
unsafe impl Send for Reset<'_> {}
