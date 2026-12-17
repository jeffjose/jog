//! The picture a file was made from, carried inside it. comfyx writes a
//! run's input images into the PNG it saves, in a private `cxIn` chunk:
//! a four-byte length, a JSON index of `{name, size}`, then the images
//! one after another. So an upscale can be compared with its original
//! wherever the original went, a download or a file since deleted:
//! `jog up.png --compare` takes it out and compares the two.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const CHUNK: &[u8; 4] = b"cxIn";

/// The first image a PNG carries: its name as comfyx uploaded it, and
/// its bytes. None for any other file.
pub fn first_input(path: &Path) -> Option<(String, Vec<u8>)> {
    let mut file = File::open(path).ok()?;
    let mut signature = [0u8; 8];
    file.read_exact(&mut signature).ok()?;
    if &signature != SIGNATURE {
        return None;
    }
    // Chunk by chunk, the image data stepped over, not read.
    loop {
        let mut head = [0u8; 8];
        file.read_exact(&mut head).ok()?;
        let length = u32::from_be_bytes(head[..4].try_into().ok()?) as u64;
        match &head[4..] {
            kind if kind == CHUNK => {
                // Read only the JSON index header and the first carried image's bytes,
                // skipping any subsequent images stored in the same `cxIn` chunk.
                let chunk_len = usize::try_from(length).ok()?;
                if chunk_len < 4 {
                    return None;
                }
                let mut n_bytes = [0u8; 4];
                file.read_exact(&mut n_bytes).ok()?;
                let n = u32::from_be_bytes(n_bytes) as usize;
                if 4usize.checked_add(n)? > chunk_len {
                    return None;
                }
                let mut idx_bytes = vec![0u8; n];
                file.read_exact(&mut idx_bytes).ok()?;
                let index: serde_json::Value = serde_json::from_slice(&idx_bytes).ok()?;
                let first = index.as_array()?.first()?;
                let name = first.get("name")?.as_str()?.to_string();
                let size = usize::try_from(first.get("size")?.as_u64()?).ok()?;
                if 4usize.checked_add(n)?.checked_add(size)? > chunk_len {
                    return None;
                }
                let mut image = vec![0u8; size];
                file.read_exact(&mut image).ok()?;
                return Some((name, image));
            }
            b"IEND" => return None,
            _ => {
                file.seek(SeekFrom::Current(length as i64 + 4)).ok()?;
            }
        }
    }
}

/// The picture `path` carries, written out where it can be opened:
/// `<cache>/jog/carried/<its stem>.input.<ext>`.
pub fn extract(path: &Path) -> Option<PathBuf> {
    let (name, bytes) = first_input(path)?;
    let ext = Path::new(&name).extension().and_then(|ext| ext.to_str()).unwrap_or("png");
    let stem = path.file_stem()?.to_string_lossy();
    let dir = std::env::var_os("XDG_CACHE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache")))?
        .join("jog/carried");
    std::fs::create_dir_all(&dir).ok()?;
    let out = dir.join(format!("{stem}.input.{ext}"));
    std::fs::write(&out, bytes).ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out.extend_from_slice(&[0, 0, 0, 0]); // the CRC: not checked here
        out
    }

    fn png(carrying: Option<&[(&str, &[u8])]>) -> Vec<u8> {
        let mut out = SIGNATURE.to_vec();
        out.extend(chunk(b"IHDR", &[0; 13]));
        out.extend(chunk(b"IDAT", b"pixels"));
        if let Some(images) = carrying {
            let index: Vec<_> = images.iter().map(|(name, bytes)| serde_json::json!({"name": name, "size": bytes.len()})).collect();
            let index = serde_json::to_vec(&index).unwrap();
            let mut body = (index.len() as u32).to_be_bytes().to_vec();
            body.extend(index);
            for (_, bytes) in images {
                body.extend_from_slice(bytes);
            }
            out.extend(chunk(CHUNK, &body));
        }
        out.extend(chunk(b"IEND", b""));
        out
    }

    #[test]
    fn the_first_image_carried_is_taken_out() {
        let dir = std::env::temp_dir().join(format!("jog-carried-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let up = dir.join("up.png");
        std::fs::write(&up, png(Some(&[("0123.jpg", b"\xff\xd8one"), ("4567.png", b"two")]))).unwrap();
        assert_eq!(first_input(&up), Some(("0123.jpg".to_string(), b"\xff\xd8one".to_vec())));
        let plain = dir.join("plain.png");
        std::fs::write(&plain, png(None)).unwrap();
        assert_eq!(first_input(&plain), None);
        let other = dir.join("note.txt");
        std::fs::write(&other, b"not a picture").unwrap();
        assert_eq!(first_input(&other), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
