//! What a file looks like, without recovering it.

use std::{io::Cursor, sync::Arc};

use gpui_macos::gpui_kit::RenderImage;
use image::error::{LimitError, LimitErrorKind};
use image::{DynamicImage, Frame, ImageDecoder, ImageError, ImageFormat, ImageReader, ImageResult};
use recovery_core::{BlockSource, CancelToken, FoundFile, read_start};

const MAX_IMAGE: u64 = 64 << 20;
/// The preview is smaller than this, even on a Retina display.
const MAX_SIDE: u32 = 1024;
const MAX_DECODED: u64 = 512 << 20;
const MAX_TEXT: u64 = 32 << 10;

#[derive(Clone)]
pub enum Preview {
    Loading,
    Image(Arc<RenderImage>),
    Text(String),
    /// Why there is nothing to see.
    None(&'static str),
}

/// Reads the source, so call this in the background.
pub fn load(source: &dyn BlockSource, file: &FoundFile, cancel: &CancelToken) -> Preview {
    let format = match file.extension.as_str() {
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        "gif" => Some(ImageFormat::Gif),
        "webp" => Some(ImageFormat::WebP),
        "bmp" => Some(ImageFormat::Bmp),
        "tif" | "tiff" => Some(ImageFormat::Tiff),
        _ => None,
    };
    if let Some(format) = format {
        if file.size > MAX_IMAGE {
            return Preview::None("Too large to preview");
        }
        return match read_start(source, file, MAX_IMAGE, cancel) {
            Ok(data) => match decode(&data, format) {
                Ok(image) => Preview::Image(image),
                Err(ImageError::Limits(_)) => Preview::None("Too large to preview"),
                Err(_) => Preview::None("This image is damaged"),
            },
            Err(_) => Preview::None("Cannot be read"),
        };
    }
    match read_start(source, file, MAX_TEXT, cancel) {
        Ok(data) => text(&data).map_or(Preview::None("No preview"), Preview::Text),
        Err(_) => Preview::None("Cannot be read"),
    }
}

/// Decodes an image, or the first frame of an animation, no larger than needed.
/// GPUI could do this itself, but keeps every image in memory at full size, and
/// never finishes on a damaged GIF.
fn decode(data: &[u8], format: ImageFormat) -> ImageResult<Arc<RenderImage>> {
    let mut decoder = ImageReader::with_format(Cursor::new(data), format).into_decoder()?;
    // A damaged header can claim any size, and not every format checks it.
    if decoder.total_bytes() > MAX_DECODED {
        let kind = LimitErrorKind::InsufficientMemory;
        return Err(ImageError::Limits(LimitError::from_kind(kind)));
    }
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    if image.width().max(image.height()) > MAX_SIDE {
        image = image.thumbnail(MAX_SIDE, MAX_SIDE);
    }
    image.apply_orientation(orientation);
    let mut pixels = image.into_rgba8();
    // GPUI wants BGRA.
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(vec![Frame::new(pixels)])))
}

/// The data as text, unless it is something else.
fn text(data: &[u8]) -> Option<String> {
    let text = match std::str::from_utf8(data) {
        Ok(text) => text,
        // The last character may have been cut in half.
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&data[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    let is_text = |c: char| !c.is_control() || matches!(c, '\n' | '\r' | '\t');
    (!text.is_empty() && text.chars().all(is_text)).then(|| text.replace('\r', ""))
}

#[cfg(test)]
mod tests {
    // GPUI has a `test` of its own.
    use std::prelude::v1::test;

    use super::*;

    #[test]
    fn images_are_shrunk_and_damaged_ones_are_refused() {
        let anim = include_bytes!("../../recovery-core/tests/fixtures/anim.gif");
        let image = decode(anim, ImageFormat::Gif).unwrap();
        assert_eq!(image.frame_count(), 1);
        assert!(decode(&anim[..40], ImageFormat::Gif).is_err());

        let mut huge = anim.to_vec();
        huge[6..10].copy_from_slice(&[0x30, 0x75, 0x30, 0x75]);
        let refused = decode(&huge, ImageFormat::Gif);
        assert!(matches!(refused, Err(ImageError::Limits(_))));

        let mut wide = Cursor::new(Vec::new());
        let pixels = DynamicImage::new_rgb8(20_000, 10);
        pixels.write_to(&mut wide, ImageFormat::Png).unwrap();
        let image = decode(wide.get_ref(), ImageFormat::Png).unwrap();
        assert_eq!(image.size(0).width.0, MAX_SIDE as i32);
    }

    #[test]
    fn only_text_is_shown_as_text() {
        assert_eq!(text(b"one\r\ntwo").unwrap(), "one\ntwo");
        assert_eq!(text(&"été".as_bytes()[..4]).unwrap(), "ét");
        assert!(text(b"\x00\x01").is_none());
        assert!(text(b"\xff\xd8\xff").is_none());
        assert!(text(b"").is_none());
    }
}
