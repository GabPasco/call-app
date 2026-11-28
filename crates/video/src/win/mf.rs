//! Media Foundation plumbing shared by the hardware encoder and the decoders.

use std::sync::OnceLock;

use anyhow::{Context as _, Result, anyhow};
use call_proto::VideoCodec;
use windows::Win32::Foundation::LUID;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaType, IMFSample, MF_MT_FRAME_SIZE, MF_VERSION, MFCreateAttributes,
    MFSTARTUP_FULL, MFStartup, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG, MFT_FRIENDLY_NAME_Attribute,
    MFT_REGISTER_TYPE_INFO, MFTEnum2, MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::GUID;

/// Initialize COM (multithreaded) on this thread and Media Foundation for the process.
/// Idempotent; COM is left initialized for the thread's lifetime.
pub(crate) fn startup() -> Result<()> {
    thread_local! {
        static COM: () = {
            // S_FALSE (already initialized) and RPC_E_CHANGED_MODE (an STA thread) are
            // both fine: Media Foundation objects are free-threaded.
            // SAFETY: plain COM initialization for the current thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        };
    }
    COM.with(|_| {});
    static MF: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    MF.get_or_init(|| {
        // SAFETY: process-wide init, never shut down (it is cheap to keep).
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| e.to_string())
    })
    .clone()
    .map_err(|e| anyhow!("MFStartup: {e}"))
}

pub(crate) fn subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

/// Transforms of `category` converting `input` to `output`, best first. With
/// `adapter`, only hardware transforms on that GPU.
pub(crate) fn enumerate(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input: Option<GUID>,
    output: Option<GUID>,
    adapter: Option<LUID>,
) -> Result<Vec<IMFActivate>> {
    let info = |subtype| MFT_REGISTER_TYPE_INFO {
        guidMajorType: windows::Win32::Media::MediaFoundation::MFMediaType_Video,
        guidSubtype: subtype,
    };
    let input = input.map(info);
    let output = output.map(info);
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: valid pointers for the duration of the call; the returned array is
    // CoTaskMem-allocated and freed below after moving its entries out.
    unsafe {
        match adapter {
            Some(luid) => {
                let mut attrs = None;
                MFCreateAttributes(&mut attrs, 1)?;
                let attrs = attrs.context("MFCreateAttributes")?;
                let bytes = std::slice::from_raw_parts((&raw const luid).cast::<u8>(), size_of::<LUID>());
                attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes)?;
                MFTEnum2(
                    category,
                    flags,
                    input.as_ref().map(|i| i as *const _),
                    output.as_ref().map(|o| o as *const _),
                    &attrs,
                    &mut list,
                    &mut count,
                )?
            }
            None => MFTEnumEx(
                category,
                flags,
                input.as_ref().map(|i| i as *const _),
                output.as_ref().map(|o| o as *const _),
                &mut list,
                &mut count,
            )?,
        }
        let mut out = Vec::with_capacity(count as usize);
        if !list.is_null() {
            for i in 0..count as usize {
                if let Some(a) = std::ptr::read(list.add(i)) {
                    out.push(a);
                }
            }
            CoTaskMemFree(Some(list.cast()));
        }
        Ok(out)
    }
}

/// The transform's display name ("NVIDIA HEVC Encoder MFT"), or "" if it has none.
pub(crate) fn friendly_name(activate: &IMFActivate) -> String {
    let mut buf = [0u16; 256];
    let mut len = 0u32;
    // SAFETY: `buf` is valid for its length; `len` receives the characters written.
    match unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)) } {
        Ok(()) => String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]),
        Err(_) => String::new(),
    }
}

pub(crate) fn set_size(attrs: &IMFAttributes, key: &GUID, a: u32, b: u32) -> windows::core::Result<()> {
    // SAFETY: plain attribute setter.
    unsafe { attrs.SetUINT64(key, (u64::from(a) << 32) | u64::from(b)) }
}

pub(crate) fn frame_size(t: &IMFMediaType) -> Result<(u32, u32)> {
    // SAFETY: plain attribute getter.
    let v = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) }.context("media type has no frame size")?;
    Ok(((v >> 32) as u32, v as u32))
}

/// Copy a sample's bytes out (all buffers, contiguous).
pub(crate) fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    // SAFETY: the buffer is locked for the copy and unlocked right after.
    unsafe {
        let buf = sample.ConvertToContiguousBuffer().context("ConvertToContiguousBuffer")?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut len)).context("lock sample buffer")?;
        let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        let _ = buf.Unlock();
        Ok(data)
    }
}
