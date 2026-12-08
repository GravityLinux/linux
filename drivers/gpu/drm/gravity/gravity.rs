// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Apple Silicon AGX GPU DRM driver (Gravity).
//!
//! Unified Rust DRM driver targeting Apple Silicon AGX GPUs across M1/M2
//! (`G13`/`G14`), Base M4 (`G16G`), M4 Pro/Max (`G16S`/`G16C`), A18 Pro /
//! MacBook Neo (`G17P`), and M5 (`G17G`).

use crate::driver::GravityPlatformDriver;

mod alloc;
mod boot;
mod channel;
mod control;
mod driver;
mod dt;
mod file;
mod flight;
mod fw;
mod gem;
mod hw;
mod mem;
mod mmu;
mod pgtable;
mod pool;
mod power;
mod queue;
mod rx;
mod sched;
mod slots;
mod sync;
mod transport;

kernel::module_platform_driver! {
    type: GravityPlatformDriver,
    name: "gravity",
    authors: ["The Gravity Linux Contributors"],
    description: "Apple AGX GPU DRM driver (Gravity)",
    license: "GPL v2",
}
