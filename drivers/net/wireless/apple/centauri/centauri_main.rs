// SPDX-License-Identifier: GPL-2.0-only

//! N1 cold firmware/controller core and independently selectable radio frontends.

use kernel::prelude::*;

mod centauri_net;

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
}

struct CentauriModule;
impl kernel::Module for CentauriModule {
    fn init(_: &'static ThisModule) -> Result<Self> {
        // SAFETY: Init owns registration, and consumers precede the supplier
        // whose firmware completion may rescan their PCI functions.
        kernel::error::to_result(unsafe { centauri_radio_register() })?;
        if let Err(error) = kernel::error::to_result(unsafe { centauri_bootstrap_register() }) {
            // SAFETY: Roll back successful consumers before returning failure.
            unsafe {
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
            centauri_radio_unregister();
            centauri_bootstrap_unregister();
            centauri_reset_exit();
        }
    }
}
