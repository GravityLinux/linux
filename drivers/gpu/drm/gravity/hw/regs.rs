// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Hardware MMIO registers, UAT page-table bitfields, and GPU internal
//! register addresses for Apple Silicon AGX GPUs.
//!
//! All register offsets and bitfields are defined using [`kernel::register!`]
//! or typed constants so that higher-level driver code never embeds raw MMIO
//! offsets or bare hex literals.

// Not every defined register or hardware bitfield is consumed during early
// bringup stages; keep the full hardware map compiled and documented here.
#![expect(dead_code)]

use kernel::{
    io::register,
    sizes::{
        SZ_16K,
        SZ_16M,
        SZ_64K, //
    }, //
};

/// Size of the `"sgx"` MMIO window on M1/M2 (`G13`/`G14`) GPUs (`16 MiB`).
pub(crate) const SGX_MMIO_SIZE_16M: usize = SZ_16M;

/// Minimum required size of the `"sgx"` MMIO window for Apple9/10 GPUs
/// (`G16G`/`G16S`/`G16C`/`G17P`/`G17G`), covering ID, SKSM, and power-enable
/// banks through `0x100_0108`.
pub(crate) const SGX_MMIO_SIZE: usize = SZ_16M + SZ_64K;

/// Size of an ASC coprocessor control MMIO bank (`"asc"`, `"asc-secondary"`).
pub(crate) const ASC_MMIO_SIZE: usize = SZ_16K;

/// SGX host-accessible MMIO registers (relative to `"sgx"` `reg` base).
pub(crate) mod sgx {
    use super::*;

    register! {
        /// SKSM indirect register selector (64-bit, M4 Pro/Max `G16S`/`G16C`).
        ///
        /// Programmed under [`SKSM_GATE`] = [`SKSM_GATE_OPEN`] to select a
        /// per-event-grid SKSM slot before writing [`SKSM_DATA`].
        pub(crate) SKSM_SELECTOR(u64) @ 0x0000_4090 {
            63:0 raw;
        }

        /// SKSM indirect register data payload (64-bit, M4 Pro/Max `G16S`/`G16C`).
        pub(crate) SKSM_DATA(u64) @ 0x0000_4098 {
            63:0 raw;
        }

        /// SKSM event-grid arm bitmask for grids 0..63 (64-bit, M4 Pro/Max).
        pub(crate) SKSM_ARM_LOW(u64) @ 0x0002_1068 {
            63:0 mask;
        }

        /// SKSM event-grid arm bitmask for grids 64..127 (64-bit, M4 Pro/Max).
        pub(crate) SKSM_ARM_HIGH(u64) @ 0x0002_1070 {
            63:0 mask;
        }

        /// UAT MMU fault info register (G13/G14G layout).
        pub(crate) UAT_FAULT_INFO_64(u32) @ 0x0001_7030 {
            31:0 raw;
        }

        /// UAT MMU fault info register low 32 bits (G14X+ layout).
        /// Must be read as 32-bit MMIO (64-bit read triggers external abort on G17P).
        pub(crate) UAT_FAULT_INFO_LO(u32) @ 0x0000_d8c0 {
            31:0 raw;
        }

        /// UAT MMU fault info register high 32 bits (G14X+ layout).
        pub(crate) UAT_FAULT_INFO_HI(u32) @ 0x0000_d8c4 {
            31:0 raw;
        }

        /// UAT MMU faulting virtual address low 32 bits (G14X+ layout).
        pub(crate) UAT_FAULT_ADDR_LO(u32) @ 0x0000_d8c8 {
            31:0 raw;
        }

        /// UAT MMU faulting virtual address high 32 bits (G14X+ layout).
        pub(crate) UAT_FAULT_ADDR_HI(u32) @ 0x0000_d8cc {
            31:0 raw;
        }

        /// SGX shader core fuse mask word 0 (dual-word layout).
        pub(crate) CORE_MASK_0(u32) @ 0x00d0_1500 {
            31:0 mask;
        }

        /// SGX shader core fuse mask word 1 (dual-word layout).
        pub(crate) CORE_MASK_1(u32) @ 0x00d0_1514 {
            31:0 mask;
        }

        /// Hardware architecture, variant, and silicon revision register.
        ///
        /// Observed values:
        /// - M4 Pro (`G16S`): `0x0a03_1100` (gen=`0x0a`, variant=`0x03`, rev=`B1`)
        /// - M4 Max (`G16C`): `0x0a04_1100` (gen=`0x0a`, variant=`0x04`, rev=`B1`)
        /// - A18 Pro / Neo (`G17P`): `0x0a00_xxxx` (gen=`0x0a`, variant=`0x00`)
        /// - M5 (`G17G`): `0x0b02_20xx` (gen=`0x0b`, variant=`0x02`, rev=`C0`)
        pub(crate) ID_VERSION(u32) @ 0x00d0_4000 {
            /// Silicon architecture generation code.
            31:24 generation;
            /// Chip variant code within the generation.
            23:16 variant;
            /// Silicon stepping (`0x00`=A0, `0x01`=A1, `0x10`=B0, `0x11`=B1, `0x20`=C0).
            15:8  revision;
            /// Reserved / minor sub-stepping bits.
            7:0   minor;
        }

        /// Hardware feature/identity auxiliary word at `+0x08`.
        pub(crate) ID_FEATURES_0(u32) @ 0x00d0_4008 {
            31:0 raw;
        }

        /// Core and cluster count register 1.
        pub(crate) ID_COUNTS_1(u32) @ 0x00d0_4010 {
            /// Number of GPU dies (on multi-die parts).
            19:16 num_dies;
            /// Number of GPU clusters per die.
            15:8  clusters_per_die;
            /// Maximum shader cores per cluster.
            7:0   cores_per_cluster;
        }

        /// Core and execution-unit count register 2.
        pub(crate) ID_COUNTS_2(u32) @ 0x00d0_4014 {
            31:0 raw;
        }

        /// Hardware feature/identity auxiliary word at `+0x18`.
        pub(crate) ID_FEATURES_1(u32) @ 0x00d0_4018 {
            31:0 raw;
        }

        /// Cluster topology register.
        pub(crate) ID_CLUSTERS(u32) @ 0x00d0_401c {
            /// Total GPU clusters (G13/G14G encoding).
            19:12 cluster_count;
        }

        /// SKSM aperture access gate (M4 Pro/Max `G16S`/`G16C`).
        ///
        /// Must be set to [`SKSM_GATE_OPEN`] (`4`) around indirect SKSM
        /// register transactions and returned to [`SKSM_GATE_CLOSED`] (`0`).
        /// Initialized to [`SKSM_GATE_BOOT_INIT`] (`6`) before firmware boot.
        pub(crate) SKSM_GATE(u32) @ 0x00d0_6030 {
            31:0 value;
        }

        /// SKSM engine start / commit trigger (M4 Pro/Max `G16S`/`G16C`).
        ///
        /// Written with [`SKSM_START_VALUE`] (`0x50005`) after initial SKSM
        /// event-grid bind/arm/resume transactions.
        pub(crate) SKSM_START(u32) @ 0x00d1_4000 {
            31:0 value;
        }

        /// SGX block power-enable control register 0 (required before ASC boot
        /// on `G16S`/`G16C`/`G17P`/`G17G`).
        pub(crate) POWER_ENABLE_0(u32) @ 0x0100_0104 {
            0:0 enable => bool;
        }

        /// SGX block power-enable control register 1 (required before ASC boot
        /// on `G16S`/`G16C`/`G17P`/`G17G`).
        pub(crate) POWER_ENABLE_1(u32) @ 0x0100_0108 {
            0:0 enable => bool;
        }
    }

    /// [`SKSM_GATE`] value closing the indirect SKSM register aperture.
    pub(crate) const SKSM_GATE_CLOSED: u32 = 0;

    /// [`SKSM_GATE`] value opening the indirect SKSM register aperture for
    /// host bind/arm/resume transactions on M4 Pro/Max.
    pub(crate) const SKSM_GATE_OPEN: u32 = 4;

    /// [`SKSM_GATE`] value written once during cold startup on M4 Pro/Max
    /// prior to firmware initdata handoff.
    pub(crate) const SKSM_GATE_BOOT_INIT: u32 = 6;

    /// Base selector encoding for [`SKSM_SELECTOR`] on M4 Pro/Max (`G16C`).
    /// Event grid `g` selects `SKSM_SELECTOR_BASE + ((g as u64) << 43)`.
    pub(crate) const SKSM_SELECTOR_BASE: u64 = 0x0020_0400_0002_1008;

    /// Bit shift of the event-grid index inside [`SKSM_SELECTOR`].
    pub(crate) const SKSM_SELECTOR_GRID_SHIFT: u32 = 43;

    /// Offset added to the grid selector to trigger SKSM transaction resume.
    pub(crate) const SKSM_SELECTOR_RESUME_OFFSET: u64 = 0x10;

    /// Tag bits OR'd with the low-VA `WorkRecord` array address when binding an
    /// event grid in [`SKSM_DATA`] (`TA = 0x11`, `FR = 0x21`, `CL = 0x31`).
    pub(crate) const SKSM_BIND_ADDR_TAG_TILING: u64 = 0x1100_0000_0000_0000;
    pub(crate) const SKSM_BIND_ADDR_TAG_FRAGMENT: u64 = 0x2100_0000_0000_0000;
    pub(crate) const SKSM_BIND_ADDR_TAG_COMPUTE: u64 = 0x3100_0000_0000_0000;
    pub(crate) const SKSM_BIND_ADDR_TAG_MASK: u64 = 0xff00_0000_0000_0000;

    /// Value written to [`SKSM_START`] after initial SKSM bind/arm/resume.
    pub(crate) const SKSM_START_VALUE: u32 = 0x0005_0005;

    /// Base offset of G16G (`T8132`) SGX MMIO-backed outer channel producer cursors.
    pub(crate) const CHANNEL_PROD_BASE: usize = 0x00d6_0000;
    /// Base offset of G16G (`T8132`) SGX MMIO-backed outer channel consumer cursors.
    pub(crate) const CHANNEL_CONS_BASE: usize = 0x00d6_4000;
    /// Base offset of packed per-cluster core fuse masks on G14X+ (`0xe01500`).
    pub(crate) const CORE_MASKS_G14X_BASE: usize = 0x00e0_1500;
}

/// ASC coprocessor control MMIO registers (relative to `"asc"` / `"asc-secondary"`).
pub(crate) mod asc {
    use super::*;

    register! {
        /// ASC CPU run-state control register.
        pub(crate) CPU_CONTROL(u32) @ 0x0000_0044 {
            /// Set to `1` to release the ASC core from reset.
            4:4 run => bool;
        }

        /// ASC CPU status register.
        pub(crate) CPU_STATUS(u32) @ 0x0000_0048 {
            31:0 raw;
        }
    }
}

/// Unified Address Translator (UAT) 16 KiB 3-level ARM64 page table constants.
///
/// The GPU UAT walks standard ARM64 16 KiB granule 3-level translation tables
/// indexed by a 64-entry Translation Table Base Address Table (`TTBAT`).
pub(crate) mod uat {
    /// UAT hardware page size (16 KiB).
    pub(crate) const PAGE_SIZE: usize = 0x4000;

    /// Log2 of [`PAGE_SIZE`].
    pub(crate) const PAGE_SHIFT: u32 = 14;

    /// Mask for the page offset within a 16 KiB UAT page.
    pub(crate) const PAGE_OFFSET_MASK: u64 = (PAGE_SIZE as u64) - 1;

    /// Number of hardware ASID / context slots in the TTBAT (`0..64`).
    ///
    /// Slot `0` is reserved for firmware/kernel context aliases; user VMs
    /// allocate slots `1..=63`.
    pub(crate) const MAX_CONTEXTS: usize = 64;

    /// First ASID slot available for userspace VMs.
    pub(crate) const FIRST_USER_ASID: u16 = 1;

    /// Last ASID slot available for userspace VMs.
    pub(crate) const LAST_USER_ASID: u16 = 63;

    /// Byte size of one TTBAT entry (`ttb0: u64`, `ttb1: u64`).
    pub(crate) const TTBAT_ENTRY_SIZE: usize = 16;

    /// Bit shift of the hardware ASID field in TTBAT entries.
    pub(crate) const TTBAT_ASID_SHIFT: u32 = 48;

    /// Valid bit in TTBAT entries.
    pub(crate) const TTBAT_VALID: u64 = 1;

    /// Mask extracting the 16 KiB-aligned physical address from a PTE or TTBAT entry.
    pub(crate) const PTE_ADDR_MASK: u64 = 0x0000_03ff_ffff_c000;

    /// Bit shift for Level-0 table index (bits `41:36`, up to 64 entries).
    pub(crate) const L0_SHIFT: u32 = 36;
    /// Bit shift for Level-1 table index (bits `35:25`, 2048 entries).
    pub(crate) const L1_SHIFT: u32 = 25;
    /// Bit shift for Level-2 leaf index (bits `24:14`, 2048 entries).
    pub(crate) const L2_SHIFT: u32 = 14;

    /// Entries per 16 KiB L1/L2 page table page (`16384 / 8 = 2048`).
    pub(crate) const ENTRIES_PER_TABLE: usize = PAGE_SIZE / 8;

    /// Descriptor valid bit (bit 0).
    pub(crate) const PTE_VALID: u64 = 1 << 0;
    /// Table / leaf-page descriptor bit (bit 1).
    pub(crate) const PTE_TABLE_OR_PAGE: u64 = 1 << 1;

    /// Memory attribute index field (bits `4:2`).
    pub(crate) const PTE_ATTR_NORMAL: u64 = 0 << 2;
    pub(crate) const PTE_ATTR_DEVICE: u64 = 1 << 2;
    pub(crate) const PTE_ATTR_SHARED: u64 = 2 << 2;

    /// Access permissions (bits `7:6`):
    /// - `AP = 1`: firmware/kernel mapping
    /// - `AP = 2`: userspace GPU mapping
    /// - `AP = 3`: read-only mapping
    pub(crate) const PTE_AP_FW: u64 = 1 << 6;
    pub(crate) const PTE_AP_USER: u64 = 2 << 6;
    pub(crate) const PTE_AP_RO: u64 = 3 << 6;

    /// Access Flag (bit 10).
    pub(crate) const PTE_AF: u64 = 1 << 10;

    /// Non-Global ASID-tagged translation (bit 11, required for user VMs).
    pub(crate) const PTE_NG: u64 = 1 << 11;

    /// Privileged Execute-Never (bit 53).
    pub(crate) const PTE_PXN: u64 = 1 << 53;

    /// Unprivileged Execute-Never / GPU-writable attribute bit (bit 54).
    ///
    /// On Apple UAT leaf descriptors, bit 54 is set on writable data/MMIO
    /// mappings (`0x00c0_...`) and clear on read-only / executable mappings
    /// (`0x0080_...`).
    pub(crate) const PTE_UXN: u64 = 1 << 54;

    /// Apple UAT OS / GPU-accessible leaf marker (bit 55, required on all
    /// valid firmware and GPU leaf descriptors).
    pub(crate) const PTE_OS: u64 = 1 << 55;

    /// Valid branch table descriptor (`VALID | TABLE`).
    pub(crate) const PTE_BRANCH: u64 = PTE_VALID | PTE_TABLE_OR_PAGE;

    /// Firmware coherent shared read-write (`0x00c0_0000_0000_044b`).
    pub(crate) const PTE_FW_SHARED_RW: u64 =
        PTE_OS | PTE_UXN | PTE_AF | PTE_AP_FW | PTE_ATTR_SHARED | PTE_BRANCH;

    /// Firmware coherent shared read-only / root metadata (`0x0080_0000_0000_044b`).
    pub(crate) const PTE_FW_SHARED_RO: u64 =
        PTE_OS | PTE_AF | PTE_AP_FW | PTE_ATTR_SHARED | PTE_BRANCH;

    /// Firmware private cached read-write (`0x00c0_0000_0000_0443`).
    pub(crate) const PTE_FW_PRIVATE_RW: u64 =
        PTE_OS | PTE_UXN | PTE_AF | PTE_AP_FW | PTE_ATTR_NORMAL | PTE_BRANCH;

    /// Firmware MMIO device read-write (`0x00c0_0000_0000_0447`).
    pub(crate) const PTE_FW_DEVICE_RW: u64 =
        PTE_OS | PTE_UXN | PTE_AF | PTE_AP_FW | PTE_ATTR_DEVICE | PTE_BRANCH;

    /// Firmware MMIO device read-only (`0x0080_0000_0000_0447`).
    pub(crate) const PTE_FW_DEVICE_RO: u64 =
        PTE_OS | PTE_AF | PTE_AP_FW | PTE_ATTR_DEVICE | PTE_BRANCH;

    /// Userspace GPU coherent shared read-write (`0x00c0_0000_0000_0c8b`).
    pub(crate) const PTE_GPU_SHARED_RW: u64 =
        PTE_OS | PTE_UXN | PTE_NG | PTE_AF | PTE_AP_USER | PTE_ATTR_SHARED | PTE_BRANCH;

    /// Userspace GPU coherent shared read-only / executable (`0x0080_0000_0000_0c8b`).
    pub(crate) const PTE_GPU_SHARED_RO_EXEC: u64 =
        PTE_OS | PTE_NG | PTE_AF | PTE_AP_USER | PTE_ATTR_SHARED | PTE_BRANCH;

    /// M5 (`G17G`) full-VA upper-root (`TTBAT[asid].ttb1`) selection bit (bit 42).
    pub(crate) const G17G_UPPER_ROOT_BIT: u64 = 1u64 << 42;
    /// M5 (`G17G`) context-relative upper-root selection bit (bit 39).
    pub(crate) const G17G_REL_UPPER_ROOT_BIT: u64 = 1u64 << 39;
}

/// Internal GPU command-processor register numbers programmed via descriptor
/// register arrays (`ComputeProgram`, `TilingProgram`, `FragmentProgram`).
///
/// Naming these registers eliminates opaque hex tuples inside descriptor
/// builders and documents each register's verified role on `G16C`/`G17P`/`G17G`.
pub(crate) mod gpu_reg {
    /// Compute preemption save-area base VA.
    pub(crate) const CDM_SAVE_AREA_BASE: u32 = 0x1a510;
    /// Compute Data Master (CDM) control stream base VA.
    pub(crate) const CDM_CTRL_STREAM_BASE: u32 = 0x1a420;
    /// Compute preemption auxiliary state pointer 0 (`save_area + 0x1480` on G17P / `+0x2980` on G16C).
    pub(crate) const CDM_SAVE_AUX_0: u32 = 0x1a4d0;
    /// Compute preemption auxiliary state pointer 1.
    pub(crate) const CDM_SAVE_AUX_1: u32 = 0x1a4d8;
    /// Compute preemption auxiliary state pointer 2.
    pub(crate) const CDM_SAVE_AUX_2: u32 = 0x1a4e0;
    /// Compute preemption auxiliary state pointer 3.
    pub(crate) const CDM_SAVE_AUX_3: u32 = 0x1a4e8;

    /// Unified Shader Core (USC) executable base VA (`1 << 40` = `0x100_0000_0000`).
    pub(crate) const USC_EXEC_BASE_COMPUTE: u32 = 0x10071;
    /// Compute helper shader binary VA (0 if unused).
    pub(crate) const COMPUTE_HELPER_BINARY: u32 = 0x11841;
    /// Compute helper shader data VA (0 if unused).
    pub(crate) const COMPUTE_HELPER_DATA: u32 = 0x11849;
    /// Compute helper shader configuration word (0 if unused).
    pub(crate) const COMPUTE_HELPER_CONFIG: u32 = 0x11f81;

    /// CDM execution control word (programmed at start & end of register list).
    pub(crate) const CDM_CONTROL: u32 = 0x1a440;
    /// CDM scheduling configuration word.
    pub(crate) const CDM_SCHED_CONFIG: u32 = 0x1a458;
    /// Compute threadgroup/cache configuration register.
    pub(crate) const COMPUTE_CACHE_CONFIG: u32 = 0x101d9;

    /// Dispatch identity / work correlation tag (CDM copy).
    pub(crate) const DISPATCH_IDENTITY_CDM: u32 = 0x1a540;
    /// Dispatch identity / work correlation tag (USC copy).
    pub(crate) const DISPATCH_IDENTITY_USC: u32 = 0x014a9;
    /// Dispatch identity / work correlation tag (scheduler copy).
    pub(crate) const DISPATCH_IDENTITY_SCHED: u32 = 0x0a351;

    /// Hardware UAT context & work tag register 0: `((asid as u64) << 8) | (ordinal & 0xff)`.
    pub(crate) const CONTEXT_WORK_TAG_0: u32 = 0x10201;
    /// Hardware UAT context & work tag register 1: `((asid as u64) << 8) | (ordinal & 0xff)`.
    pub(crate) const CONTEXT_WORK_TAG_1: u32 = 0x10428;

    /// Compute execution gate (`1` to enable execution).
    pub(crate) const COMPUTE_EXECUTION_GATE: u32 = 0x14028;
    /// Compute robustness / fault-capture buffer VA (`va | 1`).
    pub(crate) const COMPUTE_ROBUSTNESS_BUF: u32 = 0x14070;

    /// Operand pool allocator state registers (mirrored into secondary array).
    pub(crate) const OPERAND_STATE_A: u32 = 0x10229;
    pub(crate) const OPERAND_STATE_B: u32 = 0x140a8;
    pub(crate) const OPERAND_RING_0: u32 = 0x10099;
    pub(crate) const OPERAND_RING_1: u32 = 0x10091;
    pub(crate) const OPERAND_RING_2: u32 = 0x0a5c1;
    pub(crate) const OPERAND_RING_3: u32 = 0x0a5c9;

    /// Compute pipeline / operand-class mode control register.
    pub(crate) const COMPUTE_PIPELINE_MODE: u32 = 0x0a599;
    /// Compute memory / dispatch enable flags (`0x2_0000_0001`).
    pub(crate) const COMPUTE_DISPATCH_FLAGS: u32 = 0x0d411;
    /// M5 (`G17G`) CDM tile/dispatch control (`0x54b`).
    pub(crate) const CDM_TILE_CTRL: u32 = 0x0d4a1;
    /// M5 (`G17G`) CDM auxiliary control 6.
    pub(crate) const CDM_AUX_6: u32 = 0x1a141;
    /// M5 (`G17G`) CDM pipeline barrier/sync register.
    pub(crate) const CDM_BARRIER: u32 = 0x0a731;

    /// Auxiliary compute/CDM configuration registers programmed in the standard
    /// 40-register compute sequence.
    pub(crate) const CDM_AUX_0: u32 = 0x1a089;
    pub(crate) const CDM_AUX_1: u32 = 0x1a091;
    pub(crate) const CDM_AUX_2: u32 = 0x1a059;
    pub(crate) const CDM_AUX_3: u32 = 0x1a061;
    pub(crate) const CDM_AUX_4: u32 = 0x1a0b9;
    pub(crate) const CDM_AUX_5: u32 = 0x1a0c1;
    pub(crate) const CDM_CACHE_CTRL: u32 = 0x101d1;
    pub(crate) const CDM_MEM_CTRL: u32 = 0x0d479;
    pub(crate) const CDM_THREADGROUP_CTRL: u32 = 0x1a0e9;
    pub(crate) const CDM_PREEMPT_WATERMARK: u32 = 0x107a1;

    /// Tiling Accelerator (TA) core geometry, buffer, and lifecycle registers.
    pub(crate) const TA_TILEMAP_PRIMARY: u32 = 0x1c039;
    pub(crate) const TA_TILEMAP_MIRROR: u32 = 0x1c9c8;
    pub(crate) const TA_TPC_BASE: u32 = 0x1c0a1;
    pub(crate) const TA_HEAPMETA_PRIMARY: u32 = 0x1c031;
    pub(crate) const TA_HEAPMETA_MIRROR: u32 = 0x1c9c0;
    pub(crate) const TA_UTILE_CONFIG: u32 = 0x10149;
    pub(crate) const TA_MULTISAMPLE_CTRL: u32 = 0x10139;
    pub(crate) const TA_DEFLAKE_1_PRIMARY: u32 = 0x10111;
    pub(crate) const TA_DEFLAKE_1_MIRROR: u32 = 0x1c9b0;
    pub(crate) const TA_DEFLAKE_2_PRIMARY: u32 = 0x10119;
    pub(crate) const TA_DEFLAKE_2_MIRROR: u32 = 0x1c9b8;
    pub(crate) const TA_DEFLAKE_3: u32 = 0x1c950;
    pub(crate) const TA_ENCODER_BASE: u32 = 0x1c880;
    pub(crate) const TA_CONTROL: u32 = 0x1c890;
    pub(crate) const TA_LAYERMETA_PRIMARY: u32 = 0x1c079;
    pub(crate) const TA_LAYERMETA_MIRROR: u32 = 0x1c9d8;
    pub(crate) const USC_EXEC_BASE_VERTEX: u32 = 0x10061;
    pub(crate) const VERTEX_HELPER_BINARY: u32 = 0x11801;
    pub(crate) const VERTEX_HELPER_DATA: u32 = 0x11809;
    pub(crate) const VERTEX_HELPER_CONFIG: u32 = 0x11f71;
    pub(crate) const TA_SIZE_1_PRIMARY: u32 = 0x1c0b1;
    pub(crate) const TA_SIZE_1_MIRROR: u32 = 0x1c850;
    pub(crate) const TA_PPP_CONTROL: u32 = 0x10121;
    pub(crate) const TA_PIXELS: u32 = 0x10129;
    pub(crate) const TA_SCREEN: u32 = 0x101b9;
    pub(crate) const TA_X_BLOCKS: u32 = 0x1c069;
    pub(crate) const TA_Y_BLOCKS: u32 = 0x1c071;
    pub(crate) const TA_SIZE_2: u32 = 0x1c081;
    pub(crate) const TA_SIZE_3: u32 = 0x1c0a9;
    pub(crate) const TA_TARGET_LAYERS: u32 = 0x10169;
    pub(crate) const TA_TARGET_LAYERS_MASKED: u32 = 0x1c9e8;
    pub(crate) const TA_ADMISSION: u32 = 0x1c830;
    pub(crate) const TA_CYCLE_PRIMARY: u32 = 0x1ca30;
    pub(crate) const TA_CYCLE_MIRROR: u32 = 0x16c39;
    pub(crate) const TA_RECORD_INDEX: u32 = 0x1c910;
    pub(crate) const TA_GATE: u32 = 0x0a5a1;
    pub(crate) const TA_LIFECYCLE_0: u32 = 0x1ca10;
    pub(crate) const TA_LIFECYCLE_1: u32 = 0x014a1;
    pub(crate) const TA_LIFECYCLE_2: u32 = 0x0a349;
    pub(crate) const TA_WORK_STAMP_0: u32 = 0x10209;
    pub(crate) const TA_WORK_STAMP_1: u32 = 0x1c9f0;
    pub(crate) const TA_WORK_STAMP_2: u32 = 0x14320;
    pub(crate) const TA_COMPLETION_CTRL: u32 = 0x14308;
    pub(crate) const TA_STATUS_BUF: u32 = 0x14318;

    /// Fragment / 3D rasterizer core registers.
    pub(crate) const FR_UTILE_CONFIG: u32 = 0x10009;
    pub(crate) const FR_STORE_PIPELINE_BIND: u32 = 0x15379;
    pub(crate) const FR_STORE_PIPELINE: u32 = 0x15381;
    pub(crate) const FR_LOAD_PIPELINE_BIND: u32 = 0x15369;
    pub(crate) const FR_LOAD_PIPELINE: u32 = 0x15371;
    pub(crate) const FR_MERGE_UPPER_X: u32 = 0x15131;
    pub(crate) const FR_MERGE_UPPER_Y: u32 = 0x15139;
    pub(crate) const FR_MULTISAMPLE_CTRL: u32 = 0x10019;
    pub(crate) const FR_MACRO_SIZE_PRIMARY: u32 = 0x100b1;
    pub(crate) const FR_MACRO_SIZE_MIRROR: u32 = 0x16030;
    pub(crate) const FR_SCREEN: u32 = 0x100d9;
    pub(crate) const FR_HEAPMETA: u32 = 0x16098;
    pub(crate) const FR_SCISSOR_ARRAY: u32 = 0x15109;
    pub(crate) const FR_DEPTH_BIAS_ARRAY: u32 = 0x15101;
    pub(crate) const FR_AUX_FB_FLAGS: u32 = 0x15021;
    pub(crate) const FR_DIMENSIONS: u32 = 0x15211;
    pub(crate) const FR_AUX_FB_PAGES: u32 = 0x15049;
    pub(crate) const FR_TIB_ENCODING: u32 = 0x10051;
    pub(crate) const FR_DEPTH_DIMENSIONS: u32 = 0x15321;
    pub(crate) const FR_DEPTH_CLEAR: u32 = 0x15301;
    pub(crate) const FR_STENCIL_CLEAR: u32 = 0x15309;
    pub(crate) const FR_OCCLUSION_QUERY: u32 = 0x15311;
    pub(crate) const FR_DEPTH_FLAGS: u32 = 0x15319;
    pub(crate) const FR_DEPTH_BUF_0: u32 = 0x15329;
    pub(crate) const FR_DEPTH_BUF_1: u32 = 0x15331;
    pub(crate) const FR_STENCIL_BUF_0: u32 = 0x15339;
    pub(crate) const FR_STENCIL_BUF_1: u32 = 0x15341;
    pub(crate) const FR_DEPTH_STRIDE_0: u32 = 0x15401;
    pub(crate) const FR_DEPTH_STRIDE_1: u32 = 0x15421;
    pub(crate) const USC_EXEC_BASE_FRAGMENT: u32 = 0x10069;
    pub(crate) const FRAGMENT_HELPER_BINARY: u32 = 0x11821;
    pub(crate) const FRAGMENT_HELPER_DATA: u32 = 0x11829;
    pub(crate) const FRAGMENT_HELPER_CONFIG: u32 = 0x11f79;

    /// M5 (`G17G`) TA / FR extended hardware registers.
    pub(crate) const TA_TILE_CTRL: u32 = 0x0d499;
    pub(crate) const TA_AUX_6: u32 = 0x1a149;
    pub(crate) const TA_BARRIER: u32 = 0x0a739;
    pub(crate) const FR_STORE_PIPELINE_BIND_B: u32 = 0x153b1;
    pub(crate) const FR_STORE_PIPELINE_B: u32 = 0x153b9;
    pub(crate) const FR_MACRO_SIZE_G17G: u32 = 0x16469;
    pub(crate) const FR_SCREEN_G17G: u32 = 0x16471;
    pub(crate) const FR_TILE_CTRL: u32 = 0x0d491;
    pub(crate) const FR_MISC_CTRL_G17G: u32 = 0x16138;
    pub(crate) const FR_AUX_6: u32 = 0x1a151;
    pub(crate) const FR_BARRIER: u32 = 0x0a741;
}
