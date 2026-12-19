//! What a file looks like, without recovering it.

use std::sync::Arc;

use gpui_macos::gpui_kit::{Image, ImageFormat};
use recovery_core::{BlockSource, FoundFile, read_start};

const MAX_IMAGE: u64 = 64 << 20;
const MAX_TEXT: u64 = 32 << 10;

#[derive(Clone)]
pub enum Preview {
    Loading,
    Image(Arc<Image>),
    Text(String),
    /// Why there is nothing to see.
    None(&'static str),
}

/// Reads the source, so call this in the background.
pub fn load(source: &dyn BlockSource, file: &FoundFile) -> Preview {
    let format = match file.extension.as_str() {
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        "gif" => Some(ImageFormat::Gif),
        "webp" => Some(ImageFormat::Webp),
        "bmp" => Some(ImageFormat::Bmp),
        "tif" | "tiff" => Some(ImageFormat::Tiff),
        _ => None,
    };
    if let Some(format) = format {
        if file.size > MAX_IMAGE {
            return Preview::None("Too large to preview");
        }
        return match read_start(source, file, MAX_IMAGE) {
            Ok(data) => Preview::Image(Arc::new(Image::from_bytes(format, data))),
            Err(_) => Preview::None("Cannot be read"),
        };
    }
    match read_start(source, file, MAX_TEXT) {
        Ok(data) => text(&data).map_or(Preview::None("No preview"), Preview::Text),
        Err(_) => Preview::None("Cannot be read"),
    }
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
    use super::*;

    #[test]
    fn only_text_is_shown_as_text() {
        assert_eq!(text(b"one\r\ntwo").unwrap(), "one\ntwo");
        assert_eq!(text(&"été".as_bytes()[..4]).unwrap(), "ét");
        assert!(text(b"\x00\x01").is_none());
        assert!(text(b"\xff\xd8\xff").is_none());
        assert!(text(b"").is_none());
    }
}
