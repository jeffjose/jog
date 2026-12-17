use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use crate::lists;
use crate::rng::Rng;

/// Formats the built-in decoders read.
#[cfg(test)]
const RASTER_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "webp", "gif", "bmp", "tif", "tiff", "tga", "ico", "qoi",
    "hdr", "exr", "dds", "ff", "pnm", "pbm", "pgm", "ppm", "pam",
];

/// Fast single-pass classification of a file extension.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExtKind {
    Raster,
    Ffmpeg,
    Jxl,
    Heif,
    Raw,
    Video,
    /// Sound alone: played as a video is, its cover or its waveform the
    /// picture.
    Audio,
    Other,
}

fn classify_ext(ext: &str) -> ExtKind {
    // Fast stack-allocated ASCII lowercasing for extensions up to 8 bytes.
    let bytes = ext.as_bytes();
    if bytes.is_empty() || bytes.len() > 8 {
        return ExtKind::Other;
    }
    let mut lower = [0u8; 8];
    for (dst, &b) in lower.iter_mut().zip(bytes) {
        *dst = b.to_ascii_lowercase();
    }
    match &lower[..bytes.len()] {
        b"jpg" | b"jpeg" | b"jpe" | b"jfif" | b"png" | b"webp" | b"gif" | b"bmp" | b"tif" | b"tiff"
        | b"tga" | b"ico" | b"qoi" | b"hdr" | b"exr" | b"dds" | b"ff" | b"pnm" | b"pbm" | b"pgm"
        | b"ppm" | b"pam" | b"apng" | b"dib" => ExtKind::Raster,
        b"svg" | b"svgz" | b"psd" | b"jp2" | b"j2k" | b"jpf" | b"jpx" | b"pcx" | b"sgi" | b"rgb" | b"rgba"
        | b"xbm" | b"xpm" | b"cur" => ExtKind::Ffmpeg,
        b"jxl" => ExtKind::Jxl,
        b"heic" | b"heif" | b"hif" | b"avif" | b"avifs" => ExtKind::Heif,
        b"cr2" | b"cr3" | b"crw" | b"nef" | b"nrw" | b"arw" | b"srf" | b"sr2" | b"dng" | b"raf"
        | b"orf" | b"rw2" | b"pef" | b"srw" | b"3fr" | b"erf" | b"kdc" | b"mrw" | b"iiq" | b"rwl"
        | b"x3f" => ExtKind::Raw,
        b"mp4" | b"mkv" | b"webm" | b"mov" | b"avi" | b"m4v" | b"mpg" | b"mpeg" | b"wmv" | b"flv"
        | b"m2ts" | b"mts" | b"m2t" | b"ts" | b"3gp" | b"3g2" | b"ogv" | b"ogm" | b"vob" | b"asf"
        | b"f4v" | b"rm" | b"rmvb" | b"divx" | b"mxf" | b"y4m" | b"m2v" | b"dv" | b"mod" | b"tod" | b"nut"
        | b"ivf" | b"mk3d" => ExtKind::Video,
        b"wav" | b"mp3" | b"flac" | b"m4a" | b"aac" | b"ogg" | b"oga" | b"opus" | b"wma" | b"aiff" | b"aif"
        | b"mka" | b"ape" | b"wv" | b"caf" | b"ac3" | b"dts" | b"dsf" | b"dff" | b"amr" => ExtKind::Audio,
        _ => ExtKind::Other,
    }
}

fn kind_of(path: &Path) -> ExtKind {
    let named = extension(path).map_or(ExtKind::Other, classify_ext);
    // A web address is what its first bytes were found to be: a picture,
    // or for the player, a sound if its name says so.
    if is_url(path) {
        let probed = PROBED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(kind) = probed.as_ref().and_then(|probed| probed.get(path)) {
            return if *kind == ExtKind::Video && named == ExtKind::Audio { named } else { *kind };
        }
    }
    named
}

#[cfg(test)]
fn has_ext(path: &Path, exts: &[&str]) -> bool {
    extension(path).is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Whether a path given is a web address: `http://` or `https://`.
pub fn is_url(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    bytes.starts_with(b"http://") || bytes.starts_with(b"https://")
}

/// A file's extension; for a web address, of the last part of its path,
/// whatever comes after it (`?w=800`, `#t=10`).
fn extension(path: &Path) -> Option<&str> {
    if !is_url(path) {
        return path.extension().and_then(|e| e.to_str());
    }
    let text = path.to_str()?;
    let text = text.split(['?', '#']).next()?;
    let (_, last) = text.rsplit_once('/')?;
    last.rsplit_once('.').map(|(_, ext)| ext).filter(|ext| !ext.is_empty())
}

/// What each web address named was found to be, by its first bytes.
static PROBED: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, ExtKind>>> = std::sync::Mutex::new(None);

/// Looks at what each web address is: the first bytes of it fetched, and a
/// picture if they are one jog knows, whatever its name says; else a video
/// or a page with one, for the player. All at once, each on its own thread.
/// How many web addresses are asked about at once, and past how many in
/// all only those whose names do not say are.
const PROBES: usize = 32;

pub fn probe_urls(paths: &[PathBuf]) {
    let mut urls: Vec<PathBuf> = paths.iter().filter(|path| is_url(path)).cloned().collect();
    if urls.len() > PROBES {
        urls.retain(|url| extension(url).is_none_or(|ext| classify_ext(ext) == ExtKind::Other));
    }
    let mut found: Vec<(PathBuf, ExtKind)> = Vec::new();
    for urls in urls.chunks(PROBES) {
        std::thread::scope(|scope| {
            let probes: Vec<_> = urls.iter().map(|url| scope.spawn(move || (url.clone(), probe_url(url)))).collect();
            found.extend(probes.into_iter().filter_map(|probe| probe.join().ok()));
        });
    }
    let mut probed = PROBED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    probed.get_or_insert_with(Default::default).extend(found);
}

/// The kind of what a web address points at, by its first bytes.
fn probe_url(url: &Path) -> ExtKind {
    use std::io::Read;
    // The start asked for alone; a server that sends the whole anyway is
    // read no further than that, and let go.
    let child = std::process::Command::new("curl")
        .args(["-sL", "--max-time", "15", "-r", "0-255", "--"])
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return ExtKind::Video };
    let mut head = Vec::with_capacity(256);
    if let Some(out) = child.stdout.take() {
        let _ = out.take(256).read_to_end(&mut head);
    }
    let _ = child.kill();
    let _ = child.wait();
    kind_of_bytes(&head)
}

/// A picture's kind by its first bytes; anything else, for the player.
fn kind_of_bytes(head: &[u8]) -> ExtKind {
    match sniff(head) {
        Some("JPEG XL") => ExtKind::Jxl,
        Some("AVIF" | "HEIC" | "HEIF") => ExtKind::Heif,
        Some(_) => ExtKind::Raster,
        None => ExtKind::Video,
    }
}

/// The bytes of a file, or of what a web address points at, fetched with
/// curl. Only ever called on a decoding thread.
pub fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    if !is_url(path) {
        return std::fs::read(path);
    }
    let output = std::process::Command::new("curl")
        .args(["-fsSL", "--max-time", "120", "--"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()?;
    match output.status.success() {
        true => Ok(output.stdout),
        false => Err(std::io::Error::other(format!("curl: {}", String::from_utf8_lossy(&output.stderr).trim()))),
    }
}

pub fn is_raw(path: &Path) -> bool {
    kind_of(path) == ExtKind::Raw
}

/// Whether the player plays it: a video, a sound, or a web address that
/// is no picture.
pub fn is_video(path: &Path) -> bool {
    let kind = kind_of(path);
    kind == ExtKind::Video || kind == ExtKind::Audio || (kind == ExtKind::Other && is_url(path))
}

/// A sound alone, by its name: played as a video is, with its cover or its
/// waveform for a picture.
pub fn is_audio(path: &Path) -> bool {
    kind_of(path) == ExtKind::Audio
}

pub fn needs_ffmpeg(path: &Path) -> bool {
    kind_of(path) == ExtKind::Ffmpeg
}

pub fn is_jxl(path: &Path) -> bool {
    kind_of(path) == ExtKind::Jxl
}

/// A JPEG, which may be an Ultra HDR one with a gain map after it.
pub fn is_jpeg(path: &Path) -> bool {
    extension(path).is_some_and(|e| {
        e.eq_ignore_ascii_case("jpg")
            || e.eq_ignore_ascii_case("jpeg")
            || e.eq_ignore_ascii_case("jpe")
            || e.eq_ignore_ascii_case("jfif")
    })
}

pub fn is_heif(path: &Path) -> bool {
    kind_of(path) == ExtKind::Heif
}

/// Only pictures, videos or sounds: what `--images`, `--videos` and
/// `--audio` ask for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Only {
    Pictures,
    Videos,
    Audio,
}

/// Whether a file is of the kind asked for, if one was.
fn of_kind(path: &Path, only: Option<Only>) -> bool {
    match only {
        None => true,
        Some(Only::Videos) => is_video(path) && !is_audio(path),
        Some(Only::Audio) => is_audio(path),
        Some(Only::Pictures) => !is_video(path),
    }
}

/// Whether a file is a picture or a video by its name.
pub fn is_known(path: &Path) -> bool {
    kind_of(path) != ExtKind::Other
}

fn is_supported(path: &Path) -> bool {
    kind_of(path) != ExtKind::Other || is_url(path)
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Sort {
    /// Natural order of the whole path.
    Name,
    /// Natural order of the file name, ignoring directories.
    Filename,
    /// Grouped by directory, then by file name.
    Dirname,
    /// Most recently changed first, or last.
    Newest,
    Oldest,
    /// By how many bytes it is.
    Smallest,
    Largest,
}

/// How the command line asked for the playlist to be built.
#[derive(Default)]
pub struct Listing {
    pub recursive: bool,
    pub sort: Option<Sort>,
    pub reverse: bool,
    pub randomize: bool,
    pub start_at: Option<PathBuf>,
    pub filelist: Option<PathBuf>,
    /// Only pictures, or only videos, listed at all.
    pub only: Option<Only>,
}

pub struct Playlist {
    pub files: Vec<PathBuf>,
    pub start: usize,
}

/// Turns command-line paths into the list of images to show.
///
/// Directories expand to the images inside them; files are taken as given,
/// so naming one file shows just that file.
pub fn collect(args: &[PathBuf], listing: &Listing) -> Playlist {
    gather(args, listing, true)
}

/// As `collect`; `report` says whether to complain of what cannot be read,
/// which is for the first time only, not each time the list is refreshed.
fn gather(args: &[PathBuf], listing: &Listing, report: bool) -> Playlist {
    let mut files = Vec::new();
    let start_at = listing.start_at.clone();

    if let Some(list) = &listing.filelist {
        match lists::read(list) {
            Ok(found) => take_list(found, listing, &mut files),
            Err(error) => eprintln!("jog: cannot read file list {}: {error}", list.display()),
        }
    }

    match args {
        [] if listing.filelist.is_none() => list_dir(Path::new("."), listing.recursive, listing.only, &mut files),
        _ => {
            for arg in args {
                if arg.is_dir() {
                    list_dir(arg, listing.recursive, listing.only, &mut files);
                } else if let Some(found) = list_named(arg) {
                    take_list(found, listing, &mut files);
                } else if is_url(arg) {
                    // A web address, fetched or streamed when it is shown.
                    files.push(arg.clone());
                } else if arg.exists() && !of_kind(arg, listing.only) {
                    // Named, but not of the kind asked for.
                } else if arg.exists() {
                    files.push(arg.clone());
                } else if report {
                    eprintln!("jog: {}: no such file or folder", arg.display());
                }
            }
        }
    }

    if let Some(sort) = listing.sort {
        sort_files(&mut files, sort);
    }
    if listing.randomize {
        Rng::from_clock().shuffle(&mut files);
    }
    if listing.reverse {
        files.reverse();
    }

    let start = start_at
        .and_then(|wanted| {
            let by_path = files.iter().position(|f| *f == wanted);
            by_path.or_else(|| files.iter().position(|f| f.file_name() == wanted.file_name()))
        })
        .unwrap_or(0);
    Playlist { files, start }
}

/// What a playlist among the paths named says, if it is one.
fn list_named(arg: &Path) -> Option<lists::List> {
    lists::is_list(arg).then(|| lists::read(arg).ok())?
}

/// What a line of a playlist is. Only what its name does not say is asked
/// of the disk: there may be many, and the disk far away.
enum Line {
    File,
    Folder,
    /// Words that are no path, or a file of some other kind.
    Nothing,
}

fn line_kind(path: &Path) -> Line {
    match is_supported(path) {
        true => Line::File,
        false if path.is_dir() => Line::Folder,
        // A picture need not be named as one.
        false if path.extension().is_none() && path.exists() => Line::File,
        // A folder that is not there is missing, not left out unsaid.
        false if path.as_os_str().as_encoded_bytes().ends_with(b"/") => Line::File,
        false => Line::Nothing,
    }
}

/// The files of a playlist, and those in the folders it names. A file that
/// is not there is listed all the same.
fn take_list(found: lists::List, listing: &Listing, files: &mut Vec<PathBuf>) {
    for path in found.paths {
        match line_kind(&path) {
            Line::File if of_kind(&path, listing.only) => files.push(path),
            Line::Folder => list_dir(&path, listing.recursive, listing.only, files),
            _ => {}
        }
    }
}

/// The files the command line names as they are now, in listing order: for
/// finding out what has appeared since `collect` was called.
pub fn relist(args: &[PathBuf], listing: &Listing) -> Vec<PathBuf> {
    let plain = Listing { recursive: listing.recursive, filelist: listing.filelist.clone(), only: listing.only, ..Listing::default() };
    gather(args, &plain, false).files
}

/// A file the scan found, and what it is put in order by: where it falls
/// in the listing (the command line's order, then each folder's files in
/// natural order before its subfolders), and its time or size when the
/// order is by one of those, read while the folder was.
#[derive(Clone, Debug)]
pub struct Found {
    pub path: PathBuf,
    pub placed: Placed,
}

#[derive(Clone, Debug, Default)]
pub struct Placed {
    pub rank: Vec<u32>,
    pub key: u64,
    /// Its name or path made into bytes that compare as the sort by name
    /// has them, when that is the order; empty otherwise.
    pub name: Vec<u8>,
}

/// The order `sort` puts two found files in; ties, and no sort, in the
/// listing's own order.
pub fn found_order(sort: Option<Sort>, (a, at): (&Path, &Placed), (b, bt): (&Path, &Placed)) -> Ordering {
    let order = match sort {
        None => Ordering::Equal,
        // By the bytes made for it, which is quicker and the same.
        Some(Sort::Name | Sort::Filename | Sort::Dirname) if !at.name.is_empty() && !bt.name.is_empty() => at.name.cmp(&bt.name),
        Some(Sort::Name) => natural_cmp_bytes(a.as_os_str().as_encoded_bytes(), b.as_os_str().as_encoded_bytes()),
        Some(Sort::Filename) => natural_cmp_bytes(name_bytes(a), name_bytes(b)),
        Some(Sort::Dirname) => {
            let (pa, pb) = (a.parent().unwrap_or(a), b.parent().unwrap_or(b));
            natural_cmp_bytes(pa.as_os_str().as_encoded_bytes(), pb.as_os_str().as_encoded_bytes())
                .then_with(|| natural_cmp_bytes(name_bytes(a), name_bytes(b)))
        }
        Some(Sort::Newest | Sort::Largest) => bt.key.cmp(&at.key),
        Some(Sort::Oldest | Sort::Smallest) => at.key.cmp(&bt.key),
    };
    order.then_with(|| at.rank.cmp(&bt.rank))
}

/// Where a file not found by the scan goes among those that were: by its
/// time or size, read now, and after them in the listing.
pub fn placed_now(path: &Path, sort: Option<Sort>) -> Placed {
    Placed { rank: vec![u32::MAX], key: sort_key(sort, || std::fs::metadata(path).ok()), name: name_key(sort, path) }
}

/// What a file is put in order by when that is its time or size: its
/// time in nanoseconds, or its size in bytes.
fn sort_key(sort: Option<Sort>, metadata: impl FnOnce() -> Option<std::fs::Metadata>) -> u64 {
    match sort {
        Some(Sort::Newest | Sort::Oldest) => metadata()
            .and_then(|m| m.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos() as u64),
        Some(Sort::Largest | Sort::Smallest) => metadata().map_or(0, |m| m.len()),
        _ => 0,
    }
}

/// A folder waiting to be read, and how soon: by where it falls in the
/// listing, or, when the order is by time, by when the folder last had a
/// file come or go, which is where the newest (or oldest) files likely are.
struct Waiting {
    dir: PathBuf,
    rank: Vec<u32>,
    soon: u64,
}

impl PartialEq for Waiting {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Waiting {}
impl PartialOrd for Waiting {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Waiting {
    /// The greatest is read first: the soonest, then the earliest listed.
    fn cmp(&self, other: &Self) -> Ordering {
        self.soon.cmp(&other.soon).then_with(|| other.rank.cmp(&self.rank))
    }
}

/// How many folders are read at once. On a disk in the machine a few do;
/// on a NAS each read waits on the network, and the more there are under
/// way the less of that waiting there is.
const READERS: usize = 16;

/// Lists what the command line names as `collect` does, on threads of its
/// own, each folder's files sent as soon as it has been read. The folders
/// most likely to hold what comes first are read first. The receiver is
/// closed once all has been listed.
pub fn scan(args: &[PathBuf], listing: &Listing) -> std::sync::mpsc::Receiver<Vec<Found>> {
    use std::collections::BinaryHeap;
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    let (sender, receiver) = mpsc::channel();
    let sort = listing.sort.filter(|_| !listing.randomize);
    let (recursive, reverse, only) = (listing.recursive, listing.reverse, listing.only);
    // By time, the folders changed latest go first, or for the oldest, last.
    let soon = move |dir: &Path| -> u64 {
        match sort {
            Some(Sort::Newest | Sort::Oldest) => {
                let time = sort_key(Some(Sort::Newest), || std::fs::metadata(dir).ok());
                if (sort == Some(Sort::Newest)) != reverse { time } else { u64::MAX - time }
            }
            _ => 0,
        }
    };

    // What is named itself, and the file list, at once; the folders to read.
    let mut named = Vec::new();
    let mut heap = BinaryHeap::new();
    // A playlist: its files, and the folders among them to be read, each
    // where its line has it.
    let take = |found: lists::List, place: u32, named: &mut Vec<(PathBuf, Vec<u32>)>, heap: &mut BinaryHeap<Waiting>| {
        for (at, path) in found.paths.into_iter().enumerate() {
            let rank = vec![place, at as u32];
            match line_kind(&path) {
                Line::File if of_kind(&path, only) => named.push((path, rank)),
                Line::Folder => heap.push(Waiting { soon: soon(&path), dir: path, rank }),
                _ => {}
            }
        }
    };
    if let Some(list) = &listing.filelist {
        match lists::read(list) {
            Ok(found) => take(found, 0, &mut named, &mut heap),
            Err(error) => eprintln!("jog: cannot read file list {}: {error}", list.display()),
        }
    }
    let here = [PathBuf::from(".")];
    let args = if args.is_empty() && listing.filelist.is_none() { &here[..] } else { args };
    for (at, arg) in args.iter().enumerate() {
        if arg.is_dir() {
            heap.push(Waiting { dir: arg.clone(), rank: vec![at as u32 + 1], soon: soon(arg) });
        } else if let Some(found) = list_named(arg) {
            take(found, at as u32 + 1, &mut named, &mut heap);
        } else if is_url(arg) {
            // A web address, fetched or streamed when it is shown.
            named.push((arg.clone(), vec![at as u32 + 1]));
        } else if arg.exists() && !of_kind(arg, listing.only) {
            // Named, but not of the kind asked for.
        } else if arg.exists() {
            named.push((arg.clone(), vec![at as u32 + 1]));
        } else {
            eprintln!("jog: {}: no such file or folder", arg.display());
        }
    }
    let named: Vec<Found> = named.into_iter().map(|(path, rank)| Found { placed: Placed { key: sort_key(sort, || std::fs::metadata(&path).ok()), name: name_key(sort, &path), rank }, path }).collect();
    if !named.is_empty() {
        let _ = sender.send(named);
    }

    // The folders still to read, and how many are being read: when there
    // are none of either, all is listed.
    let reader_count = if recursive {
        READERS
    } else {
        heap.len().min(READERS)
    };
    let work = Arc::new((Mutex::new((heap, 0usize)), Condvar::new()));
    let delay = std::env::var("JOG_SCAN_DELAY_MS").ok().and_then(|ms| ms.parse().ok()).map(std::time::Duration::from_millis);
    for _ in 0..reader_count {
        let (work, sender) = (work.clone(), sender.clone());
        std::thread::spawn(move || loop {
            let (lock, wake) = &*work;
            let Ok(mut state) = lock.lock() else { return };
            let job = loop {
                if let Some(job) = state.0.pop() {
                    state.1 += 1;
                    break job;
                }
                if state.1 == 0 {
                    // Nothing waiting and no one reading: done.
                    wake.notify_all();
                    return;
                }
                let Ok(next) = wake.wait(state) else { return };
                state = next;
            };
            drop(state);
            // A stand-in for a slow disk, in tests.
            if let Some(delay) = delay {
                std::thread::sleep(delay);
            }
            let (files, subdirs) = read_folder(&job.dir, recursive, sort, only);
            let found: Vec<Found> = files
                .into_iter()
                .enumerate()
                .map(|(at, (path, key))| Found { placed: Placed { rank: [&job.rank[..], &[0, at as u32]].concat(), key, name: name_key(sort, &path) }, path })
                .collect();
            let sent = found.is_empty() || sender.send(found).is_ok();
            // Compute directory metadata (`soon`) BEFORE taking the shared
            // work-queue mutex so 16 reader threads never serialize on stat() syscalls.
            let next_dirs: Vec<Waiting> = if sent {
                subdirs
                    .into_iter()
                    .enumerate()
                    .map(|(at, dir)| {
                        let soon = soon(&dir);
                        Waiting { dir, rank: [&job.rank[..], &[at as u32 + 1]].concat(), soon }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let Ok(mut state) = lock.lock() else { return };
            if sent {
                for waiting in next_dirs {
                    state.0.push(waiting);
                }
            } else {
                // No one is listening any more.
                state.0.clear();
            }
            state.1 -= 1;
            wake.notify_all();
        });
    }
    receiver
}

/// A listing still going on: the files to come, and those had so far, in
/// the order the list has them.
pub struct Scan {
    pub receiver: std::sync::mpsc::Receiver<Vec<Found>>,
    pub known: Vec<Found>,
}

/// How long, once the first files are found, the scan has to find any that
/// come before them, before they are shown.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(100);

/// The first files of the listing, in order, as soon as there are some;
/// and the scan, if it is not done yet, to bring in the rest.
pub fn first_found(args: &[PathBuf], listing: &Listing) -> (Playlist, Option<Scan>) {
    // Fast path for the common case: a single non-recursive folder (or current
    // dir) needs no 16-thread pool, channel, or condvar machinery on startup.
    if !listing.recursive
        && listing.filelist.is_none()
        && args.len() <= 1
        && std::env::var_os("JOG_SCAN_DELAY_MS").is_none()
    {
        let here = PathBuf::from(".");
        let target = args.first().unwrap_or(&here);
        if target.is_dir() {
            let sort = listing.sort.filter(|_| !listing.randomize);
            let (raw_files, _) = read_folder(target, false, sort, listing.only);
            let mut files: Vec<PathBuf> = match sort {
                None => raw_files.into_iter().map(|(path, _)| path).collect(),
                Some(Sort::Newest | Sort::Largest) => {
                    let mut raw = raw_files;
                    raw.sort_by(|a, b| b.1.cmp(&a.1));
                    raw.into_iter().map(|(path, _)| path).collect()
                }
                Some(Sort::Oldest | Sort::Smallest) => {
                    let mut raw = raw_files;
                    raw.sort_by(|a, b| a.1.cmp(&b.1));
                    raw.into_iter().map(|(path, _)| path).collect()
                }
                Some(Sort::Name | Sort::Filename | Sort::Dirname) => {
                    // `read_folder` already sorted files in natural filename order
                    // within this single folder, which matches Name/Filename/Dirname.
                    raw_files.into_iter().map(|(path, _)| path).collect()
                }
            };
            if listing.randomize {
                Rng::from_clock().shuffle(&mut files);
            } else if listing.reverse {
                files.reverse();
            }
            return (Playlist { files, start: 0 }, None);
        }
    }

    use std::sync::mpsc::RecvTimeoutError;
    let receiver = scan(args, listing);
    let mut known = Vec::new();
    // However long the first take; then a moment more.
    let mut done = match receiver.recv() {
        Ok(batch) => {
            known.extend(batch);
            false
        }
        Err(_) => true,
    };
    let until = std::time::Instant::now() + SETTLE;
    while !done {
        match receiver.recv_timeout(until.saturating_duration_since(std::time::Instant::now())) {
            Ok(batch) => known.extend(batch),
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => done = true,
        }
    }
    if listing.randomize {
        Rng::from_clock().shuffle(&mut known);
    } else {
        let sort = listing.sort;
        known.sort_by(|a, b| found_order(sort, (&a.path, &a.placed), (&b.path, &b.placed)));
        if listing.reverse {
            known.reverse();
        }
    }
    let files = known.iter().map(|found| found.path.clone()).collect();
    (Playlist { files, start: 0 }, (!done).then_some(Scan { receiver, known }))
}

/// Fast single-pass classification of a directory entry's filename extension
/// without constructing a full `PathBuf` or checking `is_url`.
#[inline]
fn classify_file_name(name: &std::ffi::OsStr) -> ExtKind {
    let bytes = name.as_encoded_bytes();
    let Some(dot) = bytes.iter().rposition(|&b| b == b'.') else {
        return ExtKind::Other;
    };
    if dot == 0 {
        return ExtKind::Other;
    }
    let ext = &bytes[dot + 1..];
    match std::str::from_utf8(ext) {
        Ok(s) => classify_ext(s),
        Err(_) => ExtKind::Other,
    }
}

#[inline]
fn kind_matches_only(kind: ExtKind, only: Option<Only>) -> bool {
    kind != ExtKind::Other
        && match only {
            None => true,
            Some(Only::Videos) => kind == ExtKind::Video,
            Some(Only::Audio) => kind == ExtKind::Audio,
            Some(Only::Pictures) => kind != ExtKind::Video && kind != ExtKind::Audio,
        }
}

/// The pictures and videos of one folder in natural order, each with its
/// time or size if `sort` is by that, and its subfolders in natural order.
fn read_folder(dir: &Path, recursive: bool, sort: Option<Sort>, only: Option<Only>) -> (Vec<(PathBuf, u64)>, Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        eprintln!("jog: cannot read directory {}", dir.display());
        return (Vec::new(), Vec::new());
    };
    let (mut files, mut subdirs) = (Vec::new(), Vec::new());
    let need_stat_key = matches!(sort, Some(Sort::Newest | Sort::Oldest | Sort::Largest | Sort::Smallest));
    for entry in entries.flatten() {
        let name = entry.file_name();
        if recursive {
            let kind = entry.file_type().ok();
            let linked = kind.is_none_or(|kind| kind.is_symlink());
            let is_dir = if linked { entry.path().is_dir() } else { kind.is_some_and(|kind| kind.is_dir()) };
            if is_dir {
                subdirs.push(entry.path());
                continue;
            }
            if kind_matches_only(classify_file_name(&name), only) {
                let path = entry.path();
                let key = if need_stat_key {
                    sort_key(sort, || if linked { std::fs::metadata(&path).ok() } else { entry.metadata().ok() })
                } else {
                    0
                };
                files.push((path, key));
            }
        } else if kind_matches_only(classify_file_name(&name), only) {
            let path = entry.path();
            let key = if need_stat_key {
                let linked = entry.file_type().ok().is_none_or(|kind| kind.is_symlink());
                sort_key(sort, || if linked { std::fs::metadata(&path).ok() } else { entry.metadata().ok() })
            } else {
                0
            };
            files.push((path, key));
        }
    }
    files.sort_by(|a, b| natural_cmp_bytes(name_bytes(&a.0), name_bytes(&b.0)));
    subdirs.sort_by(|a, b| natural_cmp_bytes(name_bytes(a), name_bytes(b)));
    (files, subdirs)
}

/// Appends the images in `dir` in natural order, subdirectories last.
fn list_dir(dir: &Path, recursive: bool, only: Option<Only>, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        eprintln!("jog: cannot read directory {}", dir.display());
        return;
    };
    let mut images = Vec::new();
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if recursive {
            let is_dir = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => entry.path().is_dir(),
                Ok(kind) => kind.is_dir(),
                Err(_) => entry.path().is_dir(),
            };
            if is_dir {
                subdirs.push(entry.path());
                continue;
            }
        }
        if kind_matches_only(classify_file_name(&name), only) {
            images.push(entry.path());
        }
    }
    images.sort_by(|a, b| natural_cmp_bytes(name_bytes(a), name_bytes(b)));
    subdirs.sort_by(|a, b| natural_cmp_bytes(name_bytes(a), name_bytes(b)));
    files.extend(images);
    if subdirs.len() >= 2 {
        // Read sibling subtrees concurrently on rayon, preserving exact listing order.
        use rayon::prelude::*;
        let nested: Vec<Vec<PathBuf>> = subdirs
            .par_iter()
            .map(|subdir| {
                let mut part = Vec::new();
                list_dir(subdir, recursive, only, &mut part);
                part
            })
            .collect();
        for part in nested {
            files.extend(part);
        }
    } else {
        for subdir in subdirs {
            list_dir(&subdir, recursive, only, files);
        }
    }
}

#[inline]
fn name_bytes(path: &Path) -> &[u8] {
    path.file_name().unwrap_or_default().as_encoded_bytes()
}

fn sort_files(files: &mut [PathBuf], sort: Sort) {
    let mut order: Vec<usize> = (0..files.len()).collect();
    sort_ids(&mut order, files, sort);
    let sorted: Vec<PathBuf> = order.into_iter().map(|at| std::mem::take(&mut files[at])).collect();
    files.iter_mut().zip(sorted).for_each(|(slot, file)| *slot = file);
}

/// Puts file ids in order, `files` being the path of each id.
pub fn sort_ids(ids: &mut [usize], files: &[PathBuf], sort: Sort) {
    let path = |id: &usize| files[*id].as_path();
    match sort {
        Sort::Name | Sort::Filename | Sort::Dirname if ids.len() > 64 => {
            ids.sort_by_cached_key(|id| name_key(Some(sort), path(id)));
        }
        Sort::Name => ids.sort_by(|a, b| natural_cmp_bytes(path(a).as_os_str().as_encoded_bytes(), path(b).as_os_str().as_encoded_bytes())),
        Sort::Filename => ids.sort_by(|a, b| natural_cmp_bytes(name_bytes(path(a)), name_bytes(path(b)))),
        Sort::Dirname => ids.sort_by(|a, b| {
            let (a_path, b_path) = (path(a), path(b));
            let (da, db) = (a_path.parent().unwrap_or(a_path), b_path.parent().unwrap_or(b_path));
            natural_cmp_bytes(da.as_os_str().as_encoded_bytes(), db.as_os_str().as_encoded_bytes())
                .then_with(|| natural_cmp_bytes(name_bytes(a_path), name_bytes(b_path)))
        }),
        // By when it was last changed, or by how large it is, either way.
        // Parallelize metadata syscalls for large lists.
        Sort::Newest | Sort::Oldest if ids.len() >= 128 => {
            use rayon::prelude::*;
            let rev = sort == Sort::Newest;
            let mut keyed: Vec<(usize, Option<std::time::SystemTime>)> = ids
                .par_iter()
                .map(|&id| (id, std::fs::metadata(&files[id]).and_then(|m| m.modified()).ok()))
                .collect();
            if rev {
                keyed.sort_by(|a, b| b.1.cmp(&a.1));
            } else {
                keyed.sort_by(|a, b| a.1.cmp(&b.1));
            }
            for (slot, (id, _)) in ids.iter_mut().zip(keyed) {
                *slot = id;
            }
        }
        Sort::Smallest | Sort::Largest if ids.len() >= 128 => {
            use rayon::prelude::*;
            let rev = sort == Sort::Largest;
            let mut keyed: Vec<(usize, u64)> = ids
                .par_iter()
                .map(|&id| (id, std::fs::metadata(&files[id]).map_or(0, |m| m.len())))
                .collect();
            if rev {
                keyed.sort_by(|a, b| b.1.cmp(&a.1));
            } else {
                keyed.sort_by(|a, b| a.1.cmp(&b.1));
            }
            for (slot, (id, _)) in ids.iter_mut().zip(keyed) {
                *slot = id;
            }
        }
        Sort::Newest => ids.sort_by_cached_key(|item| std::cmp::Reverse(std::fs::metadata(path(item)).and_then(|m| m.modified()).ok())),
        Sort::Oldest => ids.sort_by_cached_key(|item| std::fs::metadata(path(item)).and_then(|m| m.modified()).ok()),
        Sort::Smallest => ids.sort_by_cached_key(|item| std::fs::metadata(path(item)).map_or(0, |m| m.len())),
        Sort::Largest => ids.sort_by_cached_key(|item| std::cmp::Reverse(std::fs::metadata(path(item)).map_or(0, |m| m.len()))),
    }
}

/// Case-insensitive ordering that compares digit runs numerically, so
/// `img2` sorts before `img10`. Zero-allocation byte comparison.
#[inline]
fn natural_cmp_bytes(a: &[u8], b: &[u8]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (ei, ej) = (digits_end(a, i), digits_end(b, j));
            let (da, db) = (trim_zeros(&a[i..ei]), trim_zeros(&b[j..ej]));
            let ord = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
            if ord != Ordering::Equal {
                return ord;
            }
            (i, j) = (ei, ej);
        } else {
            let ord = a[i].to_ascii_lowercase().cmp(&b[j].to_ascii_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j)).then_with(|| a.cmp(b))
}

#[cfg(test)]
fn natural_cmp(a: &str, b: &str) -> Ordering {
    natural_cmp_bytes(a.as_bytes(), b.as_bytes())
}

/// Bytes that, compared as they are, put strings in the order `natural_cmp`
/// does: lower case, and each run of digits its length then its digits, so
/// that a longer number comes later. Made once, they spare the many
/// comparisons of a sort working their way through long paths each time.
fn natural_key_bytes(s: &[u8], out: &mut Vec<u8>) {
    out.reserve(s.len() * 2 + 4);
    let mut i = 0;
    while i < s.len() {
        if s[i].is_ascii_digit() {
            let end = digits_end(s, i);
            let digits = trim_zeros(&s[i..end]);
            // A digit's own range, so that against what is not a digit it
            // falls where a digit would; up to nine digits said in it, and
            // more in a byte after.
            if digits.len() < 9 {
                out.push(b'0' + digits.len() as u8);
            } else {
                out.extend([b'9', digits.len().min(255) as u8]);
            }
            out.extend_from_slice(digits);
            i = end;
        } else {
            out.push(s[i].to_ascii_lowercase());
            i += 1;
        }
    }
    // Alike that far, the shorter first, then as they are spelled.
    out.push(0);
    out.extend_from_slice(s);
    out.push(0);
}

#[cfg(test)]
fn natural_key(s: &str, out: &mut Vec<u8>) {
    natural_key_bytes(s.as_bytes(), out);
}

/// What `sort` puts a file in order by when that is its name or path.
fn name_key(sort: Option<Sort>, path: &Path) -> Vec<u8> {
    let mut key = Vec::new();
    match sort {
        Some(Sort::Name) => natural_key_bytes(path.as_os_str().as_encoded_bytes(), &mut key),
        Some(Sort::Filename) => natural_key_bytes(name_bytes(path), &mut key),
        Some(Sort::Dirname) => {
            natural_key_bytes(path.parent().unwrap_or(path).as_os_str().as_encoded_bytes(), &mut key);
            natural_key_bytes(name_bytes(path), &mut key);
        }
        _ => {}
    }
    key
}

fn digits_end(s: &[u8], from: usize) -> usize {
    s[from..].iter().position(|c| !c.is_ascii_digit()).map_or(s.len(), |n| from + n)
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let zeros = digits.iter().take_while(|&&c| c == b'0').count();
    &digits[zeros.min(digits.len() - 1)..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_addresses_go_by_the_end_of_their_path() {
        let url = |text: &str| PathBuf::from(text);
        assert!(is_url(&url("https://example.com/a.jpg")) && is_url(&url("http://example.com/")));
        assert!(!is_url(&url("photos/https.jpg")));
        // A picture or a video, whatever follows its name.
        assert!(has_ext(&url("https://i.example.com/photo.JPG?w=800#top"), RASTER_EXTS));
        assert!(is_video(&url("https://cdn.example.com/v/clip.mp4?token=x.y")));
        assert!(!is_video(&url("https://i.example.com/photo.png")));
        // A page: a video for the player's yt-dlp hook to find.
        assert!(is_video(&url("https://www.youtube.com/watch?v=aqz-KE-bpKQ")));
        assert!(is_video(&url("https://www.reddit.com/r/videos/comments/abc/some.title/")));
        assert!(is_video(&url("https://example.com")));
        // What a web address is goes by its first bytes, once looked at:
        // a picture whatever its name, a page for the player.
        assert!(kind_of_bytes(b"\xFF\xD8\xFF\xE0rest") == ExtKind::Raster);
        assert!(kind_of_bytes(b"<!doctype html><html>") == ExtKind::Video);
        assert!(kind_of_bytes(b"") == ExtKind::Video);
        let twitter = url("https://pbs.twimg.com/media/HZGV6OnWMAAZAN2?format=jpg&name=large");
        assert!(is_video(&twitter));
        PROBED.lock().unwrap().get_or_insert_with(Default::default).insert(twitter.clone(), kind_of_bytes(b"\xFF\xD8\xFF\xE0"));
        assert!(!is_video(&twitter));
    }

    #[test]
    fn the_scan_lists_what_the_walk_does_in_its_order() {
        let dir = std::env::temp_dir().join(format!("jog-scan-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (at, file) in ["b/2.jpg", "b/10.png", "a.jpg", "b/c/z.mp4", "b/c/a.gif", "d/x.jpg", "d/notes.txt", "e/f/g/deep.webp", "b1.png"].iter().enumerate() {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![0u8; at * 10 + 1]).unwrap();
            // Each a second older than the one before it.
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(at as u64 * 60);
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(when).unwrap();
        }
        let args = [dir.clone()];
        for sort in [None, Some(Sort::Name), Some(Sort::Filename), Some(Sort::Dirname), Some(Sort::Newest), Some(Sort::Oldest), Some(Sort::Largest)] {
            for (recursive, reverse) in [(true, false), (true, true), (false, false)] {
                let listing = Listing { recursive, sort, reverse, ..Listing::default() };
                let walked = collect(&args, &listing).files;
                let (playlist, rest) = first_found(&args, &listing);
                assert!(rest.is_none(), "a small folder is listed whole before it is shown");
                assert_eq!(playlist.files, walked, "{sort:?} recursive {recursive} reverse {reverse}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn natural_keys_compare_as_natural_order_does() {
        // Random names from letters of both cases, digits with leading
        // zeros and long runs, and what comes between them.
        let mut rng = Rng::from_clock();
        let letters: Vec<char> = "aAbZz0012789._-/ é".chars().collect();
        let names: Vec<String> = (0..3000)
            .map(|_| {
                let length = rng.below(14);
                let mut name: String = (0..length).map(|_| letters[rng.below(letters.len())]).collect();
                if rng.below(5) == 0 {
                    name.push_str(&"7".repeat(rng.below(14)));
                }
                name
            })
            .collect();
        let key = |s: &str| {
            let mut key = Vec::new();
            natural_key(s, &mut key);
            key
        };
        let keys: Vec<Vec<u8>> = names.iter().map(|name| key(name)).collect();
        for _ in 0..200_000 {
            let (a, b) = (rng.below(names.len()), rng.below(names.len()));
            assert_eq!(keys[a].cmp(&keys[b]), natural_cmp(&names[a], &names[b]), "{:?} {:?}", names[a], names[b]);
        }
    }

    #[test]
    fn natural_order() {
        let mut names = vec!["img10.jpg", "IMG2.jpg", "img1.jpg", "a.png", "img002b.jpg", "img02.jpg"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["a.png", "img1.jpg", "IMG2.jpg", "img02.jpg", "img002b.jpg", "img10.jpg"]);
    }

    #[test]
    fn sounds_play_as_videos_and_are_listed_apart() {
        let path = |name: &str| PathBuf::from(name);
        for name in ["a.wav", "b.MP3", "c.flac", "d.m4a", "e.ogg", "f.opus", "g.aiff", "h.mka", "https://x.com/song.mp3?dl=1"] {
            assert!(is_audio(&path(name)) && is_video(&path(name)), "{name}");
        }
        for name in ["a.jp2", "b.pcx", "c.sgi", "d.xbm", "e.xpm", "f.cur"] {
            assert!(needs_ffmpeg(&path(name)), "{name}");
        }
        for name in ["a.m2v", "b.dv", "c.MOD", "d.tod", "e.nut", "f.ivf", "g.mk3d"] {
            assert!(is_video(&path(name)) && !is_audio(&path(name)), "{name}");
        }
        assert!(is_heif(&path("a.avifs")) && is_known(&path("b.apng")) && is_known(&path("c.dib")));
        assert!(of_kind(&path("a.wav"), Some(Only::Audio)) && !of_kind(&path("a.mp4"), Some(Only::Audio)));
        assert!(!of_kind(&path("a.wav"), Some(Only::Videos)) && !of_kind(&path("a.wav"), Some(Only::Pictures)));
        assert!(kind_matches_only(ExtKind::Audio, Some(Only::Audio)) && !kind_matches_only(ExtKind::Audio, Some(Only::Videos)));
    }
}

/// What format an image file is, by its first bytes and, for camera RAW
/// files, which share TIFF's, by its ending: a short name for a badge.
pub fn format_name(path: &Path) -> Option<String> {
    if is_raw(path) {
        let ending = path.extension()?.to_str()?.to_uppercase();
        return Some(format!("RAW {ending}"));
    }
    Some(sniff_file(path)?.to_string())
}

/// The format named by a file's first bytes, which RAW files share with
/// TIFF; `format_name` tells those apart.
pub fn sniff_file(path: &Path) -> Option<&'static str> {
    use std::io::Read;
    let mut head = [0u8; 48];
    // Not over the network: a web address goes by its extension.
    if is_url(path) {
        return None;
    }
    let read = std::fs::File::open(path).and_then(|mut file| file.read(&mut head)).ok()?;
    sniff(&head[..read])
}

pub fn sniff(head: &[u8]) -> Option<&'static str> {
    let brand_is = |brands: &[&[u8; 4]]| {
        // The major brand, then the compatible ones, in the ftyp box.
        let size = u32::from_be_bytes(head.get(..4)?.try_into().ok()?) as usize;
        let major = head.get(8..12)?;
        let compat = head.get(16..size.min(head.len()))?;
        let mut iter = std::iter::once(major).chain(compat.chunks(4));
        Some(iter.any(|brand| brands.iter().any(|wanted| brand == *wanted)))
    };
    Some(match head {
        [0xFF, 0xD8, 0xFF, ..] => "JPEG",
        [0x89, b'P', b'N', b'G', ..] => "PNG",
        [b'G', b'I', b'F', b'8', ..] => "GIF",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "WebP",
        [0xFF, 0x0A, ..] | [0, 0, 0, 0x0C, b'J', b'X', b'L', b' ', ..] => "JPEG XL",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => {
            if brand_is(&[b"avif", b"avis"])? {
                "AVIF"
            } else if brand_is(&[b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx"])? {
                "HEIC"
            } else if brand_is(&[b"mif1", b"msf1"])? {
                "HEIF"
            } else {
                return None;
            }
        }
        [b'I', b'I', 0x2A, 0, ..] | [b'M', b'M', 0, 0x2A, ..] => "TIFF",
        [b'B', b'M', ..] => "BMP",
        [b'q', b'o', b'i', b'f', ..] => "QOI",
        [0x76, 0x2F, 0x31, 0x01, ..] => "EXR",
        [b'8', b'B', b'P', b'S', ..] => "PSD",
        [b'#', b'?', b'R', b'A', ..] | [b'#', b'?', b'R', b'G', ..] => "HDR",
        [b'D', b'D', b'S', b' ', ..] => "DDS",
        [0, 0, 1, 0, ..] => "ICO",
        [b'P', b'1'..=b'7', ..] => "PNM",
        _ if head.starts_with(b"<?xml") || head.starts_with(b"<svg") => "SVG",
        _ => return None,
    })
}

#[cfg(test)]
mod format_tests {
    use super::*;

    #[test]
    fn formats_are_told_by_their_first_bytes() {
        assert_eq!(sniff(b"\xFF\xD8\xFF\xE1rest"), Some("JPEG"));
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n"), Some("PNG"));
        assert_eq!(sniff(b"\x00\x00\x00\x1cftypavif\x00\x00\x00\x00avifmif1miaf"), Some("AVIF"));
        assert_eq!(sniff(b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00mif1heic"), Some("HEIC"));
        // A HEIF whose major brand is the general one, with AVIF among the rest.
        assert_eq!(sniff(b"\x00\x00\x00\x1cftypmif1\x00\x00\x00\x00mif1avifmiaf"), Some("AVIF"));
        assert_eq!(sniff(b"\xFF\x0A\xFA"), Some("JPEG XL"));
        assert_eq!(sniff(b"\x00\x00\x00\x0cJXL \r\n\x87\n"), Some("JPEG XL"));
        assert_eq!(sniff(b"RIFF\x00\x00\x00\x00WEBPVP8 "), Some("WebP"));
        assert_eq!(sniff(b"nothing known"), None);
    }
}
