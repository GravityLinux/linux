// SPDX-License-Identifier: GPL-2.0-or-later

//! Apple Secure Enclave Processor (SEP) RPMSG transport driver.
//!
//! Exposes each dynamically discovered SEP endpoint (`xarm`, `sbio`, `sks`,
//! `scrd`, ...) as an `rpmsg_char` device (`/dev/rpmsg*`) with lazy OOL DMA
//! buffer provisioning via the SEP control endpoint (`EP 0x00`).
//!
//! Wire format on `/dev/rpmsg*` (both `read()` and `write()`):
//! - bytes `[0..8]`  : little-endian 64-bit SEP mailbox `msg0`
//! - bytes `[8..end]`: optional OOL buffer payload (`IN` on write, `OUT` on read)
//!
//! Copyright The Gravity Linux Contributors

use core::{
    arch::asm,
    pin::Pin,
    sync::atomic::{
        AtomicBool,
        AtomicU8, //
    },
};
use core::sync::atomic::Ordering;

use kernel::{
    c_str,
    device::{
        self,
        Core, //
    },
    dma::{
        Coherent,
        Device as DmaDevice,
        DmaMask, //
    },
    module_platform_driver,
    new_condvar,
    new_mutex,
    new_spinlock_irq,
    of,
    platform,
    prelude::*,
    rpmsg::{
        ChrdevHost,
        EndpointOps,
        RxSender, //
    },
    soc::apple::mailbox::{
        MailCallback,
        Mailbox,
        Message, //
    },
    sync::{
        aref::ARef,
        lock::spinlock::SpinLockIrq,
        Arc,
        CondVar,
        CondVarTimeoutResult,
        Mutex, //
    },
    time::msecs_to_jiffies,
    workqueue::{
        impl_has_work,
        new_work,
        OwnedQueue,
        Queue,
        Work,
        WorkItem, //
    }, //
};
#[cfg(CONFIG_PM_SLEEP)]
use kernel::{
    pm,
    time::{
        delay::fsleep,
        Delta, //
    },
};

const SEP_EP_CNTL: u8 = 0x00;
const SEP_EP_DISCOVER: u8 = 0xfd;
const SEP_EP_SHMEM: u8 = 0xfe;
const SEP_EP_MAX: usize = 256;

const SEP_DISC_NAME: u8 = 0x00;
const SEP_DISC_CAPS: u8 = 0x01;

const SEP_CNTL_NOP: u8 = 0x01;
const SEP_CNTL_REPLY: u8 = 0x01;
const SEP_CNTL_SET_OOL_IN_ADDR: u8 = 0x02;
const SEP_CNTL_SET_OOL_OUT_ADDR: u8 = 0x03;
const SEP_CNTL_SET_OOL_IN_SIZE: u8 = 0x04;
const SEP_CNTL_SET_OOL_OUT_SIZE: u8 = 0x05;
#[cfg(CONFIG_PM_SLEEP)]
const SEP_CNTL_SLEEP: u8 = 0x0c;
#[cfg(CONFIG_PM_SLEEP)]
const SEP_CNTL_SLEEP_DEEP: u8 = 0x02;
const SEP_CNTL_ACTIVE: u8 = 0x0d;

const SEP_SUSP_NONE: u8 = 0;
#[cfg(CONFIG_PM_SLEEP)]
const SEP_SUSP_S2IDLE: u8 = 1;
#[cfg(CONFIG_PM_SLEEP)]
const SEP_SUSP_DEEP: u8 = 2;
const SEP_CNTL_KEYWRAP_ACTIVE: u8 = 0x10;
const SEP_CNTL_NAP_REQ: u8 = 0x11;
const SEP_CNTL_NAP_OK: u8 = 0x12;
const SEP_CNTL_OS_ACTIVE: u8 = 0x15;
const SEP_CNTL_PLAT_INFO: u8 = 0x29;

const SEP_PAGE_4K: usize = 0x1000;
const SEP_PAGE_16K: usize = 0x4000;
const SEP_PANIC_SLOT_SIZE: usize = 0x8000;
const SEP_MAX_OOL_BYTES: usize = 16 * SEP_PAGE_16K; // 256 KiB sanity cap
const SEP_EARLY_RX_MAX: usize = 32;
const SEP_RX_FIFO_SIZE: usize = 128;
const SEP_CNTL_TIMEOUT_MS: u32 = 5000;
#[cfg(CONFIG_PM_SLEEP)]
const SEP_CNTL_SLEEP_TIMEOUT_MS: u32 = 15000;

#[inline]
fn sep_msg_ep(m: u64) -> u8 {
    (m & 0xff) as u8
}

#[inline]
fn sep_msg_tag(m: u64) -> u8 {
    ((m >> 8) & 0xff) as u8
}

#[inline]
fn sep_msg_type(m: u64) -> u8 {
    ((m >> 16) & 0xff) as u8
}

#[inline]
fn sep_msg_param(m: u64) -> u8 {
    ((m >> 24) & 0xff) as u8
}

#[inline]
fn sep_msg_data(m: u64) -> u32 {
    ((m >> 32) & 0xffff_ffff) as u32
}

#[inline]
fn sep_make_msg(ep: u8, tag: u8, typ: u8, param: u8, data: u32) -> u64 {
    (ep as u64)
        | ((tag as u64) << 8)
        | ((typ as u64) << 16)
        | ((param as u64) << 24)
        | ((data as u64) << 32)
}

#[inline]
fn align_up(v: usize, a: usize) -> usize {
    (v + a - 1) & !(a - 1)
}

#[inline(always)]
fn dma_barrier() {
    // SAFETY: Architectural full-system data synchronization barrier for DMA visibility.
    unsafe {
        asm!("dsb sy");
    }
}

struct RxRing {
    buf: [u64; SEP_RX_FIFO_SIZE],
    head: usize,
    tail: usize,
    count: usize,
}

impl RxRing {
    const fn new() -> Self {
        Self {
            buf: [0; SEP_RX_FIFO_SIZE],
            head: 0,
            tail: 0,
            count: 0,
        }
    }

    fn push(&mut self, msg0: u64) -> bool {
        if self.count == SEP_RX_FIFO_SIZE {
            return false;
        }
        self.buf[self.tail] = msg0;
        self.tail = (self.tail + 1) % SEP_RX_FIFO_SIZE;
        self.count += 1;
        true
    }

    fn pop(&mut self) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        let v = self.buf[self.head];
        self.head = (self.head + 1) % SEP_RX_FIFO_SIZE;
        self.count -= 1;
        Some(v)
    }
}

struct CntlWait {
    next_tag: u8,
    waiting_tag: Option<u8>,
    reply_data: Option<u32>,
    active_seq: u32,
}

impl CntlWait {
    const fn new() -> Self {
        Self {
            next_tag: 0,
            waiting_tag: None,
            reply_data: None,
            active_seq: 0,
        }
    }
}

struct EpInner {
    name: Option<[u8; 4]>,
    name_len: usize,
    caps: Option<u32>,
    registered: bool,
    ool_in: Option<Coherent<[u8]>>,
    ool_out: Option<Coherent<[u8]>>,
    rx: Option<RxSender>,
    early_rx: KVec<KVec<u8>>,
}

impl EpInner {
    fn new() -> Self {
        Self {
            name: None,
            name_len: 0,
            caps: None,
            registered: false,
            ool_in: None,
            ool_out: None,
            rx: None,
            early_rx: KVec::new(),
        }
    }

    fn name_str(&self) -> &str {
        match &self.name {
            Some(buf) => core::str::from_utf8(&buf[..self.name_len]).unwrap_or("?"),
            None => "?",
        }
    }
}

#[pin_data]
struct EpState {
    id: u8,
    /// Serializes lazy OOL provisioning via `cntl` RPC (never acquired on `rx_wq`).
    #[pin]
    ool_lock: Mutex<()>,
    /// Serializes endpoint attach/detach, OOL copies, and RX delivery (never held across `cntl` RPC).
    #[pin]
    inner: Mutex<EpInner>,
}

impl EpState {
    fn new(id: u8) -> impl PinInit<Self> {
        pin_init!(Self {
            id,
            ool_lock <- new_mutex!(()),
            inner <- new_mutex!(EpInner::new()),
        })
    }
}

struct SepIrqCtx {
    sep: Arc<SepState>,
    /// Points to the `OwnedQueue` stored in `SepDriver`, which always outlives
    /// `SepDriver::mbox` (dropped before `rx_queue`).
    rx_queue: *const Queue,
}

// SAFETY: `Queue` is `Send + Sync`, and `SepDriver` drops `mbox` (stopping IRQs
// and dropping `SepIrqCtx`) strictly before `rx_queue` is dropped.
unsafe impl Send for SepIrqCtx {}
// SAFETY: Same lifetime guarantee as `Send`.
unsafe impl Sync for SepIrqCtx {}

struct SepMailCallback;

impl MailCallback for SepMailCallback {
    type Data = Arc<SepIrqCtx>;

    fn recv_message(data: kernel::sync::ArcBorrow<'_, SepIrqCtx>, msg: Message) {
        let pushed = data.sep.rx_fifo.lock().push(msg.msg0);
        if !pushed {
            dev_err!(
                data.sep.dev,
                "RX FIFO overflow dropping {:#018x}\n",
                msg.msg0
            );
        }
        // SAFETY: `rx_queue` remains valid until `SepDriver::mbox` is dropped.
        let queue = unsafe { &*data.rx_queue };
        let _ = queue.enqueue(data.sep.clone());
    }
}

#[pin_data]
struct SepState {
    dev: ARef<device::Device>,
    #[pin]
    rx_fifo: SpinLockIrq<RxRing>,
    #[pin]
    rx_work: Work<SepState>,
    #[pin]
    cntl_rpc_lock: Mutex<()>,
    #[pin]
    cntl_wait: Mutex<CntlWait>,
    #[pin]
    cntl_cv: CondVar,
    #[pin]
    mbox: Mutex<Option<Mailbox<SepMailCallback>>>,
    #[pin]
    shmem: Mutex<Option<Coherent<[u8]>>>,
    #[pin]
    chrdev: Mutex<Option<Pin<KBox<ChrdevHost<SepEndpoint>>>>>,
    #[pin]
    pending_epts: Mutex<KVec<(u8, [u8; 4], usize)>>,
    #[allow(dead_code)]
    suspending: AtomicBool,
    #[allow(dead_code)]
    suspend_mode: AtomicU8,
    eps: KVec<Arc<EpState>>,
}

impl_has_work! {
    impl HasWork<Self, 0> for SepState { self.rx_work }
}

impl WorkItem for SepState {
    type Pointer = Arc<Self>;

    fn run(this: Arc<Self>) {
        loop {
            let Some(msg0) = this.rx_fifo.lock().pop() else {
                break;
            };
            match sep_msg_ep(msg0) {
                SEP_EP_DISCOVER => this.handle_discover(msg0),
                SEP_EP_CNTL => this.handle_cntl(msg0),
                _ => this.handle_ep_rx(msg0),
            }
        }
    }
}

impl SepState {
    fn new(dev: ARef<device::Device>) -> Result<Arc<Self>> {
        let mut eps = KVec::with_capacity(SEP_EP_MAX, GFP_KERNEL)?;
        for i in 0..SEP_EP_MAX {
            eps.push(Arc::pin_init(EpState::new(i as u8), GFP_KERNEL)?, GFP_KERNEL)?;
        }

        Arc::pin_init(
            pin_init!(Self {
                dev,
                rx_fifo <- new_spinlock_irq!(RxRing::new()),
                rx_work <- new_work!("apple_sep_rx"),
                cntl_rpc_lock <- new_mutex!(()),
                cntl_wait <- new_mutex!(CntlWait::new()),
                cntl_cv <- new_condvar!(),
                mbox <- new_mutex!(None),
                shmem <- new_mutex!(None),
                chrdev <- new_mutex!(None),
                pending_epts <- new_mutex!(KVec::new()),
                suspending: AtomicBool::new(false),
                suspend_mode: AtomicU8::new(SEP_SUSP_NONE),
                eps,
            }),
            GFP_KERNEL,
        )
    }

    fn send_raw(&self, msg0: u64, atomic: bool) -> Result {
        let guard = self.mbox.lock();
        let mbox = guard.as_ref().ok_or(ENODEV)?;
        mbox.send(Message { msg0, msg1: 0 }, atomic)
    }

    fn cntl_rpc(&self, typ: u8, param: u8, data: u32) -> Result {
        self.cntl_rpc_timeout(typ, param, data, SEP_CNTL_TIMEOUT_MS)
    }

    fn cntl_rpc_timeout(&self, typ: u8, param: u8, data: u32, timeout_ms: u32) -> Result {
        let _rpc_guard = self.cntl_rpc_lock.lock();

        let tag = {
            let mut wait = self.cntl_wait.lock();
            wait.next_tag = wait.next_tag.wrapping_add(1);
            if wait.next_tag == 0 {
                wait.next_tag = 1;
            }
            let tag = wait.next_tag;
            wait.waiting_tag = Some(tag);
            wait.reply_data = None;
            tag
        };

        if let Err(e) = self.send_raw(sep_make_msg(SEP_EP_CNTL, tag, typ, param, data), false) {
            let mut wait = self.cntl_wait.lock();
            wait.waiting_tag = None;
            return Err(e);
        }

        let mut wait = self.cntl_wait.lock();
        let mut rem = msecs_to_jiffies(timeout_ms);
        while wait.reply_data.is_none() {
            match self.cntl_cv.wait_interruptible_timeout(&mut wait, rem) {
                CondVarTimeoutResult::Woken { jiffies } => {
                    rem = jiffies;
                    if rem == 0 && wait.reply_data.is_none() {
                        wait.waiting_tag = None;
                        dev_err!(
                            self.dev,
                            "cntl timeout: type={:#04x} param={:#04x} data={:#010x}\n",
                            typ,
                            param,
                            data
                        );
                        return Err(ETIMEDOUT);
                    }
                }
                CondVarTimeoutResult::Timeout => {
                    wait.waiting_tag = None;
                    dev_err!(
                        self.dev,
                        "cntl timeout: type={:#04x} param={:#04x} data={:#010x}\n",
                        typ,
                        param,
                        data
                    );
                    return Err(ETIMEDOUT);
                }
                CondVarTimeoutResult::Signal { .. } => {
                    wait.waiting_tag = None;
                    return Err(ERESTARTSYS);
                }
            }
        }

        let reply = wait.reply_data.take().unwrap_or(0);
        wait.waiting_tag = None;
        if reply != data {
            dev_err!(
                self.dev,
                "cntl mismatch: type={:#04x} param={:#04x} sent={:#010x} got={:#010x}\n",
                typ,
                param,
                data,
                reply
            );
            return Err(EIO);
        }
        Ok(())
    }

    fn provision_ool(&self, ep: &EpState) -> Result {
        let _ool_guard = ep.ool_lock.lock();

        let caps = {
            let inner = ep.inner.lock();
            if inner.ool_in.is_some() || inner.ool_out.is_some() {
                return Ok(());
            }
            match inner.caps {
                Some(c) => c,
                None => return Err(ENODEV),
            }
        };

        let in_pages = ((caps >> 8) & 0xff) as usize;
        let out_pages = ((caps >> 24) & 0xff) as usize;
        let in_size = in_pages * SEP_PAGE_16K;
        let out_size = out_pages * SEP_PAGE_16K;

        if in_size > SEP_MAX_OOL_BYTES || out_size > SEP_MAX_OOL_BYTES {
            dev_err!(self.dev, "ep {:#04x}: bogus OOL caps {:#010x}\n", ep.id, caps);
            return Err(EINVAL);
        }

        // SAFETY: `self.dev` is bound to `SepDriver` for the entire lifetime of `SepState`.
        let bound_dev = unsafe { self.dev.as_bound() };

        let ool_in = if in_size > 0 {
            let buf = Coherent::<u8>::zeroed_slice(bound_dev, in_size, GFP_KERNEL)?;
            let dma = buf.dma_address();
            if (dma & (SEP_PAGE_4K as u64 - 1)) != 0 || (dma >> 44) != 0 {
                dev_err!(self.dev, "ep {:#04x}: invalid OOL IN IOVA {:#x}\n", ep.id, dma);
                return Err(ERANGE);
            }
            self.cntl_rpc(SEP_CNTL_SET_OOL_IN_SIZE, ep.id, in_size as u32)?;
            self.cntl_rpc(SEP_CNTL_SET_OOL_IN_ADDR, ep.id, (dma >> 12) as u32)?;
            Some(buf)
        } else {
            None
        };

        let ool_out = if out_size > 0 {
            let buf = Coherent::<u8>::zeroed_slice(bound_dev, out_size, GFP_KERNEL)?;
            let dma = buf.dma_address();
            if (dma & (SEP_PAGE_4K as u64 - 1)) != 0 || (dma >> 44) != 0 {
                dev_err!(self.dev, "ep {:#04x}: invalid OOL OUT IOVA {:#x}\n", ep.id, dma);
                return Err(ERANGE);
            }
            self.cntl_rpc(SEP_CNTL_SET_OOL_OUT_SIZE, ep.id, out_size as u32)?;
            self.cntl_rpc(SEP_CNTL_SET_OOL_OUT_ADDR, ep.id, (dma >> 12) as u32)?;
            Some(buf)
        } else {
            None
        };

        let in_dma = ool_in.as_ref().map_or(0, |b| b.dma_address());
        let out_dma = ool_out.as_ref().map_or(0, |b| b.dma_address());

        let mut inner = ep.inner.lock();
        inner.ool_in = ool_in;
        inner.ool_out = ool_out;
        dev_info!(
            self.dev,
            "ep {:#04x} ({}): provisioned OOL IN={:#x}({:#x}) OUT={:#x}({:#x})\n",
            ep.id,
            inner.name_str(),
            in_dma,
            in_size,
            out_dma,
            out_size
        );
        Ok(())
    }

    fn register_eptdev(&self, ep_id: u8, name_bytes: [u8; 4], name_len: usize) {
        let name = core::str::from_utf8(&name_bytes[..name_len]).unwrap_or("?");
        let mut ch_buf = [0u8; 24];
        let prefix = b"apple-sep-";
        let total_len = prefix.len() + name_len;
        ch_buf[..prefix.len()].copy_from_slice(prefix);
        ch_buf[prefix.len()..total_len].copy_from_slice(&name_bytes[..name_len]);
        let ch_name = core::str::from_utf8(&ch_buf[..total_len]).unwrap_or("apple-sep");

        let chrdev_guard = self.chrdev.lock();
        #[cfg(CONFIG_PM_SLEEP)]
        if self.suspending.load(Ordering::Acquire) {
            let _ = self
                .pending_epts
                .lock()
                .push((ep_id, name_bytes, name_len), GFP_KERNEL);
            return;
        }
        if let Some(host) = chrdev_guard.as_ref() {
            if let Err(e) = host.as_ref().create_eptdev(ch_name, ep_id as u32, ep_id as u32) {
                dev_err!(
                    self.dev,
                    "failed to create rpmsg_char for ep {:#04x} ({}): {:?}\n",
                    ep_id,
                    name,
                    e
                );
            }
        }
    }

    fn handle_discover(&self, msg0: u64) {
        let typ = sep_msg_type(msg0);
        let ep_id = sep_msg_param(msg0);
        let data = sep_msg_data(msg0);
        let ep = &self.eps[ep_id as usize];

        let register_name: Option<([u8; 4], usize, u32)> = {
            let mut inner = ep.inner.lock();
            match typ {
                SEP_DISC_NAME => {
                    let raw = data.to_be_bytes();
                    let mut len = 4;
                    while len > 0 && raw[len - 1] == b' ' {
                        len -= 1;
                    }
                    if let Some(existing) = inner.name {
                        if existing == raw {
                            dev_warn!(
                                self.dev,
                                "DISC duplicate name for ep {:#04x} ('{}')\n",
                                ep_id,
                                inner.name_str()
                            );
                        } else {
                            dev_err!(
                                self.dev,
                                "DISC conflicting name for ep {:#04x} (existing '{}')\n",
                                ep_id,
                                inner.name_str()
                            );
                        }
                        return;
                    }
                    inner.name = Some(raw);
                    inner.name_len = len;
                }
                SEP_DISC_CAPS => {
                    if let Some(existing) = inner.caps {
                        if existing == data {
                            dev_warn!(
                                self.dev,
                                "DISC duplicate caps for ep {:#04x} ({:#010x})\n",
                                ep_id,
                                data
                            );
                        } else {
                            dev_err!(
                                self.dev,
                                "DISC conflicting caps for ep {:#04x}: existing {:#010x}, got {:#010x}\n",
                                ep_id,
                                existing,
                                data
                            );
                        }
                        return;
                    }
                    inner.caps = Some(data);
                }
                _ => {
                    dev_dbg!(
                        self.dev,
                        "DISC unknown type {:#04x} ep={:#04x} data={:#010x}\n",
                        typ,
                        ep_id,
                        data
                    );
                    return;
                }
            }

            if inner.registered {
                None
            } else if let (Some(name), Some(caps)) = (inner.name, inner.caps) {
                inner.registered = true;
                Some((name, inner.name_len, caps))
            } else {
                None
            }
        };

        let Some((name_bytes, name_len, caps)) = register_name else {
            return;
        };
        let name = core::str::from_utf8(&name_bytes[..name_len]).unwrap_or("?");
        dev_info!(
            self.dev,
            "discovered ep {:#04x} '{}' (caps={:#010x})\n",
            ep_id,
            name,
            caps
        );

        // EP 0x00 (`cntl`) is owned exclusively by this driver for OOL provisioning.
        if ep_id == SEP_EP_CNTL {
            return;
        }

        self.register_eptdev(ep_id, name_bytes, name_len);

        // macOS does not send SEP_CNTL_NOP during discovery; it avoids this
        // stall because built-in clients (xars, sbio, scrd, skdl, sks) attach
        // and lazily provision OOL buffers via cntl within a few ms of each
        // DISC announcement, resetting SEP's idle timer. On Linux, OOL buffers
        // are also provisioned lazily on open() and only apple-xarmd (xarm)
        // attaches at boot, leaving ~125+ ms of AP->SEP silence after
        // READ_ROOT where newer SEP firmware (e.g. T8140) can autonomously
        // hardware-nap without sending SEP_CNTL_NAP_REQ, stalling scrd/sks
        // discovery until the next A2I doorbell (and deadlocking SEP_CNTL_SLEEP
        // if system suspend freezes apple-xarmd first). Send a harmless
        // fire-and-forget NOP (tag=0) once SEP is active to keep it awake
        // through post-boot endpoint discovery without eagerly allocating OOL
        // DMA buffers for unused endpoints.
        let active = self.cntl_wait.lock().active_seq > 0;
        let suspending = self.suspending.load(Ordering::Acquire);
        if active && !suspending {
            let _ = self.send_raw(
                sep_make_msg(SEP_EP_CNTL, 0, SEP_CNTL_NOP, 0, 0),
                false,
            );
        }
    }

    fn handle_cntl(&self, msg0: u64) {
        let tag = sep_msg_tag(msg0);
        let typ = sep_msg_type(msg0);
        let data = sep_msg_data(msg0);

        if typ == SEP_CNTL_REPLY && tag != 0 {
            let matched = {
                let mut wait = self.cntl_wait.lock();
                if wait.waiting_tag == Some(tag) {
                    wait.reply_data = Some(data);
                    true
                } else {
                    false
                }
            };
            if matched {
                self.cntl_cv.notify_all();
            }
            return;
        }

        if tag == 0 {
            match typ {
                SEP_CNTL_REPLY => return, // unsolicited NOP
                SEP_CNTL_ACTIVE => {
                    dev_info!(self.dev, "SEP active (boot complete)\n");
                    {
                        let mut wait = self.cntl_wait.lock();
                        wait.active_seq = wait.active_seq.wrapping_add(1);
                    }
                    self.cntl_cv.notify_all();
                    return;
                }
                SEP_CNTL_KEYWRAP_ACTIVE => {
                    dev_dbg!(self.dev, "SEP key-wrapping subsystem active\n");
                    return;
                }
                SEP_CNTL_OS_ACTIVE => {
                    dev_info!(self.dev, "SEP OS fully active\n");
                    return;
                }
                SEP_CNTL_PLAT_INFO => {
                    dev_info!(self.dev, "SEP platform info: {:#010x}\n", data);
                    return;
                }
                SEP_CNTL_NAP_REQ => {
                    dev_dbg!(self.dev, "SEP idle nap request -> Nap OK\n");
                    let _ = self.send_raw(
                        sep_make_msg(SEP_EP_CNTL, 0, SEP_CNTL_NAP_OK, 0, 0),
                        false,
                    );
                    return;
                }
                _ => {}
            }
        }

        dev_dbg!(
            self.dev,
            "cntl RX tag={:#04x} type={:#04x} param={:#04x} data={:#010x}\n",
            tag,
            typ,
            sep_msg_param(msg0),
            data
        );
    }

    fn handle_ep_rx(&self, msg0: u64) {
        let ep_id = sep_msg_ep(msg0);
        let ep = &self.eps[ep_id as usize];
        let mut inner = ep.inner.lock();

        let ool_len = inner.ool_out.as_ref().map_or(0, |b| b.size());
        let pkt_len = 8 + ool_len;

        let mut pkt = match KVec::with_capacity(pkt_len, GFP_KERNEL) {
            Ok(v) => v,
            Err(_) => {
                dev_err!(
                    self.dev,
                    "ep {:#04x} ({}): OOM dropping RX {:#018x}\n",
                    ep_id,
                    inner.name_str(),
                    msg0
                );
                return;
            }
        };

        let _ = pkt.extend_from_slice(&msg0.to_le_bytes(), GFP_KERNEL);
        if let Some(ool_out) = inner.ool_out.as_ref() {
            dma_barrier();
            // SAFETY: SEP completed writing to `ool_out` before raising the mailbox
            // message, and `ep.inner` serializes host access to `ool_out`.
            let slice = unsafe { ool_out.as_ref() };
            let _ = pkt.extend_from_slice(slice, GFP_KERNEL);
        }

        if let Some(rx) = inner.rx.as_ref() {
            rx.deliver(&pkt);
        } else if inner.early_rx.len() < SEP_EARLY_RX_MAX {
            let _ = inner.early_rx.push(pkt, GFP_KERNEL);
        } else {
            dev_warn!(
                self.dev,
                "ep {:#04x} ({}): early_rx full, dropping {:#018x}\n",
                ep_id,
                inner.name_str(),
                msg0
            );
        }
    }

    fn setup_boot_shmem(&self) -> Result {
        let of_node = self.dev.of_node().ok_or(EINVAL)?;
        let lpol = of_node
            .get_property::<KVec<u8>>(c_str!("local-policy-manifest"))
            .inspect_err(|_| dev_err!(self.dev, "missing local-policy-manifest DT property\n"))?;
        let ibot = of_node
            .get_property::<KVec<u8>>(c_str!("iboot-manifest"))
            .inspect_err(|_| dev_err!(self.dev, "missing iboot-manifest DT property\n"))?;

        if lpol.is_empty() || ibot.is_empty() {
            return Err(EINVAL);
        }

        let lpol_off = SEP_PAGE_16K + SEP_PANIC_SLOT_SIZE;
        let lpol_slot = align_up(lpol.len() + 4, SEP_PAGE_16K);
        let ibot_off = lpol_off + lpol_slot;
        let ibot_slot = align_up(ibot.len() + 4, SEP_PAGE_16K);
        let total = ibot_off + ibot_slot;

        if (total >> 12) > 0xffff {
            return Err(E2BIG);
        }

        // SAFETY: `self.dev` is bound to `SepDriver` for the entire lifetime of `SepState`.
        let bound_dev = unsafe { self.dev.as_bound() };
        let shmem = Coherent::<u8>::zeroed_slice(bound_dev, total, GFP_KERNEL)?;
        let dma = shmem.dma_address();
        if (dma & (SEP_PAGE_4K as u64 - 1)) != 0 || (dma >> 44) != 0 {
            dev_err!(self.dev, "invalid Boot SHMEM IOVA {:#x}\n", dma);
            return Err(ERANGE);
        }

        {
            // SAFETY: Buffer was just allocated and has not yet been handed to the SEP.
            let base = unsafe { shmem.as_mut() };

            // CINP: panic log buffer initialized with u32(1)
            base[SEP_PAGE_16K..SEP_PAGE_16K + 4].copy_from_slice(&1u32.to_le_bytes());

            // OPLA: local policy IM4M
            base[lpol_off..lpol_off + 4].copy_from_slice(&(lpol.len() as u32).to_le_bytes());
            base[lpol_off + 4..lpol_off + 4 + lpol.len()].copy_from_slice(&lpol);

            // IPIS: iBoot IM4M
            base[ibot_off..ibot_off + 4].copy_from_slice(&(ibot.len() as u32).to_le_bytes());
            base[ibot_off + 4..ibot_off + 4 + ibot.len()].copy_from_slice(&ibot);

            // Directory page at +0x0000: CINP, OPLA, IPIS, terminated by 'llun'
            let write_dir = |buf: &mut [u8], idx: usize, tag: &[u8; 4], size: u32, off: u32| {
                let p = idx * 16;
                buf[p..p + 4].copy_from_slice(tag);
                buf[p + 4..p + 8].copy_from_slice(&size.to_le_bytes());
                buf[p + 8..p + 12].copy_from_slice(&off.to_le_bytes());
                buf[p + 12..p + 16].copy_from_slice(&0u32.to_le_bytes());
            };
            write_dir(base, 0, b"CINP", SEP_PANIC_SLOT_SIZE as u32, SEP_PAGE_16K as u32);
            write_dir(base, 1, b"OPLA", lpol_slot as u32, lpol_off as u32);
            write_dir(base, 2, b"IPIS", ibot_slot as u32, ibot_off as u32);
            write_dir(base, 3, b"llun", 0, 0);
        }

        dma_barrier();
        *self.shmem.lock() = Some(shmem);

        dev_info!(
            self.dev,
            "sending Boot SHMEM {:#x} (size={:#x}, lpol={}B, ibot={}B)\n",
            dma,
            total,
            lpol.len(),
            ibot.len()
        );

        let msg0 = (SEP_EP_SHMEM as u64)
            | (((total >> 12) as u64) << 16)
            | ((dma >> 12) << 32);
        self.send_raw(msg0, false)
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn prepare(&self) -> Result {
        // Gate child `device_add()` before `dpm_prepare()` marks the parent SEP
        // device `is_prepared = true`, serializing with any in-flight
        // `register_eptdev()` on `rx_queue` via `self.chrdev`.
        let _chrdev_guard = self.chrdev.lock();
        self.suspending.store(true, Ordering::Release);
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn complete(&self) {
        {
            let _chrdev_guard = self.chrdev.lock();
            self.suspending.store(false, Ordering::Release);
        }
        self.flush_pending_epts();
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn suspend_s2idle(&self) -> Result {
        // Under s2idle the SoC does not power-collapse and SEP stays powered
        // with its TZ0 RAM and mailbox state intact (sending cntl Sleep 0x0c
        // param=2 halts SEP OS for SoC power-off). Synchronize with any
        // in-flight cntl RPC and leave SEP running; SEP manages idle nap
        // autonomously via 0x11/0x12.
        let _rpc_guard = self.cntl_rpc_lock.lock();
        self.suspend_mode.store(SEP_SUSP_S2IDLE, Ordering::Release);
        dev_dbg!(self.dev, "SEP retained for s2idle\n");
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn suspend_deep(&self) -> Result {
        // Request SEP OS to halt cleanly for SoC power collapse (cntl
        // Sleep 0x0c, param=2) and clear I2A FIFO ENABLE so SEP autonomously
        // power-gates PS_SEP while retaining its TZ0 RAM image.
        self.cntl_rpc_timeout(
            SEP_CNTL_SLEEP,
            SEP_CNTL_SLEEP_DEEP,
            0,
            SEP_CNTL_SLEEP_TIMEOUT_MS,
        )?;
        {
            let guard = self.mbox.lock();
            if let Some(mbox) = guard.as_ref() {
                mbox.stop_retained();
            }
        }
        self.suspend_mode.store(SEP_SUSP_DEEP, Ordering::Release);
        // Allow SEP hardware sequencer to complete its autonomous power-gate
        // before PSCI/A2M teardown checks PS_SEP.
        fsleep(Delta::from_millis(50));
        dev_info!(self.dev, "SEP suspended (deep)\n");
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn flush_pending_epts(&self) {
        let pending: KVec<(u8, [u8; 4], usize)> = {
            let mut guard = self.pending_epts.lock();
            core::mem::take(&mut *guard)
        };
        for (ep_id, name_bytes, name_len) in pending {
            self.register_eptdev(ep_id, name_bytes, name_len);
        }
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn resume_s2idle(&self) -> Result {
        self.cntl_rpc(SEP_CNTL_NOP, 0, 0)?;
        dev_info!(self.dev, "SEP resumed (s2idle)\n");
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn wait_active(&self, prev_seq: u32, timeout_ms: u32) -> Result {
        let mut wait = self.cntl_wait.lock();
        let mut rem = msecs_to_jiffies(timeout_ms);
        while wait.active_seq == prev_seq {
            match self.cntl_cv.wait_interruptible_timeout(&mut wait, rem) {
                CondVarTimeoutResult::Woken { jiffies } => {
                    rem = jiffies;
                    if rem == 0 && wait.active_seq == prev_seq {
                        return Err(ETIMEDOUT);
                    }
                }
                CondVarTimeoutResult::Timeout => return Err(ETIMEDOUT),
                CondVarTimeoutResult::Signal { .. } => return Err(ERESTARTSYS),
            }
        }
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn resume_deep(&self) -> Result {
        let prev_active = self.cntl_wait.lock().active_seq;
        {
            let guard = self.mbox.lock();
            if let Some(mbox) = guard.as_ref() {
                mbox.start_retained()?;
            }
        }

        // Clearing DEV_DISABLE and raising PS_SEP on M2A wake restores SEP power,
        // and sending a host Wake doorbell (cntl 0x0d, tag=0) wakes SEP from
        // retained TZ0 RAM. Wait for SEP_CNTL_ACTIVE (~2-3 ms) before probing
        // bidirectional liveness via cntl NOP.
        self.send_raw(sep_make_msg(SEP_EP_CNTL, 0, SEP_CNTL_ACTIVE, 0, 0), false)?;
        self.wait_active(prev_active, SEP_CNTL_TIMEOUT_MS)?;

        self.cntl_rpc(SEP_CNTL_NOP, 0, 0)?;
        dev_info!(self.dev, "SEP resumed (deep)\n");
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn resume(&self) -> Result {
        let mode = self.suspend_mode.swap(SEP_SUSP_NONE, Ordering::AcqRel);
        match mode {
            SEP_SUSP_S2IDLE => self.resume_s2idle(),
            SEP_SUSP_DEEP => self.resume_deep(),
            _ => Ok(()),
        }
    }
}

struct SepEndpoint {
    sep: Arc<SepState>,
    ep: Arc<EpState>,
}

impl EndpointOps for SepEndpoint {
    type Context = SepState;

    fn create(ctx: &Arc<SepState>, src: u32, _dst: u32, rx: RxSender) -> Result<Arc<Self>> {
        if src as usize >= SEP_EP_MAX {
            return Err(EINVAL);
        }
        let ep = ctx.eps[src as usize].clone();

        // Lazily provision OOL DMA buffers on first open (outside `ep.inner` lock).
        ctx.provision_ool(&ep)?;

        let mut inner = ep.inner.lock();
        if inner.rx.is_some() {
            return Err(EBUSY);
        }

        // Flush any packets received before userspace opened this endpoint (e.g. xarm 0x0e).
        for pkt in inner.early_rx.drain(..) {
            rx.deliver(&pkt);
        }
        inner.rx = Some(rx);
        drop(inner);

        Arc::new(
            Self {
                sep: ctx.clone(),
                ep,
            },
            GFP_KERNEL,
        )
        .map_err(|_| ENOMEM)
    }

    fn send(&self, data: &[u8], atomic: bool) -> Result {
        if data.len() < 8 {
            return Err(EINVAL);
        }

        let msg0 = u64::from_le_bytes([
            data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
        ]);

        // Prevent cross-endpoint spoofing: msg0's EP byte must match this fd.
        if sep_msg_ep(msg0) != self.ep.id {
            return Err(EINVAL);
        }

        let payload = &data[8..];
        let mut inner = if atomic {
            self.ep.inner.try_lock().ok_or(EAGAIN)?
        } else {
            self.ep.inner.lock()
        };

        let in_cap = inner.ool_in.as_ref().map_or(0, |b| b.size());
        if payload.len() > in_cap {
            return Err(EMSGSIZE);
        }

        if !payload.is_empty() {
            let ool_in = inner.ool_in.as_mut().ok_or(EMSGSIZE)?;
            // SAFETY: `ep.inner` serializes host writes to `ool_in`, and SEP only
            // reads `ool_in` after receiving the mailbox message below.
            let dst = unsafe { ool_in.as_mut() };
            dst[..payload.len()].copy_from_slice(payload);
            dma_barrier();
        }

        self.sep.send_raw(msg0, atomic)
    }

    fn mtu(&self) -> Result<usize> {
        let inner = self.ep.inner.lock();
        Ok(8 + inner.ool_in.as_ref().map_or(0, |b| b.size()))
    }
}

impl Drop for SepEndpoint {
    fn drop(&mut self) {
        self.ep.inner.lock().rx = None;
    }
}

struct SepDriver {
    // Field drop order is critical and guaranteed by Rust:
    // 1. `rx_queue` is drained AFTER `mbox` is stopped in `Drop::drop` below.
    // 2. `chrdev` and DMA buffers in `sep` drop last.
    rx_queue: Option<OwnedQueue>,
    sep: Arc<SepState>,
}

impl Drop for SepDriver {
    fn drop(&mut self) {
        // 1. Stop mailbox IRQ first so no further `recv_message()` callbacks can run.
        *self.sep.mbox.lock() = None;
        // 2. Destroy ordered workqueue (drains any in-flight `rx_work` synchronously).
        self.rx_queue = None;
        // 3. Tear down all `/dev/rpmsg*` character devices before releasing DMA buffers.
        *self.sep.chrdev.lock() = None;
    }
}

kernel::of_device_table!(
    OF_TABLE,
    <SepDriver as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c_str!("apple,sep")), ())]
);

impl platform::Driver for SepDriver {
    type IdInfo = ();
    type Data<'bound> = SepDriver;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&OF_TABLE);
    #[cfg(CONFIG_PM_SLEEP)]
    const HAS_PM: bool = true;

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        Self::probe_inner(pdev)
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn prepare<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        this: Pin<&Self::Data<'bound>>,
    ) -> Result {
        this.sep.prepare()
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn complete<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        this: Pin<&Self::Data<'bound>>,
    ) {
        this.sep.complete();
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn suspend<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        this: Pin<&Self::Data<'bound>>,
    ) -> Result {
        if pm::DomainAttachments::is_s2idle() {
            this.sep.suspend_s2idle()
        } else {
            this.sep.suspend_deep()
        }
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn resume<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        this: Pin<&Self::Data<'bound>>,
    ) -> Result {
        this.sep.resume()
    }
}

impl SepDriver {
    fn probe_inner(pdev: &platform::Device<Core<'_>>) -> Result<Self> {
        // SAFETY: `pdev` is bound and supports 44-bit DART IOVAs (shifted right by 12 in 32-bit wire fields).
        unsafe { pdev.dma_set_mask_and_coherent(DmaMask::new::<44>())? };

        let dev: ARef<device::Device> = pdev.as_ref().into();
        let sep = SepState::new(dev.clone())?;
        let rx_queue = Queue::new_ordered()
            .build(c_str!("apple-sep"))
            .map_err(|_| ENOMEM)?;
        let queue_ptr: *const Queue = &*rx_queue;

        let chrdev = ChrdevHost::<SepEndpoint>::new(dev.clone(), sep.clone())?;
        *sep.chrdev.lock() = Some(chrdev);

        let irq_ctx = Arc::new(
            SepIrqCtx {
                sep: sep.clone(),
                rx_queue: queue_ptr,
            },
            GFP_KERNEL,
        )?;
        let mbox = Mailbox::new_byname(pdev.as_ref(), c_str!("mbox"), irq_ctx)?;
        *sep.mbox.lock() = Some(mbox);

        let drv = Self {
            rx_queue: Some(rx_queue),
            sep,
        };

        drv.sep.setup_boot_shmem()?;
        Ok(drv)
    }
}

module_platform_driver! {
    type: SepDriver,
    name: "apple_sep_rpmsg",
    authors: ["The Gravity Linux Contributors"],
    description: "Apple Secure Enclave Processor (SEP) RPMSG transport driver",
    license: "GPL",
}
