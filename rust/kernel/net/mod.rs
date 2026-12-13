// SPDX-License-Identifier: GPL-2.0

//! Networking.

#[cfg(CONFIG_RUST_PHYLIB_ABSTRACTIONS)]
pub mod phy;

pub mod netdevice;
pub mod netlink;
pub mod skbuff;

#[cfg(CONFIG_RUST_CFG80211_ABSTRACTIONS)]
pub mod cfg80211;

pub mod napi;
