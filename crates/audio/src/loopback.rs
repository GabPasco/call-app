//! WASAPI process loopback (Windows 10 build 20348+ / Windows 11): capture the sound
//! one process tree plays, or everything except one process tree, without touching the
//! user's devices. The stream comes from the virtual device
//! `VAD\Process_Loopback`, so it keeps working when the default output device changes.
//!
//! Everything here runs on the caller's thread, which must be a dedicated one: it
//! joins the multithreaded COM apartment for as long as the [`LoopbackStream`] lives.

use std::mem::ManuallyDrop;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use call_proto::SAMPLE_RATE;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemAlloc, CoUninitialize, IAgileObject,
    IAgileObject_Impl,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{HRESULT, IUnknown, Interface, Ref, implement};

use crate::ShareAudioTarget;

/// Channels delivered by [`LoopbackStream::read`] (interleaved).
pub const CHANNELS: usize = 2;
/// How long activation may take before we give up.
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(5);
/// Shared-mode buffer: generous, since only the capture thread drains it.
const BUFFER_100NS: i64 = 2_000_000; // 200 ms

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// Membership in the multithreaded COM apartment for the current thread.
struct Com;

impl Com {
    fn init() -> Result<Self> {
        // SAFETY: plain COM call; success (S_OK or S_FALSE) is paired with CoUninitialize in Drop.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .context("joining the COM apartment")?;
        Ok(Com)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: pairs the successful CoInitializeEx in `init`, on the same thread.
        unsafe { CoUninitialize() };
    }
}

/// Signals when `ActivateAudioInterfaceAsync` finishes. Agile, so COM may call it from
/// any thread without marshaling.
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Completion {
    done: mpsc::SyncSender<()>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        let _ = self.done.try_send(());
        Ok(())
    }
}

impl IAgileObject_Impl for Completion_Impl {}

/// Sample layout the audio engine agreed to deliver.
#[derive(Clone, Copy)]
enum Format {
    F32,
    I16,
}

impl Format {
    fn wave(self) -> WAVEFORMATEX {
        let (tag, bits) = match self {
            Format::F32 => (WAVE_FORMAT_IEEE_FLOAT, 32u16),
            Format::I16 => (WAVE_FORMAT_PCM, 16u16),
        };
        let block = CHANNELS as u16 * bits / 8;
        WAVEFORMATEX {
            wFormatTag: tag,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: bits,
            cbSize: 0,
        }
    }

    fn bytes_per_sample(self) -> usize {
        match self {
            Format::F32 => 4,
            Format::I16 => 2,
        }
    }
}

/// A running process-loopback capture: 48 kHz stereo, interleaved f32.
pub struct LoopbackStream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
    format: Format,
    // Dropped last (fields drop in declaration order), after every COM object above.
    _com: Com,
}

impl LoopbackStream {
    pub fn open(target: ShareAudioTarget) -> Result<Self> {
        let com = Com::init()?;
        let client = activate(target)?;
        // Process loopback has no mix format to query: ask for ours and let the audio
        // engine convert. Float first; 16-bit PCM is the format Microsoft's sample uses.
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let mut format = None;
        let mut last_err = None;
        for f in [Format::F32, Format::I16] {
            let wave = f.wave();
            // SAFETY: `wave` outlives the call; the client was just activated.
            let res = unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    BUFFER_100NS,
                    0,
                    &wave,
                    None,
                )
            };
            match res {
                Ok(()) => {
                    format = Some(f);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let Some(format) = format else {
            let e = last_err.map(|e| e.to_string()).unwrap_or_default();
            bail!("initializing the loopback stream: {e}");
        };

        // SAFETY: plain Win32 calls; the event is closed in Drop.
        let event = unsafe { CreateEventW(None, false, false, None) }.context("creating event")?;
        let started = (|| -> Result<IAudioCaptureClient> {
            // SAFETY: the client is initialized with EVENTCALLBACK and the event is valid.
            unsafe { client.SetEventHandle(event) }.context("setting the event handle")?;
            // SAFETY: the client is initialized.
            let capture = unsafe { client.GetService::<IAudioCaptureClient>() }
                .context("getting the capture client")?;
            // SAFETY: the client is initialized.
            unsafe { client.Start() }.context("starting the loopback stream")?;
            Ok(capture)
        })();
        match started {
            Ok(capture) => Ok(Self {
                client,
                capture,
                event,
                format,
                _com: com,
            }),
            Err(e) => {
                // SAFETY: `event` came from CreateEventW above and is not used again.
                unsafe {
                    let _ = CloseHandle(event);
                }
                Err(e)
            }
        }
    }

    /// Wait until the engine signals new data, or `timeout`.
    pub fn wait(&self, timeout: Duration) {
        let ms = timeout.as_millis().min(u128::from(u32::MAX)) as u32;
        // SAFETY: the event handle is valid for the stream's lifetime.
        unsafe { WaitForSingleObject(self.event, ms) };
    }

    /// Append every captured frame to `out` (interleaved stereo). Returns frames read.
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<usize> {
        let bps = self.format.bytes_per_sample();
        let mut total = 0;
        loop {
            // SAFETY: the capture client belongs to the started stream.
            let next = unsafe { self.capture.GetNextPacketSize() }.context("polling capture")?;
            if next == 0 {
                return Ok(total);
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            // SAFETY: out-pointers are valid; the buffer is released below before the next call.
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
            }
            .context("reading capture buffer")?;
            let samples = frames as usize * CHANNELS;
            if data.is_null() || flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                out.resize(out.len() + samples, 0.0);
            } else {
                // SAFETY: WASAPI hands out `frames` whole frames of the negotiated format.
                let bytes = unsafe { std::slice::from_raw_parts(data, samples * bps) };
                match self.format {
                    Format::F32 => out.extend(
                        bytes
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|&b| f32::from_le_bytes(b)),
                    ),
                    Format::I16 => out.extend(
                        bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|&b| f32::from(i16::from_le_bytes(b)) / 32768.0),
                    ),
                }
            }
            // SAFETY: releases exactly the frames GetBuffer handed out.
            unsafe { self.capture.ReleaseBuffer(frames) }.context("releasing capture buffer")?;
            total += frames as usize;
        }
    }
}

impl Drop for LoopbackStream {
    fn drop(&mut self) {
        // SAFETY: the client was started in `open`; the event is not used after this.
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

/// Activate an `IAudioClient` on the process-loopback virtual device.
fn activate(target: ShareAudioTarget) -> Result<IAudioClient> {
    let (pid, mode) = match target {
        ShareAudioTarget::Process(pid) => (pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE),
        ShareAudioTarget::AllExcept(pid) => {
            (pid, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)
        }
    };
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: mode,
            },
        },
    };
    // The activation takes ownership of the VT_BLOB and frees its data with
    // CoTaskMemFree (measured: freeing it ourselves afterwards is a double free, and a
    // blob on our stack corrupts the heap). So it must come from CoTaskMemAlloc.
    let size = size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>();
    // SAFETY: plain allocation; checked for null below.
    let blob = unsafe { CoTaskMemAlloc(size) }.cast::<AUDIOCLIENT_ACTIVATION_PARAMS>();
    if blob.is_null() {
        bail!("out of memory for the activation parameters");
    }
    // SAFETY: `blob` is a fresh allocation of the right size; CoTaskMemAlloc aligns
    // to at least 8 bytes.
    unsafe { blob.write(params) };
    let prop = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size as u32,
                        pBlobData: blob.cast(),
                    },
                },
            }),
        },
    };

    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let handler: IActivateAudioInterfaceCompletionHandler = Completion { done: done_tx }.into();
    // SAFETY: `prop` is a valid VT_BLOB whose data the activation now owns, and the
    // handler is a valid agile COM object. (If activation fails synchronously, the
    // 12-byte blob may leak; freeing it could be a double free.)
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&prop),
            &handler,
        )
    }
    .context("process loopback needs Windows 10 build 20348 or Windows 11")?;
    done_rx
        .recv_timeout(ACTIVATE_TIMEOUT)
        .map_err(|_| anyhow!("audio activation timed out"))?;

    let mut result = HRESULT(0);
    let mut iface: Option<IUnknown> = None;
    // SAFETY: the operation completed; out-pointers are valid.
    unsafe { operation.GetActivateResult(&mut result, &mut iface) }
        .context("reading the activation result")?;
    result.ok().context("activating process loopback")?;
    iface
        .ok_or_else(|| anyhow!("activation returned no interface"))?
        .cast::<IAudioClient>()
        .context("activation returned no IAudioClient")
}
