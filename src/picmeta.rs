//! What a picture file carries besides its pixels, for the inspector: its
//! EXIF, every field; the color profile embedded and its name; the XMP;
//! and an Ultra HDR photo's gain map and how it is to be read.

use std::path::Path;

use exif::In;

/// What was found in a picture.
#[derive(Default)]
pub struct Picture {
    pub format: Option<String>,
    pub size: Option<(u32, u32)>,
    pub bytes: u64,
    /// EXIF fields: the group (Image, Photo, GPS, Thumbnail), the tag's
    /// name and its value as people read it.
    pub exif: Vec<(String, String, String)>,
    /// The embedded color profile's name, and how big it is.
    pub icc: Option<(String, usize)>,
    /// XMP properties, as namespace:name and value.
    pub xmp: Vec<(String, String)>,
    /// An Ultra HDR photo's gain map: how to read it, and its size.
    pub gain: Option<(crate::ultrahdr::Meta, usize)>,
    /// How its values are to be read as color: curves, primaries, coding points.
    pub color: crate::colorinfo::Color,
}

/// What a file carries, read from it, or fetched when it is a web address.
pub fn read(path: &Path) -> Result<Picture, String> {
    let bytes = crate::files::read(path).map_err(|error| error.to_string())?;
    from_bytes(path, &bytes)
}

/// What a file carries, from its bytes, read already; `path` for its name.
pub fn from_bytes(path: &Path, bytes: &[u8]) -> Result<Picture, String> {
    let mut picture = Picture { bytes: bytes.len() as u64, ..Picture::default() };
    let says = jog_codec::guess(bytes);
    picture.format = says.map(|format| format!("{format:?}").to_uppercase());
    if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("jxl")) {
        picture.format = Some("JPEG XL".into());
    }
    picture.size = jog_codec::size(bytes);
    if let Ok(exif) = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(&bytes)) {
        for field in exif.fields() {
            let group = match (field.ifd_num, field.tag.context()) {
                (In::THUMBNAIL, _) => "Thumbnail",
                (_, exif::Context::Gps) => "GPS",
                (_, exif::Context::Exif) => "Photo",
                (_, exif::Context::Interop) => "Interop",
                _ => "Image",
            };
            // Long binary values, maker notes, are left out.
            let value = field.display_value().with_unit(&exif).to_string();
            if value.len() <= 200 {
                picture.exif.push((group.to_string(), field.tag.to_string(), value.trim_matches('"').to_string()));
            }
        }
    }
    if let Some(profile) = icc_profile(&bytes) {
        let name = icc_name(&profile).unwrap_or_else(|| "unnamed".into());
        let _ = crate::colorinfo::read_icc(&profile, &mut picture.color);
        picture.icc = Some((name, profile.len()));
    }
    if bytes.starts_with(b"\x89PNG") {
        crate::colorinfo::read_png(&bytes, &mut picture.color);
    }
    crate::colorinfo::read_nclx(&bytes, &mut picture.color);
    picture.xmp = xmp(&bytes);
    picture.gain = crate::ultrahdr::find(&bytes).map(|(range, meta)| (meta, range.len()));
    Ok(picture)
}

/// Lightweight summary for `--info`: reads only file metadata and header
/// bytes instead of loading entire multi-megabyte files or parsing EXIF/ICC/XMP.
pub struct Summary {
    pub format: Option<String>,
    pub size: Option<(u32, u32)>,
    pub bytes: u64,
    pub ultra_hdr: bool,
}

pub fn read_summary(path: &Path) -> Result<Summary, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let bytes = file.metadata().map_err(|error| error.to_string())?.len();
    // Stack buffer for the common 4 KiB header read: zero heap allocation
    // for every file in `jog --info -r` across thousands of images.
    let mut stack = [0u8; 4 << 10];
    let want = (bytes as usize).min(stack.len());
    let mut read = 0;
    while read < want {
        match file.read(&mut stack[read..want]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(error) => return Err(error.to_string()),
        }
    }
    let mut heap: Vec<u8> = Vec::new();
    let is_jpeg = read >= 2 && stack[0] == 0xFF && stack[1] == 0xD8;
    // If a JPEG's header segments extend past 4 KiB, read up to 256 KiB from
    // the already-open file handle BEFORE parsing dimensions or Ultra HDR so
    // DSLR/phone JPEGs are never double-opened.
    if is_jpeg && bytes > read as u64 && !jpeg_past_headers(&stack[..read]) {
        let target = (bytes as usize).min(256 << 10);
        heap.resize(target, 0);
        heap[..read].copy_from_slice(&stack[..read]);
        let mut total = read;
        while total < target {
            match file.read(&mut heap[total..target]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(_) => break,
            }
        }
        heap.truncate(total);
    }
    let head: &[u8] = if !heap.is_empty() { &heap } else { &stack[..read] };

    let (mut format, size) = match fast_header_info(head) {
        Some((fmt, sz)) => (Some(fmt.to_string()), Some(sz)),
        None => {
            let says = jog_codec::guess(head);
            let fmt = says.map(|format| format!("{format:?}").to_uppercase());
            let sz = jog_codec::size(head).or_else(|| jog_codec::size_of_file(path));
            (fmt, sz)
        }
    };
    if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("jxl")) {
        format = Some("JPEG XL".into());
    }

    let ultra_hdr = if is_jpeg && crate::ultrahdr::is_ultra_hdr(head) {
        if head.len() as u64 == bytes {
            crate::ultrahdr::find(head).is_some()
        } else if let Some(range) = crate::ultrahdr::mpf_second(head) {
            // Seek straight to the MPF gain-map JPEG instead of reading the whole 15 MB photo.
            let look = range.len().min(256 << 10);
            let mut gain_head = vec![0u8; look];
            if file.seek(SeekFrom::Start(range.start as u64)).is_ok() {
                let mut got = 0;
                while got < look {
                    match file.read(&mut gain_head[got..look]) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(_) => break,
                    }
                }
                gain_head.truncate(got);
                gain_head.starts_with(b"\xFF\xD8") && crate::ultrahdr::meta(&gain_head).is_some()
            } else {
                false
            }
        } else {
            std::fs::read(path).ok().is_some_and(|all| crate::ultrahdr::find(&all).is_some())
        }
    } else {
        false
    };
    Ok(Summary { format, size, bytes, ultra_hdr })
}

/// Zero-allocation header format and dimension parser for the four dominant
/// image formats (JPEG, PNG, WebP, GIF), avoiding `image::ImageReader` and
/// decoder allocations during bulk `jog --info -r` scans.
fn fast_header_info(head: &[u8]) -> Option<(&'static str, (u32, u32))> {
    // PNG: 8-byte signature + IHDR chunk (width @ 16..20, height @ 20..24).
    if head.len() >= 24 && &head[..8] == b"\x89PNG\r\n\x1a\n" && &head[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([head[16], head[17], head[18], head[19]]);
        let h = u32::from_be_bytes([head[20], head[21], head[22], head[23]]);
        return (w > 0 && h > 0).then_some(("PNG", (w, h)));
    }
    // JPEG: scan SOF markers directly without instantiating a JPEG decoder.
    if head.len() >= 4 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        let mut at = 2usize;
        while at + 4 <= head.len() && head[at] == 0xFF {
            let marker = head[at + 1];
            if marker == 0xFF {
                at += 1;
                continue;
            }
            if marker == 0xDA || marker == 0xD9 {
                break;
            }
            if matches!(marker, 0xD0..=0xD8 | 0x01) {
                at += 2;
                continue;
            }
            let len = usize::from(u16::from_be_bytes([head[at + 2], head[at + 3]]));
            if len < 2 {
                break;
            }
            if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
                if at + 9 <= head.len() {
                    let h = u32::from(u16::from_be_bytes([head[at + 5], head[at + 6]]));
                    let w = u32::from(u16::from_be_bytes([head[at + 7], head[at + 8]]));
                    return (w > 0 && h > 0).then_some(("JPEG", (w, h)));
                }
                return None;
            }
            at = at.checked_add(2)?.checked_add(len)?;
        }
        return None;
    }
    // WebP: RIFF....WEBP + VP8 / VP8L / VP8X.
    if head.len() >= 30 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        match &head[12..16] {
            b"VP8X" => {
                let w = 1 + (u32::from(head[24]) | (u32::from(head[25]) << 8) | (u32::from(head[26]) << 16));
                let h = 1 + (u32::from(head[27]) | (u32::from(head[28]) << 8) | (u32::from(head[29]) << 16));
                return Some(("WEBP", (w, h)));
            }
            b"VP8 " if head[23] == 0x9D && head[24] == 0x01 && head[25] == 0x2A => {
                let w = u32::from(u16::from_le_bytes([head[26], head[27]]) & 0x3FFF);
                let h = u32::from(u16::from_le_bytes([head[28], head[29]]) & 0x3FFF);
                return (w > 0 && h > 0).then_some(("WEBP", (w, h)));
            }
            b"VP8L" if head[20] == 0x2F => {
                let bits = u32::from_le_bytes([head[21], head[22], head[23], head[24]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                return Some(("WEBP", (w, h)));
            }
            _ => return None,
        }
    }
    // GIF: GIF87a / GIF89a (width @ 6..8, height @ 8..10).
    if head.len() >= 10 && (&head[..6] == b"GIF87a" || &head[..6] == b"GIF89a") {
        let w = u32::from(u16::from_le_bytes([head[6], head[7]]));
        let h = u32::from(u16::from_le_bytes([head[8], head[9]]));
        return (w > 0 && h > 0).then_some(("GIF", (w, h)));
    }
    None
}

/// Returns true if JPEG header segments already reached SOS (0xFFDA) or EOI
/// within `head`, so no further header/XMP segments exist before the image.
fn jpeg_past_headers(head: &[u8]) -> bool {
    let mut at = 2;
    while at + 2 <= head.len() && head[at] == 0xFF {
        let marker = head[at + 1];
        if marker == 0xFF {
            at += 1;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return true;
        }
        if matches!(marker, 0xD0..=0xD8 | 0x01) {
            at += 2;
            continue;
        }
        if at + 4 > head.len() {
            return false;
        }
        let len = usize::from(u16::from_be_bytes([head[at + 2], head[at + 3]]));
        if len < 2 {
            return true;
        }
        at += 2 + len;
    }
    false
}

/// The ICC profile in a JPEG's APP2 segments, or a WebP's ICCP chunk.
fn icc_profile(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.starts_with(b"\xFF\xD8") {
        let mut profile = Vec::new();
        let mut at = 2;
        while at + 4 <= bytes.len() && bytes[at] == 0xFF {
            let marker = bytes[at + 1];
            if marker == 0xDA || marker == 0xD9 {
                break;
            }
            let len = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
            let body = bytes.get(at + 4..at + 2 + len)?;
            if marker == 0xE2 && body.starts_with(b"ICC_PROFILE\0") && body.len() > 14 {
                profile.extend_from_slice(&body[14..]);
            }
            at += 2 + len;
        }
        return (!profile.is_empty()).then_some(profile);
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        let mut at = 12;
        while at + 8 <= bytes.len() {
            let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().ok()?) as usize;
            if &bytes[at..at + 4] == b"ICCP" {
                return bytes.get(at + 8..at + 8 + len).map(<[u8]>::to_vec);
            }
            at += 8 + len + (len & 1);
        }
    }
    None
}

/// An ICC profile's name: its 'desc' tag, version 2 or 4.
fn icc_name(profile: &[u8]) -> Option<String> {
    let count = u32::from_be_bytes(profile.get(128..132)?.try_into().ok()?) as usize;
    for n in 0..count.min(100) {
        let entry = profile.get(132 + n * 12..144 + n * 12)?;
        if &entry[..4] != b"desc" {
            continue;
        }
        let offset = u32::from_be_bytes(entry[4..8].try_into().ok()?) as usize;
        let tag = profile.get(offset..)?;
        return match tag.get(..4)? {
            b"desc" => {
                let len = u32::from_be_bytes(tag.get(8..12)?.try_into().ok()?) as usize;
                Some(String::from_utf8_lossy(tag.get(12..12 + len)?).trim_end_matches('\0').to_string())
            }
            b"mluc" => {
                let size = u32::from_be_bytes(tag.get(20..24)?.try_into().ok()?) as usize;
                let at = u32::from_be_bytes(tag.get(24..28)?.try_into().ok()?) as usize;
                let units: Vec<u16> = tag.get(at..at + size)?.chunks_exact(2).map(|pair| u16::from_be_bytes([pair[0], pair[1]])).collect();
                Some(String::from_utf16_lossy(&units).trim_end_matches('\0').to_string())
            }
            _ => None,
        };
    }
    None
}

/// The XMP packets in a file, wherever they are, as their properties:
/// attributes such as `xmp:Rating="5"` and simple elements such as
/// `<tiff:Make>Google</tiff:Make>`.
fn xmp(bytes: &[u8]) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(start) = memchr::memmem::find(&bytes[from..], b"<x:xmpmeta").map(|at| from + at) {
        let Some(end) = memchr::memmem::find(&bytes[start..], b"</x:xmpmeta>").map(|at| start + at) else { break };
        let packet = String::from_utf8_lossy(&bytes[start..end]);
        properties(&packet, &mut found);
        from = end;
    }
    found
}

fn properties(packet: &str, found: &mut Vec<(String, String)>) {
    // Attributes: name="value", where the name has a namespace.
    let mut rest = packet;
    while let Some(eq) = rest.find("=\"") {
        let name_start = rest[..eq].rfind(|c: char| c.is_whitespace()).map_or(0, |at| at + 1);
        let name = &rest[name_start..eq];
        let after = &rest[eq + 2..];
        let Some(close) = after.find('"') else { break };
        let value = &after[..close];
        if name.contains(':') && !name.starts_with("xmlns") && !name.starts_with("rdf:") && !name.starts_with("x:") {
            found.push((name.to_string(), value.to_string()));
        }
        rest = &after[close + 1..];
    }
    // Simple elements with text: <ns:name>value</ns:name>.
    let mut rest = packet;
    while let Some(open) = rest.find('<') {
        let tag_end = rest[open..].find('>').map(|at| open + at);
        let Some(tag_end) = tag_end else { break };
        let name = &rest[open + 1..tag_end];
        if name.contains(':') && !name.contains(' ') && !name.starts_with('/') && !name.starts_with("rdf:") && !name.starts_with("x:") {
            let close = format!("</{name}>");
            if let Some(end) = rest[tag_end..].find(&close) {
                let value = rest[tag_end + 1..tag_end + end].trim();
                if !value.is_empty() && !value.contains('<') {
                    found.push((name.to_string(), value.to_string()));
                }
            }
        }
        rest = &rest[tag_end + 1..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xmp_properties_are_read_from_attributes_and_elements() {
        let packet = r#"<x:xmpmeta><rdf:RDF><rdf:Description xmlns:xmp="ns" xmp:Rating="5" hdrgm:Version="1.0"><tiff:Make>Google</tiff:Make></rdf:Description></rdf:RDF>"#;
        let mut found = Vec::new();
        properties(packet, &mut found);
        assert!(found.contains(&("xmp:Rating".to_string(), "5".to_string())));
        assert!(found.contains(&("hdrgm:Version".to_string(), "1.0".to_string())));
        assert!(found.contains(&("tiff:Make".to_string(), "Google".to_string())));
    }

    #[test]
    fn fast_header_info_matches_codec_size() {
        // PNG (320x240)
        let img = image::RgbImage::new(320, 240);
        let png = jog_codec::write_png_fast(&img).unwrap();
        assert_eq!(fast_header_info(&png), Some(("PNG", (320, 240))));
        assert_eq!(jog_codec::size(&png), Some((320, 240)));

        // Minimal JPEG with SOF0 (640x480)
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
        jpg.extend_from_slice(&480u16.to_be_bytes());
        jpg.extend_from_slice(&640u16.to_be_bytes());
        jpg.extend_from_slice(&[1, 1, 0x11, 0, 0xFF, 0xDA]);
        assert_eq!(fast_header_info(&jpg), Some(("JPEG", (640, 480))));
        assert!(jpeg_past_headers(&jpg));

        // GIF89a (123x456)
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&123u16.to_le_bytes());
        gif.extend_from_slice(&456u16.to_le_bytes());
        assert_eq!(fast_header_info(&gif), Some(("GIF", (123, 456))));

        // WebP VP8X (1920x1080 -> stored as w-1, h-1 in 24-bit LE)
        let mut webp = b"RIFF\x20\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x00\x00\x00\x00".to_vec();
        let w1 = 1919u32.to_le_bytes();
        let h1 = 1079u32.to_le_bytes();
        webp.extend_from_slice(&w1[..3]);
        webp.extend_from_slice(&h1[..3]);
        assert_eq!(fast_header_info(&webp), Some(("WEBP", (1920, 1080))));
    }
}
