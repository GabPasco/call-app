//! cpal device discovery, config selection and stream construction.
//!
//! Streams move f32 samples at the device rate through lock-free SPSC ring
//! buffers: mono from the microphone, interleaved stereo to the speaker. Callbacks
//! only convert samples, push/pop the ring and wake the worker thread: no
//! allocation, locks or blocking.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::Thread;

use anyhow::{Context, Result, anyhow, bail};
use call_proto::SAMPLE_RATE;
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{
    BufferSize, Device, ErrorKind, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
    SupportedBufferSize, SupportedStreamConfig,
};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::AudioDeviceInfo;
use crate::convert::{downmix, upmix};

/// Ring capacity, in seconds of device-rate audio.
const RING_SECONDS: f32 = 0.5;
/// Channels in the output ring (interleaved).
const OUT_RING_CHANNELS: usize = 2;

/// Handle to wake the worker from callbacks. Set once the worker is spawned.
pub type Waker = Arc<OnceLock<Thread>>;

fn wake(waker: &Waker) {
    if let Some(t) = waker.get() {
        t.unpark();
    }
}

pub fn device_name(d: &Device) -> Option<String> {
    d.description().ok().map(|desc| desc.name().to_string())
}

/// The cpal host. Waits (once, bounded) for the device watcher's first scan so cpal's
/// cached device enumerator is created on that long-lived thread: on Windows that keeps
/// it inside the process's COM MTA, where it sees devices plugged in later. Every cpal
/// user in this crate must get its host here.
pub fn host() -> cpal::Host {
    crate::watch::wait_ready();
    cpal::default_host()
}

/// Names of the devices present right now (enumerates on the calling thread).
pub fn list(input: bool) -> Vec<String> {
    names(&host(), input)
}

pub(crate) fn names(host: &cpal::Host, input: bool) -> Vec<String> {
    let devices = if input {
        host.input_devices().map(|d| d.collect::<Vec<_>>())
    } else {
        host.output_devices().map(|d| d.collect::<Vec<_>>())
    };
    match devices {
        Ok(devs) => devs.iter().filter_map(device_name).collect(),
        Err(e) => {
            tracing::warn!("listing audio devices failed: {e}");
            Vec::new()
        }
    }
}

/// Find a device by name, falling back to the default (with a warning) if it is missing.
pub fn find(host: &cpal::Host, name: Option<&str>, input: bool) -> Option<Device> {
    let kind = if input { "input" } else { "output" };
    if let Some(name) = name {
        let found = if input {
            host.input_devices()
                .ok()
                .and_then(|mut it| it.find(|d| device_name(d).as_deref() == Some(name)))
        } else {
            host.output_devices()
                .ok()
                .and_then(|mut it| it.find(|d| device_name(d).as_deref() == Some(name)))
        };
        if found.is_some() {
            return found;
        }
        tracing::warn!("{kind} device {name:?} not found; using the default device");
    }
    if input {
        host.default_input_device()
    } else {
        host.default_output_device()
    }
}

fn format_supported(f: SampleFormat) -> bool {
    !matches!(
        f,
        SampleFormat::DsdU8 | SampleFormat::DsdU16 | SampleFormat::DsdU32
    )
}

fn format_rank(f: SampleFormat) -> u8 {
    match f {
        SampleFormat::F32 => 5,
        SampleFormat::I16 => 4,
        SampleFormat::I32 | SampleFormat::I24 => 3,
        SampleFormat::F64 => 2,
        _ => 1,
    }
}

/// Pick a stream config: the default one if it already runs at 48 kHz, otherwise a
/// supported range containing 48 kHz (preferring the default's channel count and
/// friendly sample formats), otherwise the default config at its own rate.
pub fn choose_config(device: &Device, input: bool) -> Result<SupportedStreamConfig> {
    let default = if input {
        device.default_input_config()
    } else {
        device.default_output_config()
    };
    if let Ok(d) = &default
        && d.sample_rate() == SAMPLE_RATE
        && format_supported(d.sample_format())
    {
        return Ok(*d);
    }
    let ranges: Vec<_> = if input {
        device
            .supported_input_configs()
            .map(|r| r.collect())
            .unwrap_or_default()
    } else {
        device
            .supported_output_configs()
            .map(|r| r.collect())
            .unwrap_or_default()
    };
    let default_channels = default.as_ref().map(|d| d.channels()).ok();
    let best = ranges
        .iter()
        .filter(|r| r.contains_rate(SAMPLE_RATE) && format_supported(r.sample_format()))
        .copied()
        .max_by_key(|r| {
            (
                Some(r.channels()) == default_channels,
                format_rank(r.sample_format()),
                std::cmp::Reverse(r.channels()),
            )
        });
    if let Some(r) = best {
        return Ok(r.with_sample_rate(SAMPLE_RATE));
    }
    if let Ok(d) = default
        && format_supported(d.sample_format())
    {
        return Ok(d);
    }
    ranges
        .into_iter()
        .filter(|r| format_supported(r.sample_format()))
        .max_by(|a, b| a.cmp_default_heuristics(b))
        .map(|r| {
            r.try_with_standard_sample_rate()
                .unwrap_or_else(|| r.with_max_sample_rate())
        })
        .ok_or_else(|| anyhow!("device has no usable PCM stream config"))
}

/// An opened (not yet playing) stream plus the worker's end of its ring.
pub struct Opened<R> {
    pub stream: Stream,
    pub rate: u32,
    pub name: String,
    pub info: AudioDeviceInfo,
    pub ring: R,
}

macro_rules! dispatch_format {
    ($fmt:expr, $f:ident, $($args:expr),*) => {
        match $fmt {
            SampleFormat::F32 => $f::<f32>($($args),*),
            SampleFormat::F64 => $f::<f64>($($args),*),
            SampleFormat::I8 => $f::<i8>($($args),*),
            SampleFormat::I16 => $f::<i16>($($args),*),
            SampleFormat::I24 => $f::<cpal::I24>($($args),*),
            SampleFormat::I32 => $f::<i32>($($args),*),
            SampleFormat::I64 => $f::<i64>($($args),*),
            SampleFormat::U8 => $f::<u8>($($args),*),
            SampleFormat::U16 => $f::<u16>($($args),*),
            SampleFormat::U24 => $f::<cpal::U24>($($args),*),
            SampleFormat::U32 => $f::<u32>($($args),*),
            SampleFormat::U64 => $f::<u64>($($args),*),
            other => bail!("unsupported sample format {other}"),
        }
    };
}
pub(crate) use dispatch_format;

/// Stream errors after which the stream is dead or bound to the wrong device and must be
/// rebuilt (device unplugged, default device switched, audio service restarted).
pub(crate) fn is_device_lost(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::DeviceNotAvailable
            | ErrorKind::StreamInvalidated
            | ErrorKind::HostUnavailable
            | ErrorKind::BackendError
    )
}

/// cpal error callback: flags a lost device for the engine's owner to restart. It runs on
/// cpal's stream thread, so it only stores an atomic: no logging, locks or blocking.
fn on_stream_error(device_lost: Arc<AtomicBool>) -> impl FnMut(cpal::Error) + Send + 'static {
    move |e| {
        if is_device_lost(e.kind()) {
            device_lost.store(true, Ordering::Release);
        }
    }
}

fn ring_capacity(rate: u32, channels: usize) -> usize {
    ((rate as f32 * RING_SECONDS) as usize).max(4096) * channels
}

/// Stream configs to try, most preferred first: a ~10 ms device buffer when the
/// device reports a range that allows it (lower latency), then the default buffer.
fn candidate_configs(supported: &SupportedStreamConfig) -> Vec<StreamConfig> {
    let default = supported.config();
    let mut out = Vec::with_capacity(2);
    if let SupportedBufferSize::Range { min, max } = *supported.buffer_size() {
        let want = (default.sample_rate / 100).clamp(min, max);
        out.push(StreamConfig {
            buffer_size: BufferSize::Fixed(want),
            ..default
        });
    }
    out.push(default);
    out
}

pub fn open_input(
    host: &cpal::Host,
    name: Option<&str>,
    waker: Waker,
    input_overruns: Arc<AtomicU64>,
    device_lost: Arc<AtomicBool>,
) -> Result<Opened<HeapCons<f32>>> {
    let device = find(host, name, true).ok_or_else(|| anyhow!("no input device available"))?;
    let name = device_name(&device).unwrap_or_else(|| "<unknown>".into());
    let supported =
        choose_config(&device, true).with_context(|| format!("input device {name:?}"))?;
    let mut last_err = None;
    for config in candidate_configs(&supported) {
        let (prod, cons) = HeapRb::<f32>::new(ring_capacity(config.sample_rate, 1)).split();
        let built = (|| {
            dispatch_format!(
                supported.sample_format(),
                build_input,
                &device,
                &config,
                prod,
                waker.clone(),
                input_overruns.clone(),
                device_lost.clone()
            )
        })();
        match built {
            Ok(stream) => {
                let sample_format = supported.sample_format().to_string();
                let buffer_size = format!("{:?}", config.buffer_size);
                tracing::info!(
                    "input device {name:?}: {} Hz, {} ch, {}, buffer {}",
                    config.sample_rate,
                    config.channels,
                    sample_format,
                    buffer_size
                );
                let info = AudioDeviceInfo {
                    name: name.clone(),
                    sample_rate: config.sample_rate,
                    channels: config.channels,
                    sample_format,
                    buffer_size,
                };
                return Ok(Opened {
                    stream,
                    rate: config.sample_rate,
                    name,
                    info,
                    ring: cons,
                });
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .unwrap_or_else(|| anyhow!("no config"))
        .context(format!("opening input device {name:?}")))
}

pub fn open_output(
    host: &cpal::Host,
    name: Option<&str>,
    waker: Waker,
    callback_frames: Arc<AtomicUsize>,
    output_underruns: Arc<AtomicU64>,
    device_lost: Arc<AtomicBool>,
) -> Result<Opened<HeapProd<f32>>> {
    let device = find(host, name, false).ok_or_else(|| anyhow!("no output device available"))?;
    let name = device_name(&device).unwrap_or_else(|| "<unknown>".into());
    let supported =
        choose_config(&device, false).with_context(|| format!("output device {name:?}"))?;
    let mut last_err = None;
    for config in candidate_configs(&supported) {
        let capacity = ring_capacity(config.sample_rate, OUT_RING_CHANNELS);
        let (prod, cons) = HeapRb::<f32>::new(capacity).split();
        let built = (|| {
            dispatch_format!(
                supported.sample_format(),
                build_output,
                &device,
                &config,
                cons,
                waker.clone(),
                callback_frames.clone(),
                output_underruns.clone(),
                device_lost.clone()
            )
        })();
        match built {
            Ok(stream) => {
                let sample_format = supported.sample_format().to_string();
                let buffer_size = format!("{:?}", config.buffer_size);
                tracing::info!(
                    "output device {name:?}: {} Hz, {} ch, {}, buffer {}",
                    config.sample_rate,
                    config.channels,
                    sample_format,
                    buffer_size
                );
                let info = AudioDeviceInfo {
                    name: name.clone(),
                    sample_rate: config.sample_rate,
                    channels: config.channels,
                    sample_format,
                    buffer_size,
                };
                return Ok(Opened {
                    stream,
                    rate: config.sample_rate,
                    name,
                    info,
                    ring: prod,
                });
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .unwrap_or_else(|| anyhow!("no config"))
        .context(format!("opening output device {name:?}")))
}

fn build_input<T>(
    device: &Device,
    config: &StreamConfig,
    mut prod: HeapProd<f32>,
    waker: Waker,
    input_overruns: Arc<AtomicU64>,
    device_lost: Arc<AtomicBool>,
) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let stream = device.build_input_stream::<T, _, _>(
        *config,
        move |data: &[T], _| {
            // If the worker stalls the ring fills up and new samples are dropped.
            let mut dropped = false;
            downmix(data, channels, |s| {
                if prod.try_push(s).is_err() {
                    dropped = true;
                }
            });
            if dropped {
                input_overruns.fetch_add(1, Ordering::Relaxed);
            }
            wake(&waker);
        },
        on_stream_error(device_lost),
        None,
    )?;
    Ok(stream)
}

fn build_output<T>(
    device: &Device,
    config: &StreamConfig,
    mut cons: HeapCons<f32>,
    waker: Waker,
    callback_frames: Arc<AtomicUsize>,
    output_underruns: Arc<AtomicU64>,
    device_lost: Arc<AtomicBool>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let stream = device.build_output_stream::<T, _, _>(
        *config,
        move |data: &mut [T], _| {
            callback_frames.store(data.len() / channels.max(1), Ordering::Relaxed);
            // Silence on underflow. The worker only pushes whole stereo frames.
            let mut underrun = false;
            upmix(data, channels, || {
                let l = match cons.try_pop() {
                    Some(v) => v,
                    None => {
                        underrun = true;
                        0.0
                    }
                };
                let r = match cons.try_pop() {
                    Some(v) => v,
                    None => {
                        underrun = true;
                        l
                    }
                };
                (l, r)
            });
            if underrun {
                output_underruns.fetch_add(1, Ordering::Relaxed);
            }
            wake(&waker);
        },
        on_stream_error(device_lost),
        None,
    )?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fatal_stream_errors_count_as_device_lost() {
        assert!(is_device_lost(ErrorKind::DeviceNotAvailable));
        assert!(is_device_lost(ErrorKind::StreamInvalidated));
        assert!(!is_device_lost(ErrorKind::Xrun));
        assert!(!is_device_lost(ErrorKind::DeviceChanged));
        assert!(!is_device_lost(ErrorKind::RealtimeDenied));
    }
}
