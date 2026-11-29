// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Unified Device Tree and OPP parser for Apple AGX GPUs.
//!
//! Consumes the clean, big-endian Device Tree properties provided by the platform
//! bootloader (`memory-region` by name, `operating-points-v2`, optional
//! `apple,cs-opp`, `apple,firmware-compat`, `apple,rtkit-private-vm-region`,
//! and typed `apple,*` scalars) without raw ADT binary blobs.

#![expect(dead_code)]

use kernel::{
    device::{
        property::{
            FwNode,
            NArgs, //
        },
        Device, //
    },
    prelude::*,
    str::CString, //
};

use crate::hw::ChipConfig;

/// Physical base address and size of a bootloader-reserved carveout.
#[derive(Copy, Clone, Debug)]
pub(crate) struct MemoryRegion {
    pub(crate) base: u64,
    pub(crate) size: u64,
}

/// Firmware wire-ABI compatibility tuple (`apple,firmware-compat`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct FirmwareCompat {
    pub(crate) major: u32,
    pub(crate) minor: u32,
    pub(crate) patch: u32,
}

/// Bootloader-provided firmware private virtual address aperture.
#[derive(Copy, Clone, Debug)]
pub(crate) struct PrivateVmRegion {
    pub(crate) base: u64,
    pub(crate) size: u64,
}

/// Reserved memory carveouts resolved exclusively via `memory-region-names`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ReservedRegions {
    pub(crate) ttbs: MemoryRegion,
    pub(crate) pagetables: MemoryRegion,
    pub(crate) l2: MemoryRegion,
    pub(crate) handoff: MemoryRegion,
    pub(crate) firmware: MemoryRegion,
    pub(crate) firmware_secondary: Option<MemoryRegion>,
}

/// One core GPU operating performance point parsed from `operating-points-v2`.
#[derive(Debug)]
pub(crate) struct CoreOpp {
    /// Primary GPU core clock frequency in Hz (`opp-hz`).
    pub(crate) freq_hz: u64,
    /// Optional alternate/secondary clock frequency in Hz (`apple,alternate-opp-hz`).
    pub(crate) alternate_freq_hz: Option<u64>,
    /// Per-cluster core voltage in microvolts (`opp-microvolt`).
    pub(crate) core_microvolts: KVec<u32>,
    /// Optional per-cluster SRAM voltage in microvolts (`apple,sram-microvolt`).
    pub(crate) sram_microvolts: KVec<u32>,
    /// Optional `[primary, alternate]` firmware performance indices (`apple,perf-index`).
    pub(crate) perf_index: Option<[u32; 2]>,
    /// Optional `[primary, alternate]` relative power weights (`apple,relative-power`).
    pub(crate) relative_power: Option<[u32; 2]>,
    /// Optional peak power in microwatts (`opp-microwatt`).
    pub(crate) power_microwatts: Option<u32>,
}

/// One auxiliary CS/AFR operating performance point parsed from `apple,cs-opp`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct AuxOpp {
    pub(crate) freq_hz: u64,
    pub(crate) microvolts: u32,
}

/// Typed hardware/power scalar properties populated by the bootloader.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct PowerConfig {
    pub(crate) chip_revision: Option<u32>,
    pub(crate) max_power_mw: Option<u32>,
    pub(crate) power_sample_period_ms: Option<u32>,
    pub(crate) power_sample_period_aic_clks: Option<u32>,
    pub(crate) gpc_enabled: bool,
    pub(crate) core_mask: Option<u32>,
    pub(crate) active_mcc_mask: Option<u32>,
    pub(crate) csafr_min_sram_uv: Option<u32>,
    pub(crate) firmware_sw_interrupt: Option<u64>,
    pub(crate) perf_tgt_utilization: Option<u32>,
    pub(crate) perf_base_pstate: Option<u32>,
    pub(crate) turbo_controller_input: Option<u32>,
    pub(crate) fast_die0_release_temp: Option<u32>,
}

/// Complete validated Device Tree configuration for one Apple AGX GPU instance.
#[derive(Debug)]
pub(crate) struct DeviceTreeConfig {
    pub(crate) firmware_compat: FirmwareCompat,
    pub(crate) firmware_build: Option<CString>,
    pub(crate) private_vm: PrivateVmRegion,
    pub(crate) regions: ReservedRegions,
    pub(crate) core_opps: KVec<CoreOpp>,
    pub(crate) cs_opps: KVec<AuxOpp>,
    pub(crate) power: PowerConfig,
}

impl DeviceTreeConfig {
    /// Parse and validate all required and optional DT properties for `dev`.
    pub(crate) fn parse(dev: &Device, chip: &ChipConfig) -> Result<Self> {
        let fwnode = dev.fwnode().ok_or(ENODEV)?;

        let firmware_build = fwnode
            .property_read::<CString>(c"apple,firmware-build")
            .optional();

        let compat_arr: [u32; 3] = if let Some(arr) = fwnode
            .property_read::<[u32; 3]>(c"apple,firmware-compat")
            .optional()
        {
            arr
        } else if let Some(arr) = fwnode
            .property_read::<[u32; 3]>(c"apple,firmware-version")
            .optional()
        {
            arr
        } else if firmware_build.is_some() {
            let fallback = chip.primary_fw_compat();
            dev_info!(
                dev,
                "apple,firmware-compat absent; assuming {}.{}.{} from firmware-build\n",
                fallback[0],
                fallback[1],
                fallback[2],
            );
            fallback
        } else {
            fwnode
                .property_read::<[u32; 3]>(c"apple,firmware-compat")
                .required_by(dev)?
        };
        let firmware_compat = FirmwareCompat {
            major: compat_arr[0],
            minor: compat_arr[1],
            patch: compat_arr[2],
        };

        let private_vm = if chip.needs_private_vm_prop {
            let vm_arr: [u64; 2] = fwnode
                .property_read(c"apple,rtkit-private-vm-region")
                .required_by(dev)?;
            if vm_arr[1] == 0 {
                dev_err!(dev, "apple,rtkit-private-vm-region has zero size\n");
                return Err(EINVAL);
            }
            PrivateVmRegion {
                base: vm_arr[0],
                size: vm_arr[1],
            }
        } else if let Some(vm_arr) = fwnode
            .property_read::<[u64; 2]>(c"apple,rtkit-private-vm-region")
            .optional()
        {
            PrivateVmRegion {
                base: vm_arr[0],
                size: vm_arr[1],
            }
        } else {
            // M1/M2 high firmware VA aperture (`0xffff_ffa0_0000_0000`, 64 GiB).
            PrivateVmRegion {
                base: 0xffff_ffa0_0000_0000,
                size: 0x0010_0000_0000,
            }
        };

        let regions = parse_reserved_regions(dev, fwnode, chip)?;
        let core_opps = parse_core_opps(dev, fwnode)?;
        let cs_opps = parse_cs_opps(dev, fwnode)?;

        let read_le_u32 = |name: &CStr| -> Option<u32> {
            let len = fwnode.property_count_elem::<u8>(name).ok()?;
            if len < 4 {
                return None;
            }
            let bytes = fwnode.property_read_array_vec::<u8>(name, len).ok()?.optional()?;
            Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        };
        let sw_interrupt = fwnode
            .property_read::<u64>(c"apple,firmware-sw-interrupt")
            .optional()
            .or_else(|| {
                let len = fwnode
                    .property_count_elem::<u8>(c"apple,sgx-meta-sw-interrupt")
                    .ok()?;
                if len != 20 && len != 40 {
                    return None;
                }
                let bytes = fwnode
                    .property_read_array_vec::<u8>(c"apple,sgx-meta-sw-interrupt", len)
                    .ok()?
                    .optional()?;
                let off = len - 20;
                Some(u64::from_le_bytes([
                    bytes[off],
                    bytes[off + 1],
                    bytes[off + 2],
                    bytes[off + 3],
                    bytes[off + 4],
                    bytes[off + 5],
                    bytes[off + 6],
                    bytes[off + 7],
                ]))
            });
        let gpc_enabled = match fwnode.property_read::<u32>(c"apple,gpc-enabled").optional() {
            Some(v) => v != 0,
            None => match read_le_u32(c"apple,sgx-no-gpc") {
                Some(no_gpc) => no_gpc == 0,
                None => chip.abi == crate::hw::ChipAbi::G16G,
            },
        };
        let power = PowerConfig {
            chip_revision: fwnode
                .property_read::<u32>(c"apple,chip-revision")
                .optional(),
            max_power_mw: fwnode
                .property_read::<u32>(c"apple,max-power-milliwatt")
                .optional()
                .or_else(|| fwnode.property_read::<u32>(c"apple,m4-max-power-mw").optional()),
            power_sample_period_ms: fwnode
                .property_read::<u32>(c"apple,power-sample-period")
                .optional()
                .or_else(|| read_le_u32(c"apple,sgx-gpu-power-sample-period")),
            power_sample_period_aic_clks: fwnode
                .property_read::<u32>(c"apple,pwr-sample-period-aic-clks")
                .optional()
                .or_else(|| read_le_u32(c"apple,sgx-gpu-pwr-sample-period-aic-clks")),
            gpc_enabled,
            core_mask: fwnode
                .property_read::<u32>(c"apple,core-mask")
                .optional()
                .or_else(|| fwnode.property_read::<u32>(c"apple,m4-core-mask").optional()),
            active_mcc_mask: fwnode
                .property_read::<u32>(c"apple,active-mcc-mask")
                .optional()
                .or_else(|| read_le_u32(c"apple,sgx-active-mcc-bit-vector")),
            csafr_min_sram_uv: fwnode
                .property_read::<u32>(c"apple,csafr-min-sram-microvolt")
                .optional(),
            firmware_sw_interrupt: sw_interrupt,
            perf_tgt_utilization: fwnode
                .property_read::<u32>(c"apple,perf-tgt-utilization")
                .optional()
                .or_else(|| read_le_u32(c"apple,sgx-gpu-perf-tgt-utilization")),
            perf_base_pstate: fwnode
                .property_read::<u32>(c"apple,perf-base-pstate")
                .optional()
                .or_else(|| read_le_u32(c"apple,sgx-gpu-perf-base-pstate")),
            turbo_controller_input: fwnode
                .property_read::<u32>(c"apple,turbo-controller-input")
                .optional()
                .or_else(|| read_le_u32(c"apple,sgx-gpu-turbo-controller-input")),
            fast_die0_release_temp: fwnode
                .property_read::<u32>(c"apple,fast-die0-release-temp")
                .optional()
                .or_else(|| read_le_u32(c"apple,sgx-gpu-fast-die0-release-temp")),
        };

        Ok(Self {
            firmware_compat,
            firmware_build,
            private_vm,
            regions,
            core_opps,
            cs_opps,
            power,
        })
    }

    /// Maximum core GPU frequency in MHz across the parsed `operating-points-v2` table.
    pub(crate) fn max_freq_mhz(&self) -> u64 {
        self.core_opps
            .iter()
            .map(|o| o.freq_hz / 1_000_000)
            .max()
            .unwrap_or(0)
    }
}

fn parse_named_memory_region(
    dev: &Device,
    fwnode: &FwNode,
    name: &CStr,
    required: bool,
) -> Result<Option<MemoryRegion>> {
    let idx = match fwnode.property_match_string(c"memory-region-names", name) {
        Ok(idx) => idx,
        Err(_) if !required => return Ok(None),
        Err(err) => {
            dev_err!(dev, "missing required memory-region '{}'\n", name);
            return Err(err);
        }
    };

    let idx_u32 = u32::try_from(idx).map_err(|_| EINVAL)?;
    let args = fwnode
        .property_get_reference_args(c"memory-region", NArgs::N(0), idx_u32)
        .inspect_err(|_| {
            dev_err!(
                dev,
                "failed to resolve memory-region '{}' (idx {})\n",
                name,
                idx
            );
        })?;
    let region_node = args.fwnode().ok_or(ENODEV)?;

    let reg: [u64; 2] = region_node.property_read(c"reg").required_by(dev)?;
    if reg[1] == 0 {
        dev_err!(dev, "memory-region '{}' has zero size\n", name);
        return Err(EINVAL);
    }

    Ok(Some(MemoryRegion {
        base: reg[0],
        size: reg[1],
    }))
}

fn parse_reserved_regions(
    dev: &Device,
    fwnode: &FwNode,
    chip: &ChipConfig,
) -> Result<ReservedRegions> {
    let empty = MemoryRegion { base: 0, size: 0 };
    let ttbs = parse_named_memory_region(dev, fwnode, c"ttbs", true)?.ok_or(ENODEV)?;
    let pagetables = parse_named_memory_region(dev, fwnode, c"pagetables", true)?.ok_or(ENODEV)?;
    let l2 = parse_named_memory_region(dev, fwnode, c"l2", chip.needs_l2_region)?.unwrap_or(empty);
    let handoff = parse_named_memory_region(dev, fwnode, c"handoff", true)?.ok_or(ENODEV)?;
    let firmware =
        parse_named_memory_region(dev, fwnode, c"firmware", chip.needs_firmware_region)?
            .unwrap_or(empty);
    let firmware_secondary =
        parse_named_memory_region(dev, fwnode, c"firmware-secondary", chip.is_dual_asc())?;

    Ok(ReservedRegions {
        ttbs,
        pagetables,
        l2,
        handoff,
        firmware,
        firmware_secondary,
    })
}

fn read_u32_vec_optional(node: &FwNode, name: &CStr) -> Result<KVec<u32>> {
    match node.property_count_elem::<u32>(name) {
        Ok(0) | Err(_) => Ok(KVec::new()),
        Ok(len) => Ok(node
            .property_read_array_vec::<u32>(name, len)?
            .optional()
            .unwrap_or_else(KVec::new)),
    }
}

fn parse_core_opps_from_sgx_perf_states(dev: &Device, fwnode: &FwNode) -> Result<KVec<CoreOpp>> {
    let raw_len = fwnode.property_count_elem::<u8>(c"apple,sgx-perf-states")?;
    if raw_len < 16 || (raw_len % 8) != 0 {
        return Err(EINVAL);
    }
    let raw = fwnode
        .property_read_array_vec::<u8>(c"apple,sgx-perf-states", raw_len)?
        .required_by(dev)?;
    let sram_raw = match fwnode.property_count_elem::<u8>(c"apple,sgx-perf-states-sram") {
        Ok(len) if len == raw_len => fwnode
            .property_read_array_vec::<u8>(c"apple,sgx-perf-states-sram", len)?
            .optional(),
        _ => None,
    };

    let n = raw_len / 8;
    let mut opps = KVec::new();
    let mut i = 0usize;
    while i < n {
        let freq = u32::from_le_bytes([
            raw[i * 8],
            raw[i * 8 + 1],
            raw[i * 8 + 2],
            raw[i * 8 + 3],
        ]);
        let mv = u32::from_le_bytes([
            raw[i * 8 + 4],
            raw[i * 8 + 5],
            raw[i * 8 + 6],
            raw[i * 8 + 7],
        ]);
        let sram_mv = sram_raw.as_ref().map_or(mv, |sb| {
            u32::from_le_bytes([sb[i * 8 + 4], sb[i * 8 + 5], sb[i * 8 + 6], sb[i * 8 + 7]])
        });

        let (freq_a, freq_b, perf_idx, advance) = if i > 0 && i + 1 < n {
            let next_freq = u32::from_le_bytes([
                raw[(i + 1) * 8],
                raw[(i + 1) * 8 + 1],
                raw[(i + 1) * 8 + 2],
                raw[(i + 1) * 8 + 3],
            ]);
            let next_mv = u32::from_le_bytes([
                raw[(i + 1) * 8 + 4],
                raw[(i + 1) * 8 + 5],
                raw[(i + 1) * 8 + 6],
                raw[(i + 1) * 8 + 7],
            ]);
            if next_mv == mv && next_freq != freq {
                if next_freq > freq {
                    (u64::from(next_freq), Some(u64::from(freq)), Some([(i + 1) as u32, i as u32]), 2)
                } else {
                    (u64::from(freq), Some(u64::from(next_freq)), Some([i as u32, (i + 1) as u32]), 2)
                }
            } else {
                (u64::from(freq), None, Some([i as u32, i as u32]), 1)
            }
        } else {
            (u64::from(freq), None, Some([i as u32, i as u32]), 1)
        };

        let mut core_microvolts = KVec::new();
        core_microvolts.push(mv.saturating_mul(1000), GFP_KERNEL)?;
        let mut sram_microvolts = KVec::new();
        sram_microvolts.push(sram_mv.saturating_mul(1000), GFP_KERNEL)?;

        opps.push(
            CoreOpp {
                freq_hz: freq_a,
                alternate_freq_hz: freq_b,
                core_microvolts,
                sram_microvolts,
                perf_index: perf_idx,
                relative_power: None,
                power_microwatts: None,
            },
            GFP_KERNEL,
        )?;
        i += advance;
    }

    if opps.is_empty() {
        return Err(EINVAL);
    }
    dev_info!(
        dev,
        "operating-points-v2 absent; parsed {} OPPs from apple,sgx-perf-states\n",
        opps.len()
    );
    Ok(opps)
}

fn parse_core_opps_from_m4_ladders(dev: &Device, fwnode: &FwNode) -> Result<KVec<CoreOpp>> {
    let freq_a = read_u32_vec_optional(fwnode, c"apple,m4-freq-a")?;
    if freq_a.len() < 2 || freq_a.len() > 16 {
        return Err(ENOENT);
    }
    let states = freq_a.len();
    let freq_b = read_u32_vec_optional(fwnode, c"apple,m4-freq-b")?;
    let core_v = read_u32_vec_optional(fwnode, c"apple,m4-core-voltage")?;
    let mem_v = read_u32_vec_optional(fwnode, c"apple,m4-memory-voltage")?;
    let idx_a = read_u32_vec_optional(fwnode, c"apple,m4-index-a")?;
    let idx_b = read_u32_vec_optional(fwnode, c"apple,m4-index-b")?;
    let rel_a = read_u32_vec_optional(fwnode, c"apple,m4-relative-a")?;
    let rel_b = read_u32_vec_optional(fwnode, c"apple,m4-relative-b")?;
    if freq_b.len() != states
        || core_v.len() != states
        || mem_v.len() != states
        || idx_a.len() != states
        || idx_b.len() != states
        || rel_a.len() != states
        || rel_b.len() != states
    {
        return Err(EINVAL);
    }

    let mut opps = KVec::with_capacity(states, GFP_KERNEL)?;
    for s in 0..states {
        let mut core_microvolts = KVec::new();
        core_microvolts.push(core_v[s].saturating_mul(1000), GFP_KERNEL)?;
        let mut sram_microvolts = KVec::new();
        sram_microvolts.push(mem_v[s].saturating_mul(1000), GFP_KERNEL)?;
        let _ = opps.push_within_capacity(CoreOpp {
            freq_hz: u64::from(freq_a[s]).saturating_mul(1_000_000),
            alternate_freq_hz: Some(u64::from(freq_b[s]).saturating_mul(1_000_000)),
            core_microvolts,
            sram_microvolts,
            perf_index: Some([idx_a[s], idx_b[s]]),
            relative_power: Some([rel_a[s], rel_b[s]]),
            power_microwatts: None,
        });
    }
    dev_info!(
        dev,
        "operating-points-v2 absent; parsed {} OPPs from apple,m4-* ladders\n",
        opps.len()
    );
    Ok(opps)
}

fn parse_core_opps(dev: &Device, fwnode: &FwNode) -> Result<KVec<CoreOpp>> {
    let args = match fwnode.property_get_reference_args(c"operating-points-v2", NArgs::N(0), 0) {
        Ok(args) => args,
        Err(err) => {
            match parse_core_opps_from_m4_ladders(dev, fwnode) {
                Ok(opps) => return Ok(opps),
                Err(e) if e == ENOENT => {}
                Err(e) => return Err(e),
            }
            if let Ok(opps) = parse_core_opps_from_sgx_perf_states(dev, fwnode) {
                return Ok(opps);
            }
            dev_err!(dev, "missing operating-points-v2 table\n");
            return Err(err);
        }
    };
    let table = args.fwnode().ok_or(ENODEV)?;

    let mut opps = KVec::new();
    for child in table.children() {
        let Some(freq_hz) = child.property_read::<u64>(c"opp-hz").optional() else {
            continue;
        };
        let core_microvolts = read_u32_vec_optional(&child, c"opp-microvolt")?;
        if core_microvolts.is_empty() {
            dev_err!(
                dev,
                "OPP '{}' missing opp-microvolt\n",
                child.display_name()
            );
            return Err(EINVAL);
        }
        let sram_microvolts = read_u32_vec_optional(&child, c"apple,sram-microvolt")?;
        let alternate_freq_hz = child
            .property_read::<u64>(c"apple,alternate-opp-hz")
            .optional();
        let perf_index = child
            .property_read::<[u32; 2]>(c"apple,perf-index")
            .optional();
        let relative_power = child
            .property_read::<[u32; 2]>(c"apple,relative-power")
            .optional();
        let power_microwatts = child.property_read::<u32>(c"opp-microwatt").optional();

        opps.push(
            CoreOpp {
                freq_hz,
                alternate_freq_hz,
                core_microvolts,
                sram_microvolts,
                perf_index,
                relative_power,
                power_microwatts,
            },
            GFP_KERNEL,
        )?;
    }

    if opps.is_empty() {
        dev_err!(dev, "operating-points-v2 table contains no OPP entries\n");
        return Err(EINVAL);
    }

    Ok(opps)
}

fn parse_cs_opps(dev: &Device, fwnode: &FwNode) -> Result<KVec<AuxOpp>> {
    let Ok(args) = fwnode.property_get_reference_args(c"apple,cs-opp", NArgs::N(0), 0) else {
        return Ok(KVec::new());
    };
    let Some(table) = args.fwnode() else {
        return Ok(KVec::new());
    };

    let mut opps = KVec::new();
    for child in table.children() {
        let Some(freq_hz) = child.property_read::<u64>(c"opp-hz").optional() else {
            continue;
        };
        let microvolts = child
            .property_read::<u32>(c"opp-microvolt")
            .required_by(dev)?;
        opps.push(
            AuxOpp {
                freq_hz,
                microvolts,
            },
            GFP_KERNEL,
        )?;
    }

    Ok(opps)
}
