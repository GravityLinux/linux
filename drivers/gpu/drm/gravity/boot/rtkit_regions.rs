// SPDX-License-Identifier: GPL-2.0-only

//! Selects the reserved region that backs an RTKit shared-memory request.

use crate::dt::MemoryRegion;

/// Returns the region that fully contains `address..address + size`, and the offset into it.
///
/// `shared_ro` is the bootloader's separate shared read-only carveout. It must not overlap
/// `private`. A request that crosses a region boundary is rejected.
pub(super) fn select_region(
    private: MemoryRegion,
    shared_ro: Option<MemoryRegion>,
    address: usize,
    size: usize,
) -> Option<(MemoryRegion, usize)> {
    if size == 0 {
        return None;
    }
    let start = u64::try_from(address).ok()?;
    let end = start.checked_add(u64::try_from(size).ok()?)?;
    let private_end = private.base.checked_add(private.size)?;
    if let Some(shared) = shared_ro {
        let shared_end = shared.base.checked_add(shared.size)?;
        if shared.size == 0
            || (private.size != 0 && private.base < shared_end && shared.base < private_end)
        {
            return None;
        }
    }
    for region in [Some(private), shared_ro].into_iter().flatten() {
        let region_end = region.base.checked_add(region.size)?;
        if region.size != 0 && start >= region.base && end <= region_end {
            let offset = usize::try_from(start.checked_sub(region.base)?).ok()?;
            return Some((region, offset));
        }
    }
    None
}
