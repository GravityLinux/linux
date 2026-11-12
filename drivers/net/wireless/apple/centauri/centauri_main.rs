// SPDX-License-Identifier: GPL-2.0-only

//! N1 cold firmware/controller core and independently selectable radio frontends.

use kernel::prelude::*;

mod centauri_net;

#[cfg(CONFIG_CENTAURI_BT)]
mod centauri_bluetooth;
#[cfg(CONFIG_CENTAURI_BT)]
mod centauri_bluetooth_cold;
mod centauri_bootstrap;
mod centauri_control;
mod centauri_firmware;
mod centauri_radio;
mod centauri_wifi_caps;
mod centauri_wifi_connection;
mod centauri_wifi_data;
mod centauri_wifi_link;
mod centauri_wifi_queues;
mod centauri_wifi_scan;

module! {
    type: CentauriModule,
    name: "centauri",
    authors: ["Gravity Linux Contributors"],
    description: "Apple N1 firmware controller and wireless transport",
    license: "GPL",
}

unsafe extern "C" {
    fn centauri_bootstrap_register() -> i32;
    fn centauri_bootstrap_unregister();
    fn centauri_reset_quiesce();
    fn centauri_reset_exit();
    fn centauri_radio_register() -> i32;
    fn centauri_radio_unregister();
    #[cfg(CONFIG_CENTAURI_BT)]
    fn centauri_bt_register() -> i32;
    #[cfg(CONFIG_CENTAURI_BT)]
    fn centauri_bt_unregister();
}

struct CentauriModule;
impl kernel::Module for CentauriModule {
    fn init(_: &'static ThisModule) -> Result<Self> {
        // SAFETY: Init owns registration, and consumers precede the supplier
        // whose firmware completion may rescan their PCI functions.
        kernel::error::to_result(unsafe { centauri_radio_register() })?;
        #[cfg(CONFIG_CENTAURI_BT)]
        if let Err(error) = kernel::error::to_result(unsafe { centauri_bt_register() }) {
            // SAFETY: Roll back the successful Wi-Fi registration.
            unsafe { centauri_radio_unregister() };
            return Err(error);
        }
        if let Err(error) = kernel::error::to_result(unsafe { centauri_bootstrap_register() }) {
            // SAFETY: Roll back successful consumers before returning failure.
            unsafe {
                #[cfg(CONFIG_CENTAURI_BT)]
                centauri_bt_unregister();
                centauri_radio_unregister();
            }
            return Err(error);
        }
        Ok(Self)
    }
}

impl Drop for CentauriModule {
    fn drop(&mut self) {
        // SAFETY: Stop recovery first. Consumers release their DMA/HCI/netdev
        // registrations before the supplier. With all drivers unregistered,
        // reset each physical controller to a fresh bootstrap for reload.
        unsafe {
            centauri_reset_quiesce();
            #[cfg(CONFIG_CENTAURI_BT)]
            centauri_bt_unregister();
            centauri_radio_unregister();
            centauri_bootstrap_unregister();
            centauri_reset_exit();
        }
    }
}

#[cfg(CONFIG_CENTAURI_BT)]
fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}
#[cfg(CONFIG_CENTAURI_BT)]
fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
#[cfg(CONFIG_CENTAURI_BT)]
fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

#[cfg(CONFIG_CENTAURI_BT)]
#[derive(Clone, Copy, Default)]
struct Buffer {
    flags: u32,
    address: u64,
    tag: u32,
}
#[cfg(CONFIG_CENTAURI_BT)]
impl Buffer {
    fn bytes(&self) -> [u8; 16] {
        let mut result = [0; 16];
        result[..4].copy_from_slice(&self.flags.to_le_bytes());
        result[4..12].copy_from_slice(&self.address.to_le_bytes());
        result[12..].copy_from_slice(&self.tag.to_le_bytes());
        result
    }
}
