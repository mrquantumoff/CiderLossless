//! WASAPI exclusive-mode sink: event-driven, at the track's own sample rate.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{AvSetMmThreadCharacteristicsW, CreateEventW, WaitForSingleObject};

use super::{OpenError, OutputDevice, SampleFormat, Shared, Sink, SinkInfo};

/// Formats to try, best first. Every one but the last carries `src_bits` exactly.
fn candidates(src_bits: u32) -> Vec<SampleFormat> {
    let mut list = Vec::new();
    if src_bits <= 16 {
        list.push(SampleFormat::I16);
    }
    list.extend([
        SampleFormat::I32 { valid_bits: 24 },
        SampleFormat::I24,
        SampleFormat::I32 { valid_bits: 32 },
        SampleFormat::F32,
    ]);
    if src_bits > 16 {
        list.push(SampleFormat::I16);
    }
    list
}

fn wave_format(fmt: SampleFormat, rate: u32, channels: u32) -> WAVEFORMATEXTENSIBLE {
    let container = (fmt.bytes() * 8) as u16;
    let block_align = (fmt.bytes() as u32 * channels) as u16;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels as u16,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: container,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: fmt.precision().min(container as u32) as u16 },
        dwChannelMask: if channels == 1 { 0x4 } else { 0x3 },
        SubFormat: if matches!(fmt, SampleFormat::F32) {
            KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else {
            KSDATAFORMAT_SUBTYPE_PCM
        },
    }
}

struct ComGuard;

impl ComGuard {
    fn init() -> Self {
        // S_FALSE (already initialised) is fine; we still balance it with CoUninitialize.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        ComGuard
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn device_id(dev: &IMMDevice) -> String {
    unsafe {
        match dev.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

fn friendly_name(dev: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = dev.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(value) = store.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        let name = value.Anonymous.Anonymous.Anonymous.pwszVal;
        let s = if name.is_null() { String::new() } else { name.to_string().unwrap_or_default() };
        let mut value = value;
        let _ = windows::Win32::System::Com::StructuredStorage::PropVariantClear(&mut value);
        s
    }
}

pub fn list_devices() -> Vec<OutputDevice> {
    let _com = ComGuard::init();
    let Ok(en) = enumerator() else { return Vec::new() };
    let default_id =
        unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }.map(|d| device_id(&d)).unwrap_or_default();
    let Ok(coll) = (unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }) else { return Vec::new() };
    let count = unsafe { coll.GetCount() }.unwrap_or(0);
    (0..count)
        .filter_map(|i| unsafe { coll.Item(i) }.ok())
        .map(|d| {
            let id = device_id(&d);
            OutputDevice { is_default: id == default_id, name: friendly_name(&d), id }
        })
        .collect()
}

/// `id` empty or `default` means the default render device.
fn find_device(en: &IMMDeviceEnumerator, id: &str) -> windows::core::Result<IMMDevice> {
    if !id.is_empty() && id != "default" {
        if let Ok(d) = unsafe { en.GetDevice(&HSTRING::from(id)) } {
            return Ok(d);
        }
        tracing::warn!(id, "Output device not found; using the default device");
    }
    unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }
}

/// 20 ms in 100 ns units: the device buffer asked for in exclusive mode.
const PREFERRED_PERIOD_HNS: i64 = 200_000;

pub struct WasapiSink {
    info: SinkInfo,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Sink for WasapiSink {
    fn info(&self) -> &SinkInfo {
        &self.info
    }
}

impl Drop for WasapiSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Opened {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: HANDLE,
    buffer_frames: u32,
    format: SampleFormat,
    device: String,
}

fn open_client(device_id: &str, rate: u32, channels: u32, src_bits: u32) -> Result<Opened, OpenError> {
    let failed = |what: &str, e: windows::core::Error| OpenError::Failed(format!("WASAPI {what}: {e}"));
    let en = enumerator().map_err(|e| failed("device enumerator", e))?;
    let dev = find_device(&en, device_id).map_err(|e| failed("device", e))?;
    let name = friendly_name(&dev);
    let activate = || unsafe { dev.Activate::<IAudioClient>(CLSCTX_ALL, None) };
    let client = activate().map_err(|e| failed("activate", e))?;

    let mut format = None;
    for f in candidates(src_bits) {
        let wfx = wave_format(f, rate, channels);
        let hr = unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &wfx.Format, None) };
        if hr == AUDCLNT_E_DEVICE_IN_USE {
            return Err(OpenError::Busy(name));
        }
        if hr.is_ok() {
            format = Some(f);
            break;
        }
    }
    let format = format.ok_or_else(|| {
        OpenError::Unsupported(format!("{name} can't play {} kHz in exclusive mode", rate as f64 / 1000.0))
    })?;
    let wfx = wave_format(format, rate, channels);

    let mut period = 0i64;
    unsafe { client.GetDevicePeriod(Some(&mut period), None) }.map_err(|e| failed("device period", e))?;
    drop(client);
    // A failed Initialize leaves the client unusable, so each attempt activates a fresh one.
    let init = |period: i64| -> windows::core::Result<IAudioClient> {
        let initialize = |client: &IAudioClient, period: i64| unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                period,
                period,
                &wfx.Format,
                None,
            )
        };
        let client = activate()?;
        match initialize(&client, period) {
            Ok(()) => Ok(client),
            Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                // The driver wants a period that is a whole number of its buffer frames; the failed
                // client reports that buffer size.
                let frames = unsafe { client.GetBufferSize() }?;
                let client = activate()?;
                initialize(&client, (10_000_000.0 * frames as f64 / rate as f64).round() as i64)?;
                Ok(client)
            }
            Err(e) => Err(e),
        }
    };
    // The driver's default period (often 3–10 ms) leaves no slack: one late wake-up of the
    // render thread is a click. 20 ms rides out scheduling hiccups; volume and pause react a
    // little later, which music playback doesn't notice. Drivers that refuse it get their default.
    let preferred = period.max(PREFERRED_PERIOD_HNS);
    let busy = |e: &windows::core::Error| e.code() == AUDCLNT_E_DEVICE_IN_USE;
    let client = match init(preferred) {
        Ok(c) => c,
        Err(e) if busy(&e) => return Err(OpenError::Busy(name)),
        Err(e) if preferred != period => {
            tracing::info!(error = %e, "Device refused a 20 ms buffer; using its default period");
            match init(period) {
                Ok(c) => c,
                Err(e) if busy(&e) => return Err(OpenError::Busy(name)),
                Err(e) => return Err(failed("initialize", e)),
            }
        }
        Err(e) => return Err(failed("initialize", e)),
    };

    let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.map_err(|e| failed("event", e))?;
    unsafe { client.SetEventHandle(event) }.map_err(|e| failed("event handle", e))?;
    let buffer_frames = unsafe { client.GetBufferSize() }.map_err(|e| failed("buffer size", e))?;
    let render: IAudioRenderClient = unsafe { client.GetService() }.map_err(|e| failed("render client", e))?;
    Ok(Opened { client, render, event, buffer_frames, format, device: name })
}

pub fn open(
    device_id: &str,
    rate: u32,
    channels: u32,
    src_bits: u32,
    shared: Arc<Shared>,
) -> Result<WasapiSink, OpenError> {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Result<SinkInfo, OpenError>>();
    let device_id = device_id.to_string();
    let thread = {
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("wasapi-render".into())
            .spawn(move || {
                let _com = ComGuard::init();
                let opened = match open_client(&device_id, rate, channels, src_bits) {
                    Ok(o) => o,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                let _ =
                    tx.send(Ok(SinkInfo { device: opened.device.clone(), format: opened.format, sample_rate: rate }));
                if let Err(e) = render_loop(&opened, &shared, &stop) {
                    tracing::error!(error = %e, "WASAPI render stopped");
                    shared.fail_device(format!("Output device stopped: {e}"));
                }
                unsafe {
                    let _ = opened.client.Stop();
                    let _ = CloseHandle(opened.event);
                }
            })
            .map_err(|e| OpenError::Failed(e.to_string()))?
    };
    match rx.recv() {
        Ok(Ok(info)) => Ok(WasapiSink { info, stop, thread: Some(thread) }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(OpenError::Failed("WASAPI render thread exited".into()))
        }
    }
}

fn render_loop(o: &Opened, shared: &Shared, stop: &AtomicBool) -> windows::core::Result<()> {
    let mut task_index = 0u32;
    let _ = unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Pro Audio"), &mut task_index) };
    let bytes = o.format.bytes();
    let src_bits = shared.src_bits();
    let mut samples = Vec::new();
    let mut fill = |frames: u32| -> windows::core::Result<()> {
        let data = unsafe { o.render.GetBuffer(frames) }?;
        shared.pull(frames as usize, &mut samples);
        let gain = shared.gain();
        let out = unsafe { std::slice::from_raw_parts_mut(data, samples.len() * bytes) };
        for (s, chunk) in samples.iter().zip(out.chunks_exact_mut(bytes)) {
            o.format.encode(*s, src_bits, gain, chunk);
        }
        unsafe { o.render.ReleaseBuffer(frames, 0) }
    };
    fill(o.buffer_frames)?;
    unsafe { o.client.Start() }?;
    while !stop.load(Ordering::SeqCst) {
        if unsafe { WaitForSingleObject(o.event, 2000) } != WAIT_OBJECT_0 {
            return Err(windows::core::Error::new(
                windows::core::HRESULT(0x8000_4005u32 as i32),
                "device stopped responding",
            ));
        }
        fill(o.buffer_frames)?;
    }
    Ok(())
}
