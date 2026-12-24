// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Rust core for the Apple Silicon Display Coprocessor (DCP) driver.
//!
//! Architecture:
//! - Shared low-level transports (`rtkit`, `mailbox`, `afk`, `second_host`)
//!   live in `kernel::soc::apple` so GPU, AOP, and DCP share them.
//! - `wire`: untrusted byte-aligned firmware primitives & typed `IomfbMethod`.
//! - `iomfb_rpc`: zero-trust 6-context IOMFB shmem RPC engine with internal
//!   `register_dispatch_table` and call-stack depth/name tracking.
//! - `iface`: Option-2 narrow subsystem traits (`DcpDisplay`, `DcpBacklight`,
//!   `DcpAudio`, `DcpDptx`) bundled into `DcpDevice`.
//! - `common`: shared chip-agnostic DCP helpers (DART `MemTable`, parsers,
//!   mode/VRR/brightness math, swap tracking, DPTX/AV helpers).
//! - `hw`: thin per-chip backends (`m1`, `m4`, `a18_pro`).

#![allow(dead_code)]

pub mod common;
pub mod iface;
pub mod iomfb_engine;
pub mod iomfb_host;
pub mod iomfb_rpc;
pub mod iomfb_tables;
pub mod wire;
pub mod hw;
pub mod ffi;
