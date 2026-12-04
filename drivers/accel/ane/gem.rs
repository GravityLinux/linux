// SPDX-License-Identifier: GPL-2.0
// Copyright 2026 The Gravity Linux Contributors

use crate::driver::{AneDevice, AneDrmDriver};
use kernel::{drm::gem, page, prelude::*, sync::aref::ARef};

// Leave room for the task stream and address-space guards in the 32-bit M1
// engine aperture. This is an allocation ceiling, not a physical RAM claim.
pub(crate) const MAX_BO_SIZE: u64 = 1 << 30;

#[pin_data]
pub(crate) struct AneObject {}

#[vtable]
impl gem::DriverObject for AneObject {
    type Driver = AneDrmDriver;
    type Args = ();

    fn new(_dev: &AneDevice, _size: usize, _args: ()) -> impl PinInit<Self, Error> {
        try_pin_init!(AneObject {})
    }

    fn create_imported(_dev: &AneDevice, _size: usize) -> impl PinInit<Self, Error> {
        try_pin_init!(AneObject {})
    }
}

impl AneObject {
    pub(crate) fn allocate(dev: &AneDevice, size: u64) -> Result<ARef<gem::shmem::Object<Self>>> {
        if size == 0 || size > MAX_BO_SIZE {
            return Err(EINVAL);
        }
        let size = page::page_align(size.try_into()?).ok_or(EOVERFLOW)?;
        gem::shmem::Object::new(dev, size, Default::default(), ())
    }
}
