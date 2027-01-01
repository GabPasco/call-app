//! The Windows GPU video path. Pixels never touch the CPU on the sending side:
//!
//! ```text
//! Windows.Graphics.Capture ──► BGRA texture ──► D3D11 video processor ──► NV12 texture
//!   (our D3D11 device)                          (scale + letterbox +        │
//!                                                BT.601 conversion)         ▼
//!                                        Media Foundation hardware encoder (NVENC,
//!                                        AMF, Quick Sync): AV1, HEVC or H.264
//! ```
//!
//! and decoding goes through Media Foundation decoders (DXVA when available) into
//! NV12 planes that the app uploads and converts in a shader.

pub(crate) mod clip;
pub(crate) mod d3d;
pub(crate) mod decoder;
pub(crate) mod encoder;
pub(crate) mod mf;
pub(crate) mod share;
pub(crate) mod vp;
pub(crate) mod wgc;

#[cfg(test)]
mod tests;

/// Moves a COM pointer across threads. D3D11 devices here are created with
/// multithread protection, and Media Foundation transforms are free-threaded, so the
/// objects wrapped in this are safe to use from any thread; windows-rs just can't
/// know that.
pub(crate) struct Agile<T>(pub T);

// SAFETY: see the type's doc comment; only used for free-threaded objects.
unsafe impl<T> Send for Agile<T> {}
// SAFETY: as above.
unsafe impl<T> Sync for Agile<T> {}
