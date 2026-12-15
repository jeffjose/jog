//! Playlists: text files with a path or a web address on each line. Read
//! for what they name, told apart from other files, and written.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{Error, Read, Result};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use crate::{files, options, remote};

/// What a playlist file says.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct List {
    /// The comments it opens with, kept when it is written again.
    pub head: Vec<String>,
    pub paths: Vec<PathBuf>,
    /// Whether its paths are mostly from where it is, and so to be written.
    pub relative: bool,
}

/// Reads a playlist. What is in it need not be there.
pub fn read(path: &Path) -> Result<List> {
    let bytes = std::fs::read(path)?;
    Ok(parse(&bytes, path.parent().unwrap_or(Path::new("")), &std::env::current_dir().unwrap_or_default()))
}

/// The paths piped in, from where jog is started.
pub fn from_stdin() -> Result<Vec<PathBuf>> {
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes)?;
    Ok(from_text(&bytes))
}

/// The paths and addresses in some text, a line each: piped in, pasted or
/// typed. Relative ones are from where jog is started.
pub fn from_text(bytes: &[u8]) -> Vec<PathBuf> {
    parse(bytes, Path::new(""), &std::env::current_dir().unwrap_or_default()).paths
}

/// The lines that name something, without what Windows ends them with.
fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    bytes.split(|byte| *byte == b'\n').map(|line| line.strip_suffix(b"\r").unwrap_or(line)).filter(|line| !line.trim_ascii().is_empty())
}

fn parse(bytes: &[u8], beside: &Path, cwd: &Path) -> List {
    let mut list = List::default();
    let mut named: Vec<&[u8]> = Vec::new();
    let mut in_head = true;
    let mut from_here: Vec<&Path> = Vec::new();
    let mut non_urls = 0usize;
    for line in lines(bytes) {
        if line.starts_with(b"#") {
            if in_head {
                list.head.push(String::from_utf8_lossy(line).into_owned());
            }
            continue;
        }
        in_head = false;
        named.push(line);
        let path = Path::new(OsStr::from_bytes(line));
        if is_relative(path) {
            from_here.push(path);
            non_urls += 1;
        } else if !files::is_url(path) {
            non_urls += 1;
        }
    }
    list.relative = from_here.len() * 2 > non_urls;
    // A path is from where the list is. One made by `find` and saved
    // elsewhere has them from where jog is started instead: a few are tried.
    let hits = |base: &Path| from_here.iter().take(8).filter(|path| base.join(path).exists()).count();
    let base = if !from_here.is_empty() && hits(cwd) > hits(beside) { cwd } else { beside };
    // In a list on another machine, its paths are that machine's.
    let host = remote::split(beside).map(|(host, _)| host);
    let mut straight = HashMap::new();
    list.paths = named
        .into_iter()
        .map(|line| {
            let path = resolve(line, base, cwd, host.as_deref());
            match path.components().any(|part| part == Component::ParentDir) && !files::is_url(&path) {
                true => straighten(&path, &mut straight),
                false => path,
            }
        })
        .collect();
    list
}

/// A path without its `..`s: each folder looked up once.
fn straighten(path: &Path, known: &mut HashMap<PathBuf, Option<PathBuf>>) -> PathBuf {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return path.to_path_buf() };
    let there = known.entry(parent.to_path_buf()).or_insert_with(|| parent.canonicalize().ok());
    there.as_ref().map_or_else(|| path.to_path_buf(), |there| there.join(name))
}

fn is_relative(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    !bytes.starts_with(b"/") && !bytes.starts_with(b"~/") && !bytes.starts_with(b"file://") && !files::is_url(path) && !path.to_str().is_some_and(remote::is_remote)
}

fn resolve(line: &[u8], base: &Path, cwd: &Path, host: Option<&str>) -> PathBuf {
    let path = Path::new(OsStr::from_bytes(line));
    if is_relative(path) {
        return base.join(path);
    }
    if files::is_url(path) {
        return PathBuf::from(OsStr::from_bytes(line.trim_ascii()));
    }
    if let Some(rest) = line.strip_prefix(b"file://") {
        // A host may come before the path, as in file://localhost/a.
        let from = rest.iter().position(|byte| *byte == b'/').unwrap_or(0);
        return PathBuf::from(OsStr::from_bytes(&unescape(&rest[from..])));
    }
    let Some(text) = path.to_str() else { return path.to_path_buf() };
    let there = match host {
        Some(host) if text.starts_with(['/', '~']) => format!("{host}:{text}"),
        _ if text.starts_with(['/', '~']) => return options::expand_home(text),
        _ => text.to_string(),
    };
    remote::mounted_path(&there, cwd).unwrap_or_else(|| PathBuf::from(there))
}

/// `%20` and the like made the bytes they stand for.
fn unescape(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let code = (text[at] == b'%').then(|| text.get(at + 1..at + 3)).flatten();
        match code.and_then(|code| u8::from_str_radix(std::str::from_utf8(code).ok()?, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(text[at]);
                at += 1;
            }
        }
    }
    out
}

/// The other machines a playlist names, to be mounted before it is read.
pub fn hosts(path: &Path) -> Vec<String> {
    let Ok(bytes) = std::fs::read(path) else { return Vec::new() };
    let mut hosts: Vec<String> = lines(&bytes)
        .filter(|line| !line.starts_with(b"#") && !line.starts_with(b"/") && line.contains(&b':'))
        .filter_map(|line| Some(remote::Remote::parse(std::str::from_utf8(line).ok()?)?.host))
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
}

/// Whether a file is a playlist: named as one, or text whose first line is
/// a web address or a path to something.
pub fn is_list(path: &Path) -> bool {
    if files::is_url(path) || files::is_known(path) || !path.is_file() {
        return false;
    }
    let mut head = Vec::new();
    if std::fs::File::open(path).and_then(|file| file.take(4096).read_to_end(&mut head)).is_err() || head.contains(&0) {
        return false;
    }
    // A stream cut in pieces is one video, and its list the player's.
    if head.windows(7).any(|bytes| bytes == b"#EXT-X-") {
        return false;
    }
    if path.extension().and_then(OsStr::to_str).is_some_and(|ext| ["txt", "m3u", "m3u8"].iter().any(|known| ext.eq_ignore_ascii_case(known))) {
        return true;
    }
    let Some(first) = lines(&head).find(|line| !line.starts_with(b"#")) else { return false };
    let first = Path::new(OsStr::from_bytes(first));
    let beside = path.parent().unwrap_or(Path::new(""));
    files::is_url(first) || first.is_absolute() && first.exists() || beside.join(first).exists() || first.exists()
}

/// Writes a playlist, whole or not at all: beside where it goes first, and
/// then put in its place.
pub fn write(to: &Path, paths: &[PathBuf], head: &[String], relative: bool) -> Result<()> {
    let to = to.canonicalize().unwrap_or_else(|_| to.to_path_buf());
    let dir = to.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let dir = dir.canonicalize()?;
    let mut out = Vec::new();
    let m3u = to.extension().and_then(OsStr::to_str).is_some_and(|ext| ext.to_ascii_lowercase().starts_with("m3u"));
    if m3u && !head.iter().any(|line| line.starts_with("#EXTM3U")) {
        out.extend_from_slice(b"#EXTM3U\n");
    }
    for line in head {
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    let dir_host = remote::split(&dir).map(|(host, _)| host);
    let mut straight = HashMap::new();
    for path in paths {
        let line = written_cached(path, &dir, dir_host.as_deref(), relative, &mut straight);
        if line.as_os_str().as_bytes().contains(&b'\n') {
            return Err(Error::other("a name has a line break"));
        }
        out.extend_from_slice(line.as_os_str().as_bytes());
        out.push(b'\n');
    }
    let mut name = to.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.part", std::process::id()));
    let part = dir.join(name);
    let done = std::fs::write(&part, out).and_then(|()| {
        if let Ok(was) = std::fs::metadata(&to) {
            std::fs::set_permissions(&part, was.permissions())?;
        }
        std::fs::rename(&part, &to)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// A path as it goes in a playlist in `dir`: whole, or from there.
pub fn written(path: &Path, dir: &Path, relative: bool) -> PathBuf {
    let dir_host = remote::split(dir).map(|(host, _)| host);
    let mut straight = HashMap::new();
    written_cached(path, dir, dir_host.as_deref(), relative, &mut straight)
}

fn written_cached(path: &Path, dir: &Path, dir_host: Option<&str>, relative: bool, straight: &mut HashMap<PathBuf, Option<PathBuf>>) -> PathBuf {
    // A web address, or a path on a machine that is not mounted.
    if files::is_url(path) || path.to_str().is_some_and(remote::is_remote) {
        return path.to_path_buf();
    }
    let mut full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if full.components().any(|part| part == Component::ParentDir) {
        full = straighten(&full, straight);
    }
    let full_remote = remote::split(&full);
    if relative && full_remote.as_ref().map(|(host, _)| host.as_str()) == dir_host {
        return from_dir(&full, dir);
    }
    match full_remote {
        Some(_) => PathBuf::from(remote::shown(&full)),
        None => full,
    }
}

/// The way from a folder to a path.
fn from_dir(path: &Path, dir: &Path) -> PathBuf {
    let shared = path.components().zip(dir.components()).take_while(|(a, b)| a == b).count();
    let up = dir.components().skip(shared).map(|_| Component::ParentDir);
    let way: PathBuf = up.chain(path.components().skip(shared)).collect();
    // One that would read as a comment, or as from home or a host.
    let bytes = way.as_os_str().as_bytes();
    if bytes.starts_with(b"#") || bytes.starts_with(b"~") || bytes.contains(&b':') {
        return Path::new(".").join(way);
    }
    way
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jog-lists-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pics")).unwrap();
        for file in ["pics/a.jpg", "pics/b c.jpg", "pics/#1.jpg"] {
            std::fs::write(dir.join(file), b"x").unwrap();
        }
        dir.canonicalize().unwrap()
    }

    #[test]
    fn each_kind_of_line_is_read() {
        let home = std::env::var("HOME").unwrap();
        let text = b"\xEF\xBB\xBF# Lisbon\n# the good ones\n/x/a.jpg\r\n\npics/b.jpg\n# between\n~/c.jpg\nhttps://a.com/foo.png \nfile:///x/d%20e.jpg\n";
        let list = parse(text, Path::new("/lists"), Path::new("/lists"));
        assert_eq!(list.head, ["# Lisbon", "# the good ones"]);
        let expected = ["/x/a.jpg", "/lists/pics/b.jpg", &format!("{home}/c.jpg"), "https://a.com/foo.png", "/x/d e.jpg"];
        assert_eq!(list.paths, expected.map(PathBuf::from));
        assert!(!list.relative);
    }

    #[test]
    fn relative_lines_are_from_the_list_unless_only_there_from_here() {
        let dir = scratch("from");
        let text = b"pics/a.jpg\npics/gone.jpg\n";
        let list = parse(text, &dir, Path::new("/"));
        assert_eq!(list.paths, [dir.join("pics/a.jpg"), dir.join("pics/gone.jpg")]);
        assert!(list.relative);
        assert_eq!(parse(text, Path::new("/elsewhere"), &dir).paths[0], dir.join("pics/a.jpg"));
        // Nowhere to be found: where the list is.
        assert_eq!(parse(b"gone.jpg\n", Path::new("/elsewhere"), &dir).paths[0], Path::new("/elsewhere/gone.jpg"));
    }

    #[test]
    fn what_is_written_reads_back() {
        let dir = scratch("back");
        let paths = vec![dir.join("pics/b c.jpg"), dir.join("pics/#1.jpg"), dir.join("pics/a.jpg"), PathBuf::from("https://a.com/foo.png")];
        for (to, relative) in [("full.txt", false), ("near.txt", true), ("pics/inside.m3u", true), ("new/folder/far.txt", true)] {
            let to = dir.join(to);
            write(&to, &paths, &["# mine".to_string()], relative).unwrap();
            let back = read(&to).unwrap();
            let plain: Vec<PathBuf> = back.paths.iter().map(|path| path.canonicalize().unwrap_or_else(|_| path.clone())).collect();
            assert_eq!(plain, paths, "{}", to.display());
            assert_eq!(back.relative, relative);
            assert!(back.head.contains(&"# mine".to_string()));
            assert!(is_list(&to));
        }
        assert!(std::fs::read_to_string(dir.join("pics/inside.m3u")).unwrap().starts_with("#EXTM3U\n# mine\nb c.jpg\n./#1.jpg\n"));
        assert!(std::fs::read_to_string(dir.join("new/folder/far.txt")).unwrap().contains("\n../../pics/a.jpg\n"));
        assert!(write(&dir.join("bad.txt"), &[PathBuf::from("/a\nb.jpg")], &[], false).is_err());
        assert!(!dir.join("bad.txt").exists());
    }

    #[test]
    fn lists_are_told_from_other_files() {
        let dir = scratch("told");
        let file = |name: &str, text: &[u8]| {
            std::fs::write(dir.join(name), text).unwrap();
            dir.join(name)
        };
        assert!(is_list(&file("a.txt", b"")));
        assert!(is_list(&file("a.M3U8", b"#EXTM3U\n#EXTINF:3,x\npics/a.jpg\n")));
        assert!(!is_list(&file("stream.m3u8", b"#EXTM3U\n#EXT-X-VERSION:3\npart0.ts\n")));
        assert!(is_list(&file("found", b"# comment\npics/a.jpg\n")));
        assert!(is_list(&file("urls.log", b"https://a.com/b.png\n")));
        assert!(!is_list(&file("notes.md", b"Some words\n")));
        assert!(!is_list(&file("data", b"pics/a.jpg\n\0\0")));
        assert!(!is_list(&dir.join("pics/a.jpg")));
        assert!(!is_list(&dir.join("pics")));
    }
}
