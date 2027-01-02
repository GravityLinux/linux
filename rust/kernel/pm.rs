// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright 2026 The Gravity Linux Contributors

//! Named firmware power-domain attachments with balanced runtime activation.
//!
//! The device binding owns every attachment. A temporary activation borrows
//! the owner so that all usage counts are released before domain detachment.

use crate::{
    bindings,
    device::{Bound, Device},
    error::{from_err_ptr, to_result},
    prelude::*,
    str::CStr,
};

/// Power-domain attachments owned for a consumer's bound lifetime.
pub struct DomainAttachments<'bound> {
    devices: KVec<*mut bindings::device>,
    active: KVec<bool>,
    parent: &'bound Device<Bound>,
}

impl<'bound> DomainAttachments<'bound> {
    /// Attach every OF-described power domain to a bound consumer.
    pub fn attach(parent: &'bound Device<Bound>) -> Result<Self> {
        // SAFETY: `parent` remains bound throughout this attachment's lifetime.
        let count = unsafe {
            bindings::of_count_phandle_with_args(
                (*parent.as_raw()).of_node,
                c"power-domains".as_char_ptr(),
                c"#power-domain-cells".as_char_ptr(),
            )
        };
        let count = if count == ENOENT.to_errno() {
            0
        } else {
            to_result(count)?;
            usize::try_from(count)?
        };
        let mut domains = Self {
            devices: KVec::with_capacity(count, GFP_KERNEL)?,
            active: KVec::with_capacity(count, GFP_KERNEL)?,
            parent,
        };
        for index in 0..count {
            // SAFETY: The index belongs to the validated firmware list; each
            // returned virtual device is owned until dev_pm_domain_detach.
            let dev = from_err_ptr(unsafe {
                bindings::dev_pm_domain_attach_by_id(parent.as_raw(), index as u32)
            })?;
            if dev.is_null() {
                return Err(ENODEV);
            }
            // Capacity was reserved before attaching, so this cannot allocate.
            if let Err(error) = domains.devices.push(dev, GFP_KERNEL) {
                // SAFETY: This attachment has not been stored or exposed.
                unsafe { bindings::dev_pm_domain_detach(dev, true) };
                return Err(error.into());
            }
            domains.active.push(false, GFP_KERNEL)?;
        }
        Ok(domains)
    }

    /// Whether the consumer has no firmware power-domain references.
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    fn named_index(&self, name: &CStr) -> Result<usize> {
        // SAFETY: The bound parent and its OF node outlive these attachments;
        // both property name and requested name are terminated strings.
        let index = unsafe {
            bindings::of_property_match_string(
                (*self.parent.as_raw()).of_node,
                c"power-domain-names".as_char_ptr(),
                name.as_char_ptr(),
            )
        };
        to_result(index)?;
        Ok(usize::try_from(index)?)
    }

    /// Keep one domain active until explicitly suspended or detached.
    pub fn activate_named(&mut self, name: &CStr) -> Result {
        let index = self.named_index(name)?;
        let &dev = self.devices.get(index).ok_or(EINVAL)?;
        if !self.active[index] {
            // SAFETY: This device belongs to a live attachment.
            to_result(unsafe { bindings::pm_runtime_resume_and_get(dev) })?;
            self.active[index] = true;
        }
        Ok(())
    }

    /// Release the persistent activation created by `activate_named`.
    pub fn deactivate_named(&mut self, name: &CStr) -> Result {
        let index = self.named_index(name)?;
        if *self.active.get(index).ok_or(EINVAL)? {
            self.active[index] = false;
            // SAFETY: This attachment owns a runtime-PM reference.
            to_result(unsafe { bindings::pm_runtime_put_sync(self.devices[index]) })?;
        }
        Ok(())
    }

    /// Activate one attached domain selected by its firmware name.
    pub fn resume_named(&self, name: &CStr) -> Result<ActiveDomain<'_, 'bound>> {
        let index = self.named_index(name)?;
        let &dev = self.devices.get(index).ok_or(EINVAL)?;
        // SAFETY: This device belongs to an attachment owned by `self`.
        to_result(unsafe { bindings::pm_runtime_resume_and_get(dev) })?;
        Ok(ActiveDomain {
            domains: self,
            index,
        })
    }

    /// Activate all domains, unwinding earlier activations on failure.
    pub fn resume(&self) -> Result<ActiveDomains<'_, 'bound>> {
        let mut active = ActiveDomains {
            domains: self,
            count: 0,
        };
        for &dev in &self.devices {
            // SAFETY: The attachment owns a live virtual device, and runtime
            // PM serializes concurrent usage-count and state transitions.
            to_result(unsafe { bindings::pm_runtime_resume_and_get(dev) })?;
            active.count += 1;
        }
        Ok(active)
    }

    /// Keep the parent device and every persistently activated domain awake
    /// across system suspend-to-idle.
    #[cfg(CONFIG_PM_SLEEP)]
    pub fn set_awake_path(&self) {
        // SAFETY: `self.parent` is a bound device valid during system suspend.
        unsafe { (*self.parent.as_raw()).power.set_wakeup_path(true) };
        for (index, &dev) in self.devices.iter().enumerate() {
            if self.active.get(index) == Some(&true) {
                // SAFETY: Each attachment holds a live virtual `struct device`.
                unsafe { (*dev).power.set_wakeup_path(true) };
            }
        }
    }

    /// Keep one attached domain out of `genpd`'s system-sleep `noirq`
    /// power-off/on sweep (for domains whose power state is sequenced by the
    /// consumer driver rather than blindly toggled by `genpd_resume_noirq()`).
    #[cfg(CONFIG_PM_SLEEP)]
    pub fn set_awake_path_named(&self, name: &CStr) -> Result {
        let index = self.named_index(name)?;
        let &dev = self.devices.get(index).ok_or(EINVAL)?;
        // SAFETY: This attachment holds a live virtual `struct device`.
        unsafe { (*dev).power.set_wakeup_path(true) };
        Ok(())
    }

    /// Returns whether the active system sleep target is suspend-to-idle.
    #[cfg(CONFIG_PM_SLEEP)]
    pub fn is_s2idle() -> bool {
        // SAFETY: `pm_suspend_target_state` is set by the PM core before device
        // suspend callbacks run (`PM_SUSPEND_TO_IDLE == 1`).
        unsafe { bindings::pm_suspend_target_state == 1 }
    }
}

impl Drop for DomainAttachments<'_> {
    fn drop(&mut self) {
        for (index, &dev) in self.devices.iter().enumerate().rev() {
            if self.active.get(index) == Some(&true) {
                // SAFETY: This attachment owns a persistent PM reference.
                unsafe { bindings::pm_runtime_put_sync(dev) };
            }
            // SAFETY: All borrowed Active guards are gone before this owner
            // can drop, and each attachment is detached exactly once.
            unsafe { bindings::dev_pm_domain_detach(dev, true) };
        }
    }
}

// SAFETY: Attachments are immutable after creation. Runtime PM operations
// are internally serialized; detachment occurs only when the owner drops.
unsafe impl Send for DomainAttachments<'_> {}
// SAFETY: Sharing only exposes internally synchronized runtime PM operations.
unsafe impl Sync for DomainAttachments<'_> {}

/// One runtime-PM usage reference, borrowing its attachment owner.
pub struct ActiveDomain<'a, 'bound> {
    domains: &'a DomainAttachments<'bound>,
    index: usize,
}

impl Drop for ActiveDomain<'_, '_> {
    fn drop(&mut self) {
        let dev = self.domains.devices[self.index];
        // SAFETY: Construction acquired this reference; the borrow keeps the
        // attachment alive until the matching put completes.
        unsafe { bindings::pm_runtime_put_sync(dev) };
    }
}

/// Runtime-PM usage references released together on drop.
pub struct ActiveDomains<'a, 'bound> {
    domains: &'a DomainAttachments<'bound>,
    count: usize,
}

impl Drop for ActiveDomains<'_, '_> {
    fn drop(&mut self) {
        for &dev in self.domains.devices[..self.count].iter().rev() {
            // SAFETY: Each reference here was successfully acquired by this
            // guard; its borrow keeps the domain attachments alive.
            unsafe { bindings::pm_runtime_put_sync(dev) };
        }
    }
}
