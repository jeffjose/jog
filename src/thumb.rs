//! `jog --thumb WxH FILE`: a thumbnail of a picture or a video, as a PNG on
//! standard output, and no window. Made as the grid's are (a video's still
//! a second in, past a black opening; a RAW file's preview), turned upright
//! and shrunk to fit the box. For other programs that show a file: jot's
//! card for a path it underlines.

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use crate::decode;

/// The argument that asks for one.
pub const THUMB_ARG: &str = "--thumb";

/// `WxH` read, each at least 1.
pub fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once(['x', 'X', '×'])?;
    let (w, h) = (w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// The thumbnail of `path` fitting `size`, as PNG bytes.
pub fn make(path: &Path, size: (u32, u32)) -> Result<Vec<u8>, String> {
    let rgb = decode::read_thumbnail_rgb(path, size, 0x000000).map_err(|e| e.to_string())?;
    if let Some(png) = crate::pngfast::encode_rgb_fast(&rgb) {
        return Ok(png);
    }
    jog_codec::write_png_fast(&rgb).map_err(|e| e.to_string())
}

/// `jog --thumb WxH FILE`, its arguments after the first.
pub fn thumb_main(args: &[String]) -> ExitCode {
    let (Some(size), Some(path)) = (args.first().and_then(|s| parse_size(s)), args.get(1)) else {
        eprintln!("jog --thumb WxH FILE: a thumbnail of FILE fitting W by H, as a PNG on standard output");
        return ExitCode::from(2);
    };
    match make(Path::new(path), size) {
        Ok(png) => {
            let mut out = std::io::stdout().lock();
            if out.write_all(&png).and_then(|()| out.flush()).is_err() {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("jog --thumb: {path}: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_is_read_as_width_by_height() {
        assert_eq!(parse_size("446x251"), Some((446, 251)));
        assert_eq!(parse_size("446×251"), Some((446, 251)));
        assert_eq!(parse_size("0x10"), None);
        assert_eq!(parse_size("big"), None);
    }
}
