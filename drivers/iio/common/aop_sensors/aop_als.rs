// SPDX-License-Identifier: GPL-2.0-only OR MIT

//! Apple AOP ambient light sensor driver
//!
//! Copyright (C) The Asahi Linux Contributors

use kernel::{
    bindings, c_str,
    device::Core,
    firmware::Firmware,
    iio::common::aop_sensors::{AopSensorData, IIORegistration, MessageProcessor},
    module_platform_driver, of, platform,
    prelude::*,
    soc::apple::aop::{EPICService, AOP},
    sync::Arc,
    types::ForeignOwnable,
};

const EPIC_SUBTYPE_GET_AOP_PROPERTY: u16 = 0xa;
const EPIC_SUBTYPE_SET_ALS_PROPERTY: u16 = 0x4;
const LUX_OFFSET_CT817: usize = 0x1c;
const LUX_OFFSET_CT720: usize = 0x1d;
const LUX_OFFSET_VD6286: usize = 0x28;

const SECOND_HOST_EP_ALS: u8 = 0x21;
const ALS_EX_RPC_READY: [u8; 8] = [0x5e, 0xe3, 0xe5, 0x9c, 0x0f, 0xad, 0x49, 0x0d];
const ALS_EX_RPC_INFO: [u8; 8] = [0xab, 0xc2, 0xa0, 0x43, 0x9f, 0xe5, 0x37, 0xc2];
const ALS_EX_RPC_SET_CAL: [u8; 8] = [0x31, 0x2e, 0x15, 0x65, 0xd6, 0xb8, 0x46, 0x07];

const CT817_CAL_FLOAT_BYTES: usize = 56;
const LSCI_MIN_LEN: usize = 0x46;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AlsSensorType {
    Vd6286,
    Ct720,
    Ct817,
}

impl AlsSensorType {
    fn lux_offset(self) -> usize {
        match self {
            Self::Vd6286 => LUX_OFFSET_VD6286,
            Self::Ct720 => LUX_OFFSET_CT720,
            Self::Ct817 => LUX_OFFSET_CT817,
        }
    }
}

fn detect_sensor(
    aop: &dyn AOP,
    dev: &platform::Device,
    svc: &EPICService,
) -> Result<AlsSensorType> {
    let name = get_aop_property(aop, svc, 0xf, 16)?.1;
    match name.as_slice() {
        b"Redbird\0" => Ok(AlsSensorType::Vd6286),
        b"FireFish2\0" => Ok(AlsSensorType::Ct720),
        b"CT817\0" => Ok(AlsSensorType::Ct817),
        _ => {
            dev_warn!(
                dev.as_ref(),
                "Unknown sensor type {:?}",
                core::str::from_utf8(&name)
            );
            Err(EIO)
        }
    }
}

/// Convert `num / den` to IEEE-754 single-precision bit pattern (round-to-nearest-even)
/// using pure integer arithmetic so no FP/NEON instructions are emitted.
fn u32_div_to_f32_bits(num: u32, den: u32) -> u32 {
    if num == 0 || den == 0 {
        return 0;
    }
    let n_bits = 32 - num.leading_zeros() as i32;
    let d_bits = 32 - den.leading_zeros() as i32;
    let mut e = n_bits - d_bits;
    if e >= 0 {
        if (num as u64) < ((den as u64) << e) {
            e -= 1;
        }
    } else if ((num as u64) << (-e)) < (den as u64) {
        e -= 1;
    }
    let shift = 23 - e;
    let (n, d): (u128, u128) = if shift >= 0 {
        ((num as u128) << shift, den as u128)
    } else {
        (num as u128, (den as u128) << (-shift))
    };
    let mut q = n / d;
    let r = n % d;
    let twice_r = r << 1;
    if twice_r > d || (twice_r == d && (q & 1) != 0) {
        q += 1;
        if q == (1 << 24) {
            q >>= 1;
            e += 1;
        }
    }
    let exp_biased = (e + 127) as u32;
    (exp_biased << 23) | ((q as u32) & 0x7fffff)
}

/// Convert a J700 `/exbright/LSCI` (format v5, type 4) calibration record into
/// the 14-float (56-byte) calibration vector expected by CT817 AOP firmware.
fn lsci_to_ct817_cal(lsci: &[u8]) -> Result<[u8; CT817_CAL_FLOAT_BYTES]> {
    if lsci.len() < LSCI_MIN_LEN || lsci[0] != 5 || lsci[1] != 4 {
        return Err(EINVAL);
    }
    let mut out = [0u8; CT817_CAL_FLOAT_BYTES];
    let mut floats = [0u32; 14];
    for i in 0..5 {
        let off = 0x1c + i * 4;
        let v = u32::from_le_bytes(lsci[off..off + 4].try_into().unwrap());
        floats[i] = u32_div_to_f32_bits(v, 65535);
    }
    let one_f32 = 0x3f80_0000u32;
    floats[5] = one_f32;
    floats[6] = one_f32;
    floats[10] = one_f32;
    for i in 0..3 {
        let off_ch0 = 0x3a + i * 4;
        let off_ch1 = 0x3c + i * 4;
        let g0 = u16::from_le_bytes(lsci[off_ch0..off_ch0 + 2].try_into().unwrap()) as u32;
        let g1 = u16::from_le_bytes(lsci[off_ch1..off_ch1 + 2].try_into().unwrap()) as u32;
        floats[7 + i] = u32_div_to_f32_bits(g0, 255);
        floats[11 + i] = u32_div_to_f32_bits(g1, 255);
    }
    for (i, bits) in floats.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&bits.to_le_bytes());
    }
    Ok(out)
}

fn load_ct817_cal(dev: &platform::Device) -> Result<[u8; CT817_CAL_FLOAT_BYTES]> {
    let fw = Firmware::request(c_str!("apple/aop-als-cal.bin"), dev.as_ref())?;
    let data = fw.data();
    if data.len() == CT817_CAL_FLOAT_BYTES {
        let mut out = [0u8; CT817_CAL_FLOAT_BYTES];
        out.copy_from_slice(data);
        Ok(out)
    } else {
        lsci_to_ct817_cal(data)
    }
}

fn calibrate_ct817_second_host(
    aop: &dyn AOP,
    cal: &[u8; CT817_CAL_FLOAT_BYTES],
) -> Result<()> {
    let ready = aop.second_host_call(SECOND_HOST_EP_ALS, &ALS_EX_RPC_READY, 16)?;
    if ready.is_empty() || ready[0] == 0 {
        return Err(EIO);
    }

    let info = aop.second_host_call(SECOND_HOST_EP_ALS, &ALS_EX_RPC_INFO, 32)?;
    if info.is_empty() || info[0] != 0 {
        return Err(EIO);
    }

    let mut req = [0u8; 80];
    req[0..8].copy_from_slice(&ALS_EX_RPC_SET_CAL);
    req[8..12].copy_from_slice(&(CT817_CAL_FLOAT_BYTES as u32).to_le_bytes());
    req[16..72].copy_from_slice(cal);

    let reply = aop.second_host_call(SECOND_HOST_EP_ALS, &req, 16)?;
    if reply.len() < 4 || u32::from_le_bytes(reply[0..4].try_into().unwrap()) != 0 {
        return Err(EIO);
    }
    Ok(())
}

fn enable_als(
    aop: &dyn AOP,
    dev: &platform::Device,
    svc: &EPICService,
    sensor: AlsSensorType,
) -> Result<()> {
    match sensor {
        AlsSensorType::Ct817 => {
            let cal = load_ct817_cal(dev)?;
            calibrate_ct817_second_host(aop, &cal)?;
            set_als_property(aop, svc, 0, &200000u32.to_le_bytes())?;
            Ok(())
        }
        AlsSensorType::Vd6286 | AlsSensorType::Ct720 => {
            let fw = Firmware::request(c_str!("apple/aop-als-cal.bin"), dev.as_ref())?;
            set_als_property(aop, svc, 0xb, fw.data())?;
            set_als_property(aop, svc, 0, &200000u32.to_le_bytes())?;
            Ok(())
        }
    }
}

fn get_aop_property(
    aop: &dyn AOP,
    svc: &EPICService,
    tag: u32,
    data_len: usize,
) -> Result<(u32, KVec<u8>)> {
    let mut buf = KVec::new();
    buf.resize(8, 0, GFP_KERNEL)?;
    buf[4..8].copy_from_slice(&tag.to_le_bytes());
    aop.epic_call_ret(svc, EPIC_SUBTYPE_GET_AOP_PROPERTY, &buf, data_len)
}

fn set_als_property(aop: &dyn AOP, svc: &EPICService, tag: u32, data: &[u8]) -> Result<u32> {
    let mut buf = KVec::new();
    buf.resize(data.len() + 8, 0, GFP_KERNEL)?;
    buf[8..].copy_from_slice(data);
    buf[4..8].copy_from_slice(&tag.to_le_bytes());
    aop.epic_call(svc, EPIC_SUBTYPE_SET_ALS_PROPERTY, &buf)
}

fn f32_to_u32(f: u32) -> u32 {
    if f & 0x80000000 != 0 {
        return 0;
    }
    let exp = ((f & 0x7f800000) >> 23) as i32 - 127;
    if exp < 0 {
        return 0;
    }
    if exp == 128 && f & 0x7fffff != 0 {
        return 0;
    }
    let mant = f & 0x7fffff | 0x800000;
    if exp <= 23 {
        return mant >> (23 - exp);
    }
    if exp >= 32 {
        return u32::MAX;
    }
    mant << (exp - 23)
}

struct MsgProc(usize);

impl MessageProcessor for MsgProc {
    fn process(&self, message: &[u8]) -> u32 {
        let offset = self.0;
        if message.len() < offset + 4 {
            return 0;
        }
        let raw = u32::from_le_bytes(message[offset..offset + 4].try_into().unwrap());
        f32_to_u32(raw)
    }
}

#[repr(transparent)]
struct IIOAopAlsDriver(IIORegistration<MsgProc>);

kernel::of_device_table!(
    OF_TABLE,
    <IIOAopAlsDriver as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c_str!("apple,aop-als")), ())]
);

impl platform::Driver for IIOAopAlsDriver {
    type IdInfo = ();
    type Data<'bound> = IIOAopAlsDriver;

    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&OF_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        let dev = pdev.as_ref();
        let parent = dev.parent().unwrap();
        // SAFETY: our parent is AOP, and AopDriver is repr(transparent) for Arc<dyn Aop>
        let adata_ptr = unsafe { Pin::<KBox<Arc<dyn AOP>>>::borrow(parent.get_drvdata()) };
        let adata = (&*adata_ptr).clone();
        // SAFETY: AOP sets the platform data correctly
        let service = unsafe { *((*dev.as_raw()).platform_data as *const EPICService) };
        let ty = bindings::BINDINGS_IIO_LIGHT;
        let sensor = detect_sensor(adata.as_ref(), pdev, &service)?;
        let data = AopSensorData::new(dev.into(), ty, MsgProc(sensor.lux_offset()))?;
        adata.add_fakehid_listener(service, data.clone())?;
        enable_als(adata.as_ref(), pdev, &service, sensor)?;
        let info_mask = 1 << bindings::BINDINGS_IIO_CHAN_INFO_PROCESSED;
        Ok(IIOAopAlsDriver(IIORegistration::<MsgProc>::new(
            data,
            c"aop-sensors-als",
            ty,
            info_mask,
            kernel::module::this_module::<LocalModule>(),
        )?))
    }
}

module_platform_driver! {
    type: IIOAopAlsDriver,
    name: "iio_aop_als",
    description: "AOP ambient light sensor driver",
    license: "Dual MIT/GPL",
    alias: ["platform:iio_aop_als"],
    firmware: ["apple/aop-als-cal.bin"],
}
