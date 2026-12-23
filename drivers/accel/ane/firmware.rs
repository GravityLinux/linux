// SPDX-License-Identifier: GPL-2.0
// Copyright 2026 The Gravity Linux Contributors

//! T8142 ANE firmware bootstrap and host IPC.

use crate::program::{Program, TENSOR_PAGES};
use core::ptr::{read_volatile, write_volatile};
use kernel::{
    device::{Bound, Device},
    io::{
        mem::{DevresIoMem, IoMem},
        Io,
    },
    iommu::{apple_dart_fault_count, has_reserved_iova, CoherentAlias, ReservedSnapshot},
    irq::{self, IrqRequest, IrqReturn},
    page::PAGE_SIZE,
    pm::DomainAttachments as Domains,
    prelude::*,
    reset::Reset,
    sync::{
        barrier::{dma_mb, Read, Write},
        Arc, Completion,
    },
    time::{delay::fsleep, msecs_to_jiffies, Delta, Instant, Monotonic},
};

const CPU_CONTROL: usize = 0x1600044;
const DOORBELL: usize = 0x1884000;
const IRQ_PENDING: usize = 0x188c000;
const IRQ_ACK: usize = 0x1890000;

const WINDOW: usize = 1 << 40;
const IMAGE_END: usize = WINDOW + 0x36c000;
const HEAP_END: usize = WINDOW + 0x380000;
const CONTROL: usize = WINDOW + 0x384000;
const CONTROL_SIZE: usize = 0x40000;
const IPC: usize = WINDOW + 0x3d0000;
const IPC_SIZE: usize = 0x14000;
const EXTRA: usize = WINDOW + 0x3e8000;
const EXTRA_SIZE: usize = 0xf00000;
const STATIC_IOVA: usize = WINDOW + 0x1400000;
const TENSOR_IOVA: usize = STATIC_IOVA + 5 * 0x4000;
const DYNAMIC_IOVA: usize = WINDOW + 0x1600000;
const WINDOW_END: usize = WINDOW + 0x10000000;
const COMMAND: usize = CONTROL + 0x300;
const BOOT_READY: u32 = 0x08042006;

const IO: usize = 1;
const DATA_CHAIN_H2T: usize = 7;
const SHARED_MALLOC: usize = 5;
const IO_T2H: usize = 6;
const SLOT_SIZE: usize = 64;
const COMMAND_LIMIT: usize = 0x2000;
const RPC: &[u8] = b"RPC";

const CHANNELS: [(&[u8], u32, usize); 8] = [
    (b"TERMINAL", 2, 768),
    (b"IO", 0, 16),
    (b"DEBUG", 0, 8),
    (b"BUF_H2T", 0, 64),
    (b"BUF_T2H", 1, 64),
    (b"SHAREDMALLOC", 1, 8),
    (b"IO_T2H", 1, 64),
    (b"DATA_CHAIN_H2T", 0, 16),
];

#[derive(Clone, Copy, Default)]
struct Channel {
    base: usize,
    count: usize,
    cursor: usize,
}

impl Channel {
    fn slot(&self) -> usize {
        self.base + self.cursor * SLOT_SIZE
    }

    fn advance(&mut self) {
        self.cursor = (self.cursor + 1) % self.count;
    }
}

struct Shared<'a> {
    alias: CoherentAlias<'a>,
    label: u64,
    released: bool,
}

impl Shared<'_> {
    fn contains(&self, addr: usize, size: usize) -> bool {
        !self.released
            && addr >= self.alias.iova()
            && addr
                .checked_add(size)
                .is_some_and(|end| end <= self.alias.iova() + self.alias.size())
    }
}

struct ActiveJob {
    tag: u64,
    program_id: u32,
    context_id: u32,
    elapsed: Option<Option<u64>>,
}

impl ActiveJob {
    fn matches(&self, tag: u64, ids: u64) -> bool {
        self.tag == tag && self.program_id == ids as u32 && self.context_id == (ids >> 32) as u32
    }
}

struct Resident {
    program: Program,
    id: u32,
    context: u32,
}

#[pin_data]
struct IpcInterrupt {
    io: Arc<DevresIoMem>,
    #[pin]
    pending: Completion,
}

impl irq::Handler for IpcInterrupt {
    fn handle(&self) -> IrqReturn {
        let handled = self.io.try_access_with(|io| {
            let pending = io.try_read32(IRQ_PENDING)?;
            if pending == 0 {
                return Ok::<_, Error>(false);
            }
            io.try_write32(pending, IRQ_ACK)?;
            Ok(true)
        });
        if matches!(handled, Some(Ok(true))) {
            self.pending.complete();
            IrqReturn::Handled
        } else {
            IrqReturn::None
        }
    }
}

pub(crate) struct Firmware<'bound> {
    dev: &'bound Device<Bound>,
    io: Arc<DevresIoMem>,
    irq: Option<Pin<KBox<irq::Registration<'bound, IpcInterrupt>>>>,
    power: Domains<'bound>,
    access: &'static [usize],
    gpio_base: usize,
    pwgate_regs: Option<(u64, u64)>,
    reset: [Reset<'bound>; 2],
    data: ReservedSnapshot<'bound>,
    static_data: CoherentAlias<'bound>,
    tensors: CoherentAlias<'bound>,
    boot: CoherentAlias<'bound>,
    shared: KVec<Shared<'bound>>,
    next_iova: usize,
    channels: [Channel; CHANNELS.len()],
    running: bool,
    disabled: bool,
    #[cfg(CONFIG_PM_SLEEP)]
    s2r_suspended: bool,
    local_configured: usize,
    resident: Option<Resident>,
    active: Option<ActiveJob>,
    retired: Option<ActiveJob>,
    next_tag: u64,
    pub(crate) clock_hz: u32,
}

fn set_pwgate(pwgate_regs: Option<(u64, u64)>, enable: bool) {
    let Some((pwgate_pa, cpu_ps_pa)) = pwgate_regs else {
        return;
    };
    unsafe {
        let pwg_base = kernel::bindings::ioremap(pwgate_pa & !0x3fff, 0x4000);
        let ps_base = kernel::bindings::ioremap(cpu_ps_pa & !0x3fff, 0x4000);
        if !pwg_base.is_null() && !ps_base.is_null() {
            let pwg_ptr = (pwg_base as *mut u8).add((pwgate_pa & 0x3fff) as usize) as *mut u32;
            let ps_ptr = (ps_base as *mut u8).add((cpu_ps_pa & 0x3fff) as usize) as *mut u32;
            if enable {
                // Clean power cycle before bringing the ANE power domain online.
                let ps0 = u32::from_le(core::ptr::read_volatile(ps_ptr));
                core::ptr::write_volatile(ps_ptr, (ps0 & !0x1000_0000).to_le());
                for _ in 0..5000 {
                    if (u32::from_le(core::ptr::read_volatile(ps_ptr)) & 0x1000_0000) == 0 {
                        break;
                    }
                    fsleep(Delta::from_micros(1));
                }
                core::ptr::write_volatile(pwg_ptr, 3u32.to_le());
                for _ in 0..5000 {
                    if (u32::from_le(core::ptr::read_volatile(pwg_ptr)) & 3) == 3 {
                        break;
                    }
                    fsleep(Delta::from_micros(1));
                }
                let pwg2_ptr =
                    (pwg_base as *mut u8).add(((pwgate_pa + 0x24) & 0x3fff) as usize) as *mut u32;
                core::ptr::write_volatile(pwg2_ptr, 0u32.to_le());
                fsleep(Delta::from_micros(50));
                core::ptr::write_volatile(ps_ptr, 0x300u32.to_le());
                for _ in 0..5000 {
                    if (u32::from_le(core::ptr::read_volatile(ps_ptr)) & 0x8ff) == 0 {
                        break;
                    }
                    fsleep(Delta::from_micros(1));
                }
                core::ptr::write_volatile(ps_ptr, 0xfu32.to_le());
                for _ in 0..5000 {
                    if (u32::from_le(core::ptr::read_volatile(ps_ptr)) & 0xff) == 0xff {
                        break;
                    }
                    fsleep(Delta::from_micros(1));
                }
                core::ptr::write_volatile(pwg_ptr, 0u32.to_le());
                for _ in 0..5000 {
                    if (u32::from_le(core::ptr::read_volatile(pwg_ptr)) & 3) == 0 {
                        break;
                    }
                    fsleep(Delta::from_micros(1));
                }
                core::ptr::write_volatile(ps_ptr, 0x1000_000fu32.to_le());
                for _ in 0..5000 {
                    if (u32::from_le(core::ptr::read_volatile(ps_ptr)) & 0x1000_00ff) == 0x1000_00ff {
                        break;
                    }
                    fsleep(Delta::from_micros(1));
                }
            } else {
                let ps = u32::from_le(core::ptr::read_volatile(ps_ptr));
                core::ptr::write_volatile(ps_ptr, (ps & !0x1000_0000).to_le());
                for _ in 0..5000 {
                    if (u32::from_le(core::ptr::read_volatile(ps_ptr)) & 0x1000_0000) == 0 {
                        break;
                    }
                    fsleep(Delta::from_micros(1));
                }
                core::ptr::write_volatile(pwg_ptr, 3u32.to_le());
                for _ in 0..5000 {
                    if (u32::from_le(core::ptr::read_volatile(pwg_ptr)) & 3) == 3 {
                        break;
                    }
                    fsleep(Delta::from_micros(1));
                }
                let pwg2_ptr = (pwg_base as *mut u8).add(((pwgate_pa + 0x24) & 0x3fff) as usize) as *mut u32;
                core::ptr::write_volatile(pwg2_ptr, 0u32.to_le());
                fsleep(Delta::from_micros(50));
            }
        }
        if !pwg_base.is_null() {
            kernel::bindings::iounmap(pwg_base);
        }
        if !ps_base.is_null() {
            kernel::bindings::iounmap(ps_base);
        }
    }
}

impl<'bound> Firmware<'bound> {
    /// Start firmware preserved by the bootloader.
    pub(crate) fn start(
        dev: &'bound Device<Bound>,
        io: IoMem<'bound>,
        irq: IrqRequest<'bound>,
        power: Domains<'bound>,
        access: &'static [usize],
    gpio_base: usize,
        default_data_offset: usize,
        pwgate_regs: Option<(u64, u64)>,
    ) -> Result<Self> {
        if PAGE_SIZE != 0x4000 {
            return Err(EOPNOTSUPP);
        }
        let mut expected: Option<u64> = None;
        let mut detected_split: Option<usize> = None;
        for iova in (WINDOW..IMAGE_END).step_by(PAGE_SIZE) {
            let physical = CoherentAlias::translate(dev, iova as u64).ok_or(ENOENT)?;
            if let Some(exp) = expected {
                if exp != physical {
                    if detected_split.is_some() {
                        dev_err!(dev, "ANE firmware has >2 physical segments at {:#x}\n", iova);
                        return Err(EINVAL);
                    }
                    detected_split = Some(iova - WINDOW);
                }
            }
            expected = physical.checked_add(PAGE_SIZE as u64);
        }
        let data_offset = detected_split.unwrap_or(default_data_offset);
        if data_offset == 0 || data_offset >= IMAGE_END - WINDOW || data_offset % PAGE_SIZE != 0 {
            dev_err!(dev, "ANE invalid firmware data offset {:#x}\n", data_offset);
            return Err(EINVAL);
        }
        let data_size = IMAGE_END - WINDOW - data_offset;
        if !has_reserved_iova(dev, IMAGE_END as u64, WINDOW_END - IMAGE_END) {
            dev_err!(dev, "ANE is missing the reserved IPC IOVA window\n");
            return Err(EINVAL);
        }
        // SAFETY: The bootloader handed off the reserved resident firmware
        // and left its CPU stopped. Only its opaque writable image is saved.
        let data = unsafe { ReservedSnapshot::new(dev, (WINDOW + data_offset) as u64, data_size)? };
        let reset = [
            Reset::exclusive(dev, c"cpu")?,
            Reset::exclusive(dev, c"task")?,
        ];
        // SAFETY: The ANE IPC reserved-memory entry excludes these disjoint
        // regions from DMA allocation. All aliases live until reset.
        let (boot, static_data, tensors) = unsafe {
            (
                CoherentAlias::new(dev, IMAGE_END, EXTRA + EXTRA_SIZE - IMAGE_END, true)?,
                CoherentAlias::new(dev, STATIC_IOVA, 5 * PAGE_SIZE, false)?,
                CoherentAlias::new(dev, TENSOR_IOVA, TENSOR_PAGES * PAGE_SIZE, true)?,
            )
        };
        let mut fw = Self {
            dev,
            io: Arc::new(io.into_devres()?, GFP_KERNEL)?,
            irq: None,
            power,
            access,
            gpio_base,
            pwgate_regs,
            reset,
            data,
            static_data,
            tensors,
            boot,
            shared: KVec::new(),
            next_iova: DYNAMIC_IOVA,
            channels: [Channel::default(); CHANNELS.len()],
            running: false,
            disabled: false,
            #[cfg(CONFIG_PM_SLEEP)]
            s2r_suspended: false,
            local_configured: 0,
            resident: None,
            active: None,
            retired: None,
            next_tag: 1,
            clock_hz: 0,
        };
        for name in [c"cpu", c"task", c"memory"] {
            fw.power.activate_named(name)?;
        }
        for &offset in access {
            fw.io()?.try_write64(3, offset)?;
            fw.local_configured += 1;
        }
        fw.power.activate_named(c"system")?;
        set_pwgate(fw.pwgate_regs, true);
        if fw.pwgate_regs.is_some() {
            for &offset in access {
                fw.io()?.try_write64(3, offset)?;
            }
        }
        fw.io()?.try_write32(0, CPU_CONTROL)?;
        if fw.pwgate_regs.is_some() {
            let _ = fw.reset[0].reset();
        }

        let irq_io = fw.io.clone();
        let handler = try_pin_init!(IpcInterrupt {
            io: irq_io,
            pending <- Completion::new(),
        }? Error);
        // SAFETY: Firmware owns the registration and drops it before removing
        // the power vote or releasing the MMIO mapping.
        let registration =
            unsafe { irq::Registration::new(irq, irq::Flags::TRIGGER_NONE, c"apple-ane", handler) };
        fw.irq = Some(KBox::pin_init(registration, GFP_KERNEL)?);
        fw.bootstrap()?;
        Ok(fw)
    }

    fn io(&self) -> Result<&IoMem<'_>> {
        self.io.access(self.dev)
    }

    fn wait_progress(&self) -> Result {
        let irq = self.irq.as_ref().ok_or(ENODEV)?;
        // Poll the ring after a bounded wait even if a command acknowledgement
        // does not raise a new interrupt.
        irq.handler().pending.wait_timeout(msecs_to_jiffies(1));
        Ok(())
    }

    fn gpio(&self, index: usize) -> Result<u32> {
        self.io()?.try_read32(self.gpio_base + 4 * index)
    }

    fn set_gpio(&self, index: usize, value: u32) -> Result {
        self.io()?.try_write32(value, self.gpio_base + 4 * index)
    }

    fn wait_for_gpio(&self, index: usize, value: u32) -> Result {
        let start = Instant::<Monotonic>::now();
        loop {
            if self.gpio(index)? == value {
                return Ok(());
            }
            if start.elapsed() >= Delta::from_millis(2000) {
                dev_err!(
                    self.dev,
                    "ANE GPIO{} waiting for {:#x}, read {:#x}\n",
                    index,
                    value,
                    self.gpio(index)?
                );
                return Err(ETIMEDOUT);
            }
            fsleep(Delta::from_micros(500));
        }
    }

    fn boot_word(&self, addr: usize) -> *mut u64 {
        let offset = addr - self.boot.iova();
        debug_assert!(offset % 8 == 0 && offset < self.boot.size());
        // SAFETY: Every caller passes an aligned offset in the boot arena.
        unsafe { self.boot.as_ptr().add(offset / 8) }
    }

    fn read(&self, addr: usize) -> u64 {
        // SAFETY: boot_word returns a live aligned shared word.
        u64::from_le(unsafe { read_volatile(self.boot_word(addr)) })
    }

    fn write(&self, addr: usize, value: u64) {
        // SAFETY: boot_word returns a live aligned shared word.
        unsafe { write_volatile(self.boot_word(addr), value.to_le()) };
    }

    fn bootstrap(&mut self) -> Result {
        for index in 0..8 {
            self.set_gpio(index, 0)?;
        }
        self.set_gpio(6, 1)?;
        self.running = true;
        self.io()?.try_write32(0x10, CPU_CONTROL)?;
        self.wait_for_gpio(7, BOOT_READY)?;

        let count = self.gpio(0)? as usize;
        let args_offset = self.gpio(1)? as usize;
        if count != CHANNELS.len()
            || args_offset
                .checked_add(0x1000)
                .is_none_or(|end| end > IPC_SIZE)
            || self.gpio(2)? as usize != WINDOW >> 32
            || self.gpio(3)? as usize != EXTRA_SIZE
        {
            dev_err!(
                self.dev,
                "ANE bootstrap mismatch: count={} args={:#x} win_hi={:#x} extra={:#x}\n",
                count,
                args_offset,
                self.gpio(2)?,
                self.gpio(3)?
            );
            return Err(EPROTO);
        }
        for (offset, value) in [
            (0x08, IPC),
            (0x10, HEAP_END),
            (0x18, WINDOW_END - HEAP_END),
            (0x20, EXTRA),
            (0x28, EXTRA_SIZE),
            (0x50, args_offset | 1),
            (0x58, CONTROL),
            (0x60, CONTROL_SIZE),
        ] {
            self.write(CONTROL + offset, value as u64);
        }

        dma_mb(Write);
        self.set_gpio(0, CONTROL as u32)?;
        self.set_gpio(1, (CONTROL >> 32) as u32)?;
        self.set_gpio(7, !BOOT_READY)?;
        self.wait_for_gpio(7, BOOT_READY)?;
        if (self.gpio(0)? as usize | ((self.gpio(1)? as usize) << 32)) != IPC {
            return Err(EPROTO);
        }

        dma_mb(Read);
        for i in 0..count {
            let desc = IPC + i * 256;
            let mut name = [0; 64];
            for offset in (0..name.len()).step_by(8) {
                name[offset..offset + 8].copy_from_slice(&self.read(desc + offset).to_le_bytes());
            }
            let kind_source = self.read(desc + 0x40);
            let source = (kind_source >> 32) as usize;
            let slots = self.read(desc + 0x48) as u32 as usize;
            let base = usize::try_from(self.read(desc + 0x50))?;
            let (expected_name, kind, _expected_slots) = CHANNELS.get(source).ok_or(EPROTO)?;
            let end = base
                .checked_add(slots.checked_mul(SLOT_SIZE).ok_or(EPROTO)?)
                .ok_or(EPROTO)?;
            if name.split(|&byte| byte == 0).next() != Some(*expected_name)
                || kind_source as u32 != *kind
                || slots == 0
                || base % SLOT_SIZE != 0
                || base < IPC + 256 * count
                || end > IPC + IPC_SIZE
                || self.channels[source].count != 0
                || self
                    .channels
                    .iter()
                    .any(|c| c.count != 0 && c.base < end && base < c.base + SLOT_SIZE * c.count)
            {
                return Err(EPROTO);
            }
            self.channels[source] = Channel {
                base,
                count: slots,
                cursor: 0,
            };
        }

        for (source, channel) in self.channels.iter().enumerate() {
            if CHANNELS[source].1 == 0 {
                for slot in 0..channel.count {
                    self.write(channel.base + slot * SLOT_SIZE, 1);
                }
            }
        }
        dma_mb(Write);
        self.set_gpio(3, BOOT_READY)?;
        self.wait_for_gpio(3, 0)?;

        self.command(IO, &mut [4 << 32, 0], 12)?;
        self.command(IO, &mut [0, 0], 12)?;
        let mut config = [3 << 32, 0];
        self.command(IO, &mut config, 16)?;
        self.clock_hz = config[1] as u32;
        if self.clock_hz == 0 {
            return Err(EPROTO);
        }
        Ok(())
    }

    fn kick(&self, source: usize) -> Result {
        dma_mb(Write);
        self.io()?.try_write32(1 << source, DOORBELL)
    }

    fn allocate_shared(&mut self, size: usize, label: u64) -> Result<(u64, u64)> {
        if size == 0 || size > 0x1000000 {
            return Err(EPROTO);
        }
        let size = kernel::page::page_align(size).ok_or(EOVERFLOW)?;
        let iova = self.next_iova;
        let next = iova.checked_add(size + PAGE_SIZE).ok_or(EOVERFLOW)?;
        if next > WINDOW_END {
            return Err(ENOSPC);
        }
        // SAFETY: This IOVA is reserved for the ANE. Each allocation bumps
        // the cursor, and all aliases live until the firmware is stopped.
        let alias = unsafe { CoherentAlias::new(self.dev, iova, size, true)? };
        let cookie = self.shared.len() as u64 + 1;
        self.shared.push(
            Shared {
                alias,
                label,
                released: false,
            },
            GFP_KERNEL,
        )?;
        self.next_iova = next;
        Ok((iova as u64, cookie))
    }

    fn service(&mut self) -> Result {
        for source in [SHARED_MALLOC, IO_T2H] {
            for _ in 0..self.channels[source].count {
                let slot = self.channels[source].slot();
                let first = self.read(slot);
                if first & 1 != 0 {
                    break;
                }
                dma_mb(Read);
                let size = self.read(slot + 8);
                let label = self.read(slot + 16);
                if first == 0 && size == 0 && label == 0 {
                    break;
                }
                if source == SHARED_MALLOC {
                    if first == 0 {
                        let (addr, cookie) = self.allocate_shared(size.try_into()?, label)?;
                        self.write(slot + 8, 0);
                        self.write(slot + 16, cookie);
                        dma_mb(Write);
                        self.write(slot, addr | 1);
                    } else {
                        if size != 0 || label != 0 {
                            dev_err!(
                                self.dev,
                                "ANE invalid shared-memory request {:#x} {:#x} {:#x}\n",
                                first,
                                size,
                                label
                            );
                            return Err(EPROTO);
                        }
                        let block = self
                            .shared
                            .iter_mut()
                            .find(|block| block.alias.iova() as u64 == first && !block.released)
                            .ok_or_else(|| {
                                dev_err!(
                                    self.dev,
                                    "ANE release of unknown allocation {:#x}\n",
                                    first
                                );
                                EPROTO
                            })?;
                        block.released = true;
                        self.write(slot, first | 1);
                    }
                } else {
                    let addr = usize::try_from(first & !3)?;
                    let size = usize::try_from(size)?;
                    self.notification(addr, size).inspect_err(|_| {
                        dev_err!(
                            self.dev,
                            "ANE unexpected IO_T2H slot {:#x} ({:#x} bytes)\n",
                            addr,
                            size
                        );
                    })?;
                    self.write(slot, first | 1);
                }
                self.kick(source)?;
                self.channels[source].advance();
            }
        }
        Ok(())
    }

    fn notification(&mut self, addr: usize, size: usize) -> Result {
        if addr % 8 != 0 || !matches!(size, 12 | 40 | 96) {
            return Err(EPROTO);
        }
        let block = self
            .shared
            .iter()
            .find(|b| {
                b.label != 0
                    && b.label
                        .to_be_bytes()
                        .split(|&c| c == 0)
                        .any(|bytes| bytes == RPC)
                    && b.contains(addr, size)
            })
            .ok_or(EPROTO)?;
        let offset = (addr - block.alias.iova()) / 8;
        let read = |word: usize| {
            // SAFETY: The notification is aligned and checked to lie inside
            // this RPC allocation. Each branch reads only its declared size.
            u64::from_le(unsafe { read_volatile(block.alias.as_ptr().add(offset + word)) })
        };
        match (size, read(0) >> 32) {
            (96, 0x300) => {
                let tag = read(1);
                let ids = read(2);
                let kind = read(3) >> 32;
                // Firmware can publish a notification for the last retired
                // tag after the next call has started. Acknowledge it on its
                // own without advancing the active submission.
                if self
                    .retired
                    .as_ref()
                    .is_some_and(|job| job.matches(tag, ids))
                    && matches!(kind, 0 | 1 | 3)
                {
                    dev_dbg!(
                        self.dev,
                        "ANE late event kind {} for retired tag {:#x}\n",
                        kind,
                        tag
                    );
                    return Ok(());
                }
                let active = self.active.as_mut().ok_or_else(|| {
                    dev_err!(
                        self.dev,
                        "ANE job notification without an active job, tag {:#x}\n",
                        tag
                    );
                    EPROTO
                })?;
                if !active.matches(tag, ids) {
                    dev_err!(self.dev, "ANE completion tag/IDs/kind {:#x}/{:#x}/{:#x}, expected {:#x}/{:#x}/{:#x}\n",
                        tag, ids, kind, active.tag, active.program_id, active.context_id);
                    return Err(EPROTO);
                }
                match kind {
                    0 | 3 => (),
                    1 if active.elapsed.is_none() => {
                        let start = read(8);
                        let end = read(9);
                        let elapsed = end
                            .checked_sub(start)
                            .filter(|&ticks| start != 0 && ticks != 0)
                            .and_then(|ticks| ticks.checked_mul(1_000_000_000))
                            .map(|duration| duration / u64::from(self.clock_hz));
                        active.elapsed = Some(elapsed);
                    }
                    kind => {
                        dev_err!(self.dev, "ANE unexpected completion kind {:#x}\n", kind);
                        return Err(EPROTO);
                    }
                }
            }
            (12, 0x107) => (),
            (40, 0x302) => {
                dev_dbg!(
                    self.dev,
                    "ANE firmware diagnostic {:#x} for tag {:#x}\n",
                    read(4) as u32,
                    read(1)
                );
            }
            (_, op) => {
                dev_err!(self.dev, "ANE unexpected notification opcode {:#x}\n", op);
                return Err(EPROTO);
            }
        }
        Ok(())
    }

    fn terminate_resident(&mut self) -> Result {
        if let Some(old) = self.resident.take() {
            let ids = u64::from(old.id) | (u64::from(old.context) << 32);
            self.command(IO, &mut [0x203 << 32, ids], 16)?;
            self.command(IO, &mut [0x201 << 32, u64::from(old.id)], 12)?;
        }
        Ok(())
    }

    fn make_resident(&mut self, program: Program) -> Result {
        if self.resident.as_ref().is_some_and(|r| r.program == program) {
            return Ok(());
        }
        self.terminate_resident()?;

        fn write_words(memory: &CoherentAlias<'_>, offset: usize, source: &[u64]) {
            for (word, value) in source.iter().enumerate() {
                // SAFETY: All callers write fixed layouts contained in their
                // designated pages, before publishing the resource pointer.
                unsafe { write_volatile(memory.as_ptr().add(offset / 8 + word), value.to_le()) };
            }
        }
        let pack = |low: u32, high: u32| u64::from(low) | (u64::from(high) << 32);
        let text = program.text();
        let text_size = core::mem::size_of_val(text);
        let resources = program.resources();
        let (out_index, output) = resources.iter().enumerate().next_back().ok_or(EPROTO)?;
        let zero_resource = program.uses_zero_resource();
        let io_order = || {
            Iterator::chain(
                core::iter::once((out_index, output)),
                resources[..out_index].iter().enumerate(),
            )
        };
        // SAFETY: The previous program and context have been removed. Clear
        // stale tails before placing the replacement program and metadata.
        unsafe {
            self.static_data
                .as_ptr()
                .write_bytes(0, self.static_data.size() / 8)
        };

        for (i, pair) in text.chunks(2).enumerate() {
            let word = pack(pair[0], pair.get(1).copied().unwrap_or(0));
            // SAFETY: The entire task stream fits in its dedicated first page.
            unsafe { write_volatile(self.static_data.as_ptr().add(i), word.to_le()) };
        }

        // Network zero describes all external tensors, with the output first.
        write_words(&self.static_data, PAGE_SIZE, &[pack(1, 16)]);
        write_words(
            &self.static_data,
            PAGE_SIZE + 512,
            &[pack(0, resources.len() as u32)],
        );
        for (index, (ordinal, resource)) in io_order().enumerate() {
            let direction = if resource.output { 2 } else { 1 };
            write_words(
                &self.static_data,
                PAGE_SIZE + 520 + index * 48,
                &[
                    pack(1, resource.id),
                    ordinal as u64,
                    direction,
                    0,
                    resource.span as u64,
                    0xffff,
                ],
            );
        }

        // Selector zero identifies task text. Older pointwise packets also
        // keep the witnessed zero-filled resource at selector one.
        let mut operation = [0; 6];
        operation[0] = pack(1, 0);
        operation[1] = pack(
            16,
            (1 + usize::from(zero_resource) + resources.len()) as u32,
        );
        operation[2] = pack(0, 2);
        let mut entry = 3;
        if zero_resource {
            operation[entry] = pack(1, 3);
            entry += 1;
        }
        for (_, resource) in io_order() {
            operation[entry] = pack(resource.selector, resource.id);
            entry += 1;
        }
        write_words(&self.static_data, 2 * PAGE_SIZE, &operation);
        write_words(
            &self.static_data,
            3 * PAGE_SIZE,
            &[1, 24, 32, pack(1, 3), 0, 1, pack(u32::MAX, 4)],
        );
        write_words(
            &self.static_data,
            4 * PAGE_SIZE,
            &[1, pack(0, 1), 0, 0, text_size as u64],
        );

        let mut load = [0; 56];
        load[0] = 0x200 << 32;
        load[55] = u32::MAX as u64;
        let page = |idx: usize| (STATIC_IOVA + idx * PAGE_SIZE) as u64;
        for (slot, resource, attribute, addr, size) in [
            (0, 1002, 4, page(1), 520 + 48 * resources.len()),
            (1, 3, 3, TENSOR_IOVA as u64, PAGE_SIZE),
            (2, 2, 4, page(0), text_size),
            (3, 1003, 4, page(2), 1040),
            (4, 1004, 4, page(3), 56),
            (6, 1005, 4, page(4), 40),
        ] {
            if resource == 3 && !zero_resource {
                continue;
            }
            let start = 1 + slot * 6;
            load[start..start + 6].copy_from_slice(&[
                pack(1, resource),
                attribute,
                1,
                addr,
                size as u64,
                0,
            ]);
        }
        self.command(IO, &mut load, 448)?;
        let id = load[55] as u32;
        if id == u32::MAX {
            return Err(EPROTO);
        }
        // The driver reserves no more than one of the 288 resident contexts.
        let mut create = [0; 75];
        create[0] = 0x202 << 32;
        create[1] = u64::from(id);
        self.command(IO, &mut create, 600)?;
        let context = (create[1] >> 32) as u32;
        if context == u32::MAX {
            return Err(EPROTO);
        }
        self.resident = Some(Resident {
            program,
            id,
            context,
        });
        Ok(())
    }

    fn reset_hardware(&mut self) -> Result {
        let io = self.io.access(self.dev)?;
        let [cpu, task] = &mut self.reset;
        let mut reset = || {
            io.try_write32(0, CPU_CONTROL)?;
            cpu.reset()?;
            task.reset()
        };
        if let Some(irq) = self.irq.as_ref() {
            irq.with_disabled(reset)?;
        } else {
            reset()?;
        }
        self.running = false;
        Ok(())
    }

    fn recover(&mut self) -> Result {
        self.reset_hardware()?;
        // SAFETY: Both reset pulses completed before rewriting shared memory.
        unsafe { self.data.restore() };
        self.shared.clear();
        self.next_iova = DYNAMIC_IOVA;
        self.channels.fill(Channel::default());
        self.active = None;
        self.retired = None;
        self.resident = None;
        // SAFETY: Reset has quiesced DMA to the entire boot arena.
        unsafe { self.boot.as_ptr().write_bytes(0, self.boot.size() / 8) };
        dma_mb(Write);
        self.bootstrap()
    }

    pub(crate) fn execute(
        &mut self,
        program: Program,
        bindings: &[impl Tensor],
    ) -> Result<Option<u64>> {
        if self.disabled || !self.running {
            return Err(ENODEV);
        }
        let result = self.dispatch(program, bindings);
        if let Err(error) = result {
            dev_err!(self.dev, "ANE job failed: {:?}\n", error);
            if let Err(err) = self.recover() {
                dev_err!(self.dev, "ANE firmware recovery failed: {:?}\n", err);
                // Stop accepting work if restarting the transport failed.
                let _ = self.reset_hardware();
                self.disabled = true;
            }
        }
        result
    }

    fn dispatch(&mut self, program: Program, bindings: &[impl Tensor]) -> Result<Option<u64>> {
        let faults = apple_dart_fault_count(self.dev)?;
        self.make_resident(program)?;
        let resident = self.resident.as_ref().ok_or(EPROTO)?;
        let (prog, ctx) = (resident.id, resident.context);
        let tag = self.next_tag;
        self.next_tag = self.next_tag.checked_add(1).ok_or(EOVERFLOW)?;
        let resources = program.resources();
        if bindings.len() != resources.len() {
            return Err(EINVAL);
        }

        let mut cmd = KBox::<[u64; 405]>::zeroed(GFP_KERNEL)?;
        cmd[0] = 0x20c << 32;
        cmd[1] = u64::from(prog) | (u64::from(ctx) << 32);
        cmd[3] = 3;
        cmd[4] = tag;
        cmd[5] = resources.len() as u64;
        for (i, (resource, binding)) in resources.iter().zip(bindings).enumerate() {
            let offset = resource.page * PAGE_SIZE;
            for word in 0..resource.size / 8 {
                let value = if resource.output {
                    0
                } else {
                    binding.read(word)?
                };
                // SAFETY: The verified resource layout gives each binding a
                // bounded, disjoint range of this private DMA arena.
                unsafe { write_volatile(self.tensors.as_ptr().add(offset / 8 + word), value) };
            }
            let slot = 12 + i * 6;
            cmd[slot..slot + 6].copy_from_slice(&[
                1 | (u64::from(resource.id) << 32),
                u64::from(resource.output),
                3,
                (TENSOR_IOVA + offset) as u64,
                resource.size as u64,
                0,
            ]);
        }
        self.active = Some(ActiveJob {
            tag,
            program_id: prog,
            context_id: ctx,
            elapsed: None,
        });
        self.command(DATA_CHAIN_H2T, cmd.as_mut_slice(), 3240)?;

        let start = Instant::<Monotonic>::now();
        let elapsed = loop {
            self.service()?;
            if let Some(elapsed) = self.active.as_ref().and_then(|current| current.elapsed) {
                break elapsed;
            }
            if start.elapsed() >= Delta::from_millis(2000) {
                return Err(ETIMEDOUT);
            }
            self.wait_progress()?;
        };
        self.retired = self.active.take();
        if apple_dart_fault_count(self.dev)? != faults {
            return Err(EFAULT);
        }
        dma_mb(Read);
        for (resource, binding) in resources.iter().zip(bindings).filter(|(r, _)| r.output) {
            let offset = resource.page * PAGE_SIZE;
            for word in 0..resource.size / 8 {
                // SAFETY: The completed job owned this range and sizes come
                // exclusively from the verified program resource layout.
                let value = unsafe { read_volatile(self.tensors.as_ptr().add(offset / 8 + word)) };
                binding.write(word, value)?;
            }
        }
        Ok(elapsed)
    }

    fn command(&mut self, channel: usize, words: &mut [u64], size: usize) -> Result {
        if size < 8 || size > COMMAND_LIMIT || words.len() != size.div_ceil(8) {
            return Err(EINVAL);
        }
        let op = words[0] >> 32;
        let slot = self.channels[channel].slot();
        if self.read(slot) & 1 == 0 {
            return Err(EBUSY);
        }
        for (idx, &word) in words.iter().enumerate() {
            self.write(COMMAND + idx * 8, word);
        }
        self.write(slot + 8, size as u64);
        for word in 2..8 {
            self.write(slot + word * 8, 0);
        }
        dma_mb(Write);
        self.write(slot, COMMAND as u64);
        self.kick(channel)?;
        let start = Instant::<Monotonic>::now();
        loop {
            self.service()?;
            if self.read(slot) == COMMAND as u64 | 1 {
                break;
            }
            if start.elapsed() >= Delta::from_millis(2000) {
                dev_err!(self.dev, "ANE IPC command {:#x} timed out\n", op);
                return Err(ETIMEDOUT);
            }
            self.wait_progress()?;
        }
        dma_mb(Read);
        self.channels[channel].advance();
        for (idx, word) in words.iter_mut().enumerate() {
            *word = self.read(COMMAND + idx * 8);
        }
        if words[0] != op << 32 {
            dev_err!(
                self.dev,
                "ANE IPC command {:#x} returned {:#x}\n",
                op,
                words[0]
            );
            return Err(EIO);
        }
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    pub(crate) fn retain_for_s2idle(&self) {
        if self.running {
            self.power.set_awake_path();
        }
    }

    #[cfg(CONFIG_PM_SLEEP)]
    pub(crate) fn prepare_for_s2r(&mut self) -> Result {
        if self.s2r_suspended {
            return Ok(());
        }
        if self.running {
            if !self.disabled {
                let _ = self.terminate_resident();
            }
            self.reset_hardware()?;
            // SAFETY: Reset quiesced DMA, including to the firmware data segment.
            unsafe { self.data.restore() };
            self.shared.clear();
            self.next_iova = DYNAMIC_IOVA;
            self.channels.fill(Channel::default());
            self.active = None;
            self.retired = None;
            self.resident = None;
            // SAFETY: Reset quiesced DMA to the entire boot arena.
            unsafe { self.boot.as_ptr().write_bytes(0, self.boot.size() / 8) };
            dma_mb(Write);
        }
        /*
         * Runs during PM prepare (before genpd_prepare raises prepared_count) so
         * pmp_report_ane ("system") actually powers off before pmp-report's
         * suspend_late snapshots its target mask.
         */
        let _ = self.power.deactivate_named(c"system");
        if let Ok(io) = self.io() {
            set_pwgate(self.pwgate_regs, false);
            for &offset in &self.access[..self.local_configured] {
                let _ = io.try_write64(2, offset);
            }
        }
        self.local_configured = 0;
        for name in [c"memory", c"task", c"cpu"] {
            let _ = self.power.deactivate_named(name);
        }
        self.s2r_suspended = true;
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    pub(crate) fn complete_from_s2r(&mut self) -> Result {
        if !self.s2r_suspended {
            return Ok(());
        }
        self.s2r_suspended = false;
        /*
         * Flush genpd_complete()'s asynchronous power_off_work on pm_wq so
         * suspended PM/PMP domains transition cleanly to OFF before we
         * re-activate them (avoiding a stale ON state from resume_noirq).
         */
        Domains::flush_pm_wq();
        for name in [c"cpu", c"task", c"memory"] {
            self.power.activate_named(name)?;
        }
        for &offset in self.access {
            self.io()?.try_write64(3, offset)?;
            self.local_configured += 1;
        }
        self.power.activate_named(c"system")?;
        set_pwgate(self.pwgate_regs, true);
        if self.pwgate_regs.is_some() {
            for &offset in self.access {
                self.io()?.try_write64(3, offset)?;
            }
        }
        /* Wait briefly for PMP/PMGR power-rail settle on warm S2R resume. */
        fsleep(Delta::from_millis(5));
        self.io()?.try_write32(0, CPU_CONTROL)?;
        if self.pwgate_regs.is_some() {
            let _ = self.reset[0].reset();
        }
        if !self.disabled {
            if let Err(err) = self.bootstrap() {
                dev_err!(self.dev, "ANE resume bootstrap failed: {:?}\n", err);
                let _ = self.reset_hardware();
                self.disabled = true;
                return Err(err);
            }
        }
        Ok(())
    }
}

pub(crate) trait Tensor {
    fn read(&self, word: usize) -> Result<u64>;
    fn write(&self, word: usize, value: u64) -> Result;
}

impl Drop for Firmware<'_> {
    fn drop(&mut self) {
        #[cfg(CONFIG_PM_SLEEP)]
        if self.s2r_suspended {
            drop(self.irq.take());
            return;
        }
        if self.running {
            if !self.disabled {
                let _ = self.terminate_resident();
            }
            drop(self.irq.take());
            if let Err(err) = self.reset_hardware() {
                dev_err!(self.dev, "ANE reset at shutdown failed: {:?}\n", err);
            } else {
                // SAFETY: Reset quiesced DMA, including to the data segment.
                unsafe { self.data.restore() };
            }
        }
        drop(self.irq.take());
        let _ = self.power.deactivate_named(c"system");
        if let Ok(io) = self.io() {
            set_pwgate(self.pwgate_regs, false);
        for &offset in &self.access[..self.local_configured] {
                let _ = io.try_write64(2, offset);
            }
        }
        // The physical domains stay active until the power owner drops.
    }
}
