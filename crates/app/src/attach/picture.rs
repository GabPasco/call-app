//! Decoding, turning and scaling pictures within fixed limits. Nothing here touches the
//! UI; it all runs on worker threads.

use std::io::{BufRead, BufReader, Cursor, Seek};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use call_proto::chat::MAX_THUMB_LEN;
use image::codecs::gif::GifDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, Frames, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};

use super::ImageSource;

/// Largest picture decoded: 16384 pixels on a side and 80 megapixels, which covers what
/// phones and cameras make. A few kilobytes can claim to be far larger than that.
const MAX_SIDE: u32 = 16_384;
const MAX_PIXELS: u64 = 80_000_000;
/// Same for previews that came inside a message, which we make no larger than 320.
const MAX_PREVIEW_SIDE: u32 = 1024;
/// Most memory for one decoded picture (16-bit RGBA within the limits is refused).
const MAX_DECODED_BYTES: u64 = 400 * 1024 * 1024;

/// Largest animation played (2048×2048); beyond it, only the first picture is shown. The
/// decoder keeps a whole canvas for as long as it plays, and goes over all of it for every
/// frame, however small the file and the frame are.
pub(super) const MAX_ANIMATED_PIXELS: u64 = 2048 * 2048;

/// Animation frames faster than this are shown at [`DEFAULT_FRAME_TIME`], as browsers do.
const MIN_FRAME_TIME: Duration = Duration::from_millis(20);
const DEFAULT_FRAME_TIME: Duration = Duration::from_millis(100);

/// Where thumbnails put transparent pixels (JPEG has none): close to the app's dark
/// surfaces, which is what the picture will be seen on.
const THUMB_BACKGROUND: [u8; 3] = [30, 32, 36];

/// The image format, if it's one we handle.
pub(super) fn format_of(head: &[u8]) -> Option<ImageFormat> {
    use ImageFormat::{Bmp, Gif, Jpeg, Png, WebP};
    image::guess_format(head).ok().filter(|f| matches!(f, Png | Jpeg | Gif | WebP | Bmp))
}

trait Input: BufRead + Seek {}
impl<T: BufRead + Seek> Input for T {}

fn open(source: &ImageSource) -> Result<Box<dyn Input>> {
    Ok(match source {
        ImageSource::Bytes(b) => Box::new(Cursor::new(b.clone())),
        ImageSource::File(p) => {
            Box::new(BufReader::new(std::fs::File::open(p).map_err(|e| anyhow!("The file can't be opened: {e}"))?))
        }
    })
}

fn limits(source: &ImageSource) -> Limits {
    let side = match source {
        ImageSource::Bytes(_) => MAX_PREVIEW_SIDE,
        ImageSource::File(_) => MAX_SIDE,
    };
    let mut l = Limits::default();
    l.max_image_width = Some(side);
    l.max_image_height = Some(side);
    l.max_alloc = Some(MAX_DECODED_BYTES);
    l
}

/// The same for an animation, whose decoder holds up to three canvases at once.
fn animation_limits(source: &ImageSource) -> Limits {
    let mut l = limits(source);
    l.max_alloc = Some(3 * 4 * MAX_ANIMATED_PIXELS);
    l
}

fn readable(e: image::ImageError) -> anyhow::Error {
    tracing::debug!("decoding a picture: {e}");
    match e {
        image::ImageError::Limits(_) => anyhow!("The picture is too large"),
        image::ImageError::Unsupported(_) => anyhow!("This kind of picture isn't supported"),
        _ => anyhow!("The file is damaged"),
    }
}

/// Refuse a picture that is too large before anything is allocated for it.
fn check_size(decoder: &impl ImageDecoder) -> Result<()> {
    let (w, h) = decoder.dimensions();
    ensure!(w > 0 && h > 0, "The file is damaged");
    let fits = u64::from(w) * u64::from(h) <= MAX_PIXELS && decoder.total_bytes() <= MAX_DECODED_BYTES;
    ensure!(fits, "The picture is too large ({w}×{h})");
    Ok(())
}

/// A decoded picture and how to turn it for display. Scale before turning: it's cheaper.
pub(super) struct Picture {
    image: DynamicImage,
    orientation: Orientation,
}

impl Picture {
    pub(super) fn from_rgba(w: u32, h: u32, rgba: Vec<u8>) -> Result<Self> {
        let image = RgbaImage::from_raw(w, h, rgba).context("The file is damaged")?;
        Ok(Self { image: image.into(), orientation: Orientation::NoTransforms })
    }

    /// Size as displayed.
    pub(super) fn size(&self) -> (u32, u32) {
        use Orientation::{Rotate90, Rotate90FlipH, Rotate270, Rotate270FlipH};
        let (w, h) = (self.image.width(), self.image.height());
        match self.orientation {
            Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH => (h, w),
            _ => (w, h),
        }
    }

    /// Scaled down to fit `max_side`, and turned upright.
    pub(super) fn fit(self, max_side: u32) -> RgbaImage {
        let mut image = shrink(self.image, max_side);
        image.apply_orientation(self.orientation);
        image.into_rgba8()
    }
}

/// Scale down to fit `max_side`, never up.
fn shrink(image: DynamicImage, max_side: u32) -> DynamicImage {
    let (w, h) = (image.width(), image.height());
    let side = w.max(h);
    let max_side = max_side.max(1);
    if side <= max_side {
        return image;
    }
    let to = |v: u32, side_to: u32| (u64::from(v) * u64::from(side_to) / u64::from(side)).max(1) as u32;
    // Averaging blocks down to twice the size first is many times faster and looks the same.
    let image = if side / 2 > max_side {
        image.thumbnail_exact(to(w, max_side * 2), to(h, max_side * 2))
    } else {
        image
    };
    image.resize_exact(to(w, max_side), to(h, max_side), FilterType::Triangle)
}

/// Decode a picture (the first frame of an animation). It panics on no input we know of,
/// but callers still guard against it: see [`super::guarded`].
pub(super) fn load(source: &ImageSource, format: ImageFormat) -> Result<Picture> {
    let mut reader = ImageReader::with_format(open(source)?, format);
    reader.limits(limits(source));
    let mut decoder = reader.into_decoder().map_err(readable)?;
    check_size(&decoder)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let image = DynamicImage::from_decoder(decoder).map_err(readable)?;
    Ok(Picture { image, orientation })
}

/// A JPEG preview of at most [`MAX_THUMB_LEN`] bytes, as good as fits.
pub(super) fn thumbnail(picture: Picture) -> Vec<u8> {
    let mut rgba = picture.fit(320);
    for (side, quality) in [(320, 75), (320, 60), (256, 60), (256, 45), (192, 40), (128, 35), (64, 30)] {
        if rgba.width().max(rgba.height()) > side {
            rgba = shrink(rgba.into(), side).into_rgba8();
        }
        let rgb: Vec<u8> = rgba
            .pixels()
            .flat_map(|p| {
                let [r, g, b, a] = p.0.map(u32::from);
                let over = |c: u32, i: usize| ((c * a + u32::from(THUMB_BACKGROUND[i]) * (255 - a)) / 255) as u8;
                [over(r, 0), over(g, 1), over(b, 2)]
            })
            .collect();
        let mut out = Vec::new();
        let done = JpegEncoder::new_with_quality(&mut out, quality).encode(
            &rgb,
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgb8,
        );
        if done.is_ok() && out.len() <= MAX_THUMB_LEN {
            return out;
        }
    }
    Vec::new()
}

/// One frame of an animation, and how long it shows.
pub(super) type Frame = (RgbaImage, Duration);

/// An animation decoded frame by frame, over and over. Keeps one canvas in memory however
/// long it is.
pub(super) struct Animation {
    source: ImageSource,
    format: ImageFormat,
    max_side: u32,
    size: (u32, u32),
    frames: Frames<'static>,
}

impl Animation {
    /// `None` if the format or this file isn't animated, judging by its header, or is too
    /// large to play.
    pub(super) fn open(source: &ImageSource, format: ImageFormat, max_side: u32) -> Result<Option<Self>> {
        let Some((size, frames)) = frames(source, format)? else { return Ok(None) };
        Ok(Some(Self { source: source.clone(), format, max_side, size, frames }))
    }

    pub(super) fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Bytes the decoder keeps while it exists.
    pub(super) fn canvas_bytes(&self) -> usize {
        self.size.0 as usize * self.size.1 as usize * 4
    }

    /// The next frame, until the last. Damage ends it early.
    pub(super) fn next(&mut self) -> Option<Frame> {
        let frame = self.frames.next()?.map_err(readable).ok()?;
        let delay = Duration::from(frame.delay());
        let delay = if delay < MIN_FRAME_TIME { DEFAULT_FRAME_TIME } else { delay };
        Some((shrink(frame.into_buffer().into(), self.max_side).into_rgba8(), delay))
    }

    /// The next frame, starting over after the last.
    pub(super) fn next_looping(&mut self) -> Option<Frame> {
        if let Some(f) = self.next() {
            return Some(f);
        }
        self.frames = frames(&self.source, self.format).ok()??.1;
        self.next()
    }
}

fn playable(decoder: &impl ImageDecoder) -> bool {
    let (w, h) = decoder.dimensions();
    u64::from(w) * u64::from(h) <= MAX_ANIMATED_PIXELS
}

/// An animated picture's size and frames, if it is one we play.
fn frames(source: &ImageSource, format: ImageFormat) -> Result<Option<((u32, u32), Frames<'static>)>> {
    match format {
        ImageFormat::Gif => {
            let mut d = GifDecoder::new(open(source)?).map_err(readable)?;
            if !playable(&d) {
                return Ok(None);
            }
            d.set_limits(animation_limits(source)).map_err(readable)?;
            check_size(&d)?;
            Ok(Some((d.dimensions(), d.into_frames())))
        }
        ImageFormat::WebP => {
            let mut d = WebPDecoder::new(open(source)?).map_err(readable)?;
            if !d.has_animation() || !playable(&d) {
                return Ok(None);
            }
            d.set_limits(animation_limits(source)).map_err(readable)?;
            check_size(&d)?;
            Ok(Some((d.dimensions(), d.into_frames())))
        }
        _ => Ok(None),
    }
}
