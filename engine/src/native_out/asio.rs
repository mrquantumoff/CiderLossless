//! ASIO sink. Drivers are COM objects listed under `HKLM\SOFTWARE\ASIO`; this talks to their
//! `IASIO` vtable directly, so the Steinberg SDK isn't needed to build. On x64 the driver's
//! `thiscall` methods use the ordinary Windows calling convention.

use std::ffi::{c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::core::{GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Com::{CLSIDFromString, CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ,
};

use super::{OpenError, OutputDevice, SampleFormat, Shared, Sink, SinkInfo};

const ASE_OK: i32 = 0;
const ASE_SUCCESS: i32 = 0x3f48_47a0;

const SELECTOR_SUPPORTED: i32 = 1;
const ENGINE_VERSION: i32 = 2;
const RESET_REQUEST: i32 = 3;
const RESYNC_REQUEST: i32 = 5;
const LATENCIES_CHANGED: i32 = 6;

#[repr(C)]
struct IAsio {
    vtbl: *const IAsioVtbl,
}

type This = *mut IAsio;

#[repr(C)]
#[allow(dead_code)]
struct IAsioVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(This) -> u32,
    init: unsafe extern "system" fn(This, *mut c_void) -> i32,
    get_driver_name: unsafe extern "system" fn(This, *mut c_char),
    get_driver_version: unsafe extern "system" fn(This) -> i32,
    get_error_message: unsafe extern "system" fn(This, *mut c_char),
    start: unsafe extern "system" fn(This) -> i32,
    stop: unsafe extern "system" fn(This) -> i32,
    get_channels: unsafe extern "system" fn(This, *mut i32, *mut i32) -> i32,
    get_latencies: unsafe extern "system" fn(This, *mut i32, *mut i32) -> i32,
    get_buffer_size: unsafe extern "system" fn(This, *mut i32, *mut i32, *mut i32, *mut i32) -> i32,
    can_sample_rate: unsafe extern "system" fn(This, f64) -> i32,
    get_sample_rate: unsafe extern "system" fn(This, *mut f64) -> i32,
    set_sample_rate: unsafe extern "system" fn(This, f64) -> i32,
    get_clock_sources: unsafe extern "system" fn(This, *mut c_void, *mut i32) -> i32,
    set_clock_source: unsafe extern "system" fn(This, i32) -> i32,
    get_sample_position: unsafe extern "system" fn(This, *mut c_void, *mut c_void) -> i32,
    get_channel_info: unsafe extern "system" fn(This, *mut ChannelInfo) -> i32,
    create_buffers: unsafe extern "system" fn(This, *mut BufferInfo, i32, i32, *const Callbacks) -> i32,
    dispose_buffers: unsafe extern "system" fn(This) -> i32,
    control_panel: unsafe extern "system" fn(This) -> i32,
    future: unsafe extern "system" fn(This, i32, *mut c_void) -> i32,
    output_ready: unsafe extern "system" fn(This) -> i32,
}

#[repr(C)]
struct ChannelInfo {
    channel: i32,
    is_input: i32,
    is_active: i32,
    channel_group: i32,
    sample_type: i32,
    name: [c_char; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BufferInfo {
    is_input: i32,
    channel_num: i32,
    buffers: [*mut c_void; 2],
}

#[repr(C)]
struct Callbacks {
    buffer_switch: extern "C" fn(i32, i32),
    sample_rate_did_change: extern "C" fn(f64),
    asio_message: extern "C" fn(i32, i32, *mut c_void, *mut f64) -> i32,
    buffer_switch_time_info: extern "C" fn(*mut c_void, i32, i32) -> *mut c_void,
}

#[link(name = "ole32")]
extern "system" {
    fn CoCreateInstance(
        clsid: *const GUID,
        outer: *mut c_void,
        ctx: u32,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT;
}

const CLSCTX_INPROC_SERVER: u32 = 1;

fn sample_format(asio_type: i32) -> Option<SampleFormat> {
    Some(match asio_type {
        16 => SampleFormat::I16,
        17 => SampleFormat::I24,
        18 => SampleFormat::I32 { valid_bits: 32 },
        19 => SampleFormat::F32,
        20 => SampleFormat::F64,
        24 => SampleFormat::I32Lsb { valid_bits: 16 },
        25 => SampleFormat::I32Lsb { valid_bits: 18 },
        26 => SampleFormat::I32Lsb { valid_bits: 20 },
        27 => SampleFormat::I32Lsb { valid_bits: 24 },
        _ => return None,
    })
}

const ASIO_KEY: windows::core::PCWSTR = windows::core::w!("SOFTWARE\\ASIO");

pub fn list_drivers() -> Vec<OutputDevice> {
    let mut out = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, ASIO_KEY, None, KEY_READ, &mut key) != ERROR_SUCCESS {
            return out;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(key, i, Some(windows::core::PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None)
                != ERROR_SUCCESS
            {
                break;
            }
            let name = String::from_utf16_lossy(&name[..len as usize]);
            out.push(OutputDevice { id: name.clone(), is_default: false, name });
        }
        let _ = RegCloseKey(key);
    }
    if let Some(first) = out.first_mut() {
        first.is_default = true;
    }
    out
}

fn driver_clsid(name: &str) -> Option<GUID> {
    let sub = HSTRING::from(format!("SOFTWARE\\ASIO\\{name}"));
    let mut buf = [0u16; 64];
    let mut len = (buf.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &sub,
            windows::core::w!("CLSID"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut len),
        )
    };
    if ok != ERROR_SUCCESS {
        return None;
    }
    unsafe { CLSIDFromString(PCWSTR(buf.as_ptr())) }.ok()
}

/// What the driver's callbacks need. ASIO callbacks carry no context pointer, and a process can
/// only drive one ASIO driver at a time, so the active one is published through `ACTIVE`.
struct Ctx {
    driver: This,
    shared: Arc<Shared>,
    buffers: Vec<BufferInfo>,
    buffer_frames: usize,
    format: SampleFormat,
    scratch: std::cell::UnsafeCell<Vec<i32>>,
    output_ready: bool,
}

static ACTIVE: AtomicPtr<Ctx> = AtomicPtr::new(ptr::null_mut());

extern "C" fn buffer_switch(index: i32, _direct: i32) {
    let ctx = ACTIVE.load(Ordering::Acquire);
    if ctx.is_null() {
        return;
    }
    // The driver calls back on one thread at a time; `scratch` is only touched here.
    let ctx = unsafe { &*ctx };
    let scratch = unsafe { &mut *ctx.scratch.get() };
    let channels = ctx.shared.channels();
    ctx.shared.pull(ctx.buffer_frames, scratch);
    let gain = ctx.shared.gain();
    let src_bits = ctx.shared.src_bits();
    let bytes = ctx.format.bytes();
    for (ch, info) in ctx.buffers.iter().enumerate() {
        let out = unsafe {
            std::slice::from_raw_parts_mut(info.buffers[index as usize & 1] as *mut u8, ctx.buffer_frames * bytes)
        };
        for (frame, chunk) in out.chunks_exact_mut(bytes).enumerate() {
            ctx.format.encode(scratch[frame * channels + ch], src_bits, gain, chunk);
        }
    }
    if ctx.output_ready {
        unsafe { ((*(*ctx.driver).vtbl).output_ready)(ctx.driver) };
    }
}

extern "C" fn sample_rate_did_change(_rate: f64) {}

extern "C" fn asio_message(selector: i32, value: i32, _msg: *mut c_void, _opt: *mut f64) -> i32 {
    match selector {
        SELECTOR_SUPPORTED => {
            matches!(value, ENGINE_VERSION | RESET_REQUEST | RESYNC_REQUEST | LATENCIES_CHANGED) as i32
        }
        ENGINE_VERSION => 2,
        RESET_REQUEST => {
            let ctx = ACTIVE.load(Ordering::Acquire);
            if !ctx.is_null() {
                unsafe { &*ctx }.shared.fail_device("The ASIO driver asked to be reset; play the track again".into());
            }
            1
        }
        RESYNC_REQUEST | LATENCIES_CHANGED => 1,
        _ => 0,
    }
}

extern "C" fn buffer_switch_time_info(params: *mut c_void, index: i32, direct: i32) -> *mut c_void {
    buffer_switch(index, direct);
    params
}

static CALLBACKS: Callbacks =
    Callbacks { buffer_switch, sample_rate_did_change, asio_message, buffer_switch_time_info };

pub struct AsioSink {
    info: SinkInfo,
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Sink for AsioSink {
    fn info(&self) -> &SinkInfo {
        &self.info
    }
}

impl Drop for AsioSink {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Driver(This);

impl Driver {
    fn vt(&self) -> &IAsioVtbl {
        unsafe { &*(*self.0).vtbl }
    }

    fn error_message(&self) -> String {
        let mut buf = [0 as c_char; 128];
        unsafe { (self.vt().get_error_message)(self.0, buf.as_mut_ptr()) };
        let bytes: Vec<u8> = buf.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        unsafe { (self.vt().release)(self.0) };
    }
}

static IN_USE: AtomicBool = AtomicBool::new(false);

fn start_driver(name: &str, rate: u32, channels: u32, shared: Arc<Shared>) -> Result<(Driver, Box<Ctx>), OpenError> {
    let clsid =
        driver_clsid(name).ok_or_else(|| OpenError::Failed(format!("ASIO driver \"{name}\" is not registered")))?;
    let mut raw: *mut c_void = ptr::null_mut();
    // ASIO drivers expect their own CLSID as the interface ID.
    let hr = unsafe { CoCreateInstance(&clsid, ptr::null_mut(), CLSCTX_INPROC_SERVER, &clsid, &mut raw) };
    if hr.is_err() || raw.is_null() {
        return Err(OpenError::Failed(format!("Could not load ASIO driver \"{name}\" ({hr:?})")));
    }
    let driver = Driver(raw as This);
    let vt = driver.vt();
    let this = driver.0;
    if unsafe { (vt.init)(this, ptr::null_mut()) } == 0 {
        return Err(OpenError::Failed(format!("ASIO driver \"{name}\" failed to start: {}", driver.error_message())));
    }

    if unsafe { (vt.can_sample_rate)(this, rate as f64) } != ASE_OK {
        return Err(OpenError::Unsupported(format!("{name} can't play {} kHz", rate as f64 / 1000.0)));
    }
    if unsafe { (vt.set_sample_rate)(this, rate as f64) } != ASE_OK {
        return Err(OpenError::Unsupported(format!("{name} refused {} kHz", rate as f64 / 1000.0)));
    }

    let (mut ins, mut outs) = (0i32, 0i32);
    unsafe { (vt.get_channels)(this, &mut ins, &mut outs) };
    if outs < channels as i32 {
        return Err(OpenError::Unsupported(format!("{name} has {outs} output channels")));
    }
    let mut info =
        ChannelInfo { channel: 0, is_input: 0, is_active: 0, channel_group: 0, sample_type: -1, name: [0; 32] };
    unsafe { (vt.get_channel_info)(this, &mut info) };
    let format = sample_format(info.sample_type).ok_or_else(|| {
        OpenError::Unsupported(format!("{name} uses unsupported ASIO sample type {}", info.sample_type))
    })?;

    let (mut min, mut max, mut pref, mut gran) = (0i32, 0i32, 0i32, 0i32);
    unsafe { (vt.get_buffer_size)(this, &mut min, &mut max, &mut pref, &mut gran) };
    let frames = if pref > 0 { pref } else { max.max(min).max(256) };

    let mut buffers: Vec<BufferInfo> = (0..channels as i32)
        .map(|ch| BufferInfo { is_input: 0, channel_num: ch, buffers: [ptr::null_mut(); 2] })
        .collect();
    if unsafe { (vt.create_buffers)(this, buffers.as_mut_ptr(), channels as i32, frames, &CALLBACKS) } != ASE_OK {
        return Err(OpenError::Failed(format!("{name}: could not create buffers: {}", driver.error_message())));
    }
    let output_ready = unsafe { (vt.output_ready)(this) } == ASE_OK;
    let ctx = Box::new(Ctx {
        driver: this,
        shared,
        buffers,
        buffer_frames: frames as usize,
        format,
        scratch: std::cell::UnsafeCell::new(Vec::with_capacity(frames as usize * channels as usize)),
        output_ready,
    });
    ACTIVE.store(&*ctx as *const Ctx as *mut Ctx, Ordering::Release);
    let started = unsafe { (vt.start)(this) };
    if started != ASE_OK && started != ASE_SUCCESS {
        ACTIVE.store(ptr::null_mut(), Ordering::Release);
        unsafe { (vt.dispose_buffers)(this) };
        return Err(OpenError::Failed(format!("{name} did not start: {}", driver.error_message())));
    }
    Ok((driver, ctx))
}

/// `name` empty picks the first installed driver.
pub fn open(name: &str, rate: u32, channels: u32, shared: Arc<Shared>) -> Result<AsioSink, OpenError> {
    let name = if name.is_empty() {
        list_drivers()
            .into_iter()
            .next()
            .map(|d| d.id)
            .ok_or_else(|| OpenError::Failed("No ASIO drivers are installed".into()))?
    } else {
        name.to_string()
    };
    if IN_USE.swap(true, Ordering::SeqCst) {
        return Err(OpenError::Busy("The ASIO driver".into()));
    }
    let (tx, rx) = mpsc::channel::<Result<SinkInfo, OpenError>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("asio-host".into())
        .spawn(move || {
            // Drivers are apartment-threaded: create, drive and release them on this one thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            match start_driver(&name, rate, channels, shared) {
                Ok((driver, ctx)) => {
                    let _ = tx.send(Ok(SinkInfo { device: name.clone(), format: ctx.format, sample_rate: rate }));
                    let _ = stop_rx.recv();
                    unsafe {
                        (driver.vt().stop)(driver.0);
                        ACTIVE.store(ptr::null_mut(), Ordering::Release);
                        (driver.vt().dispose_buffers)(driver.0);
                    }
                    drop(ctx);
                    drop(driver);
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            }
            unsafe { CoUninitialize() };
            IN_USE.store(false, Ordering::SeqCst);
        })
        .map_err(|e| {
            IN_USE.store(false, Ordering::SeqCst);
            OpenError::Failed(e.to_string())
        })?;
    match rx.recv() {
        Ok(Ok(info)) => Ok(AsioSink { info, stop: stop_tx, thread: Some(thread) }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(OpenError::Failed("ASIO host thread exited".into()))
        }
    }
}
