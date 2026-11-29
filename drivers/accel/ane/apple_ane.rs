// SPDX-License-Identifier: GPL-2.0
// Copyright 2026 The Gravity Linux Contributors

//! Apple Neural Engine compute-accelerator driver.
//!
//! Native task-manager behavior is based on Eileen Yoon's Asahi ANE work.
//! T8142 boots its resident firmware and executes validated native tasks.

mod driver;
mod file;
mod firmware;
mod gem;
mod job;
mod program;

kernel::module_platform_driver! {
    type: driver::AnePlatformDriver,
    name: "apple_ane",
    authors: ["The Gravity Linux Contributors"],
    description: "Apple Neural Engine compute accelerator",
    license: "GPL",
}
