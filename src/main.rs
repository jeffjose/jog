mod annotate;
mod lettering;
mod app;
mod boxes;
mod carried;
mod commands;
mod convert;
mod decode;
mod files;
mod frame;
mod heif;
mod hdrmeta;
mod info;
mod history;
mod lists;
mod loader;
mod meta;
mod mpv;
mod ops;
mod picmeta;
mod pngfast;
mod colorinfo;
mod options;
mod positions;
mod render;
mod rng;
mod scenes;
mod scopes;
mod screen;
mod search;
mod remote;
mod serve;
mod sessions;
mod shellpaths;
mod seen;
mod story;
mod trailer;
mod transcode;
mod thumb;
mod triage;
mod ultrahdr;
mod ui;
mod view;
mod x11;

use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

use winit::event_loop::{EventLoop, EventLoopProxy};

use app::{App, Event};
use loader::Loader;
use options::{ConvertTo, Parsed};

/// jog's version and the commit it was built from: `0.1.0-abc1234`, with
/// `-dirty` when the tree had changes not committed. Just the version where
/// it was built without git.
pub fn version() -> String {
    // Unset where git could not be asked, or vergen's stand-in.
    let Some(sha) = option_env!("VERGEN_GIT_SHA").filter(|sha| !sha.is_empty() && !sha.contains("VERGEN")) else {
        return env!("CARGO_PKG_VERSION").to_string();
    };
    let dirty = if option_env!("VERGEN_GIT_DIRTY") == Some("true") { "-dirty" } else { "" };
    format!("{}-{sha}{dirty}", env!("CARGO_PKG_VERSION"))
}

fn main() -> ExitCode {
    if let Some(first) = std::env::args_os().nth(1) {
        // Started by jog itself to run a video player in a process of its own:
        // that, and nothing else.
        if first == mpv::PLAYER_ARG {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return mpv::player_main(&args);
        }
        // Started over ssh by a jog on another machine, to make thumbnails of
        // the files here: that, and nothing else.
        if first == serve::SERVE_ARG {
            return serve::serve_main();
        }
        // Asked by another program for a thumbnail (jot's card for a path):
        // that, and nothing else.
        if first == thumb::THUMB_ARG {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return thumb::thumb_main(&args);
        }
        // Left by a jog that quit, to unmount a host once it has gone unused.
        if first == remote::LINGER_ARG {
            return remote::linger_main(&std::env::args().nth(2).unwrap_or_default());
        }
    }
    let mut options = match options::parse(std::env::args_os().skip(1)) {
        Ok(Parsed::Run(options)) => *options,
        Ok(Parsed::Help(topic)) => match options::help(topic.as_deref()) {
            Some(text) => {
                println!("{text}");
                return ExitCode::SUCCESS;
            }
            None => {
                let names: Vec<&str> = options::TOPICS.iter().map(|(name, ..)| *name).collect();
                eprintln!("jog: no help on {}; there is: {}", topic.unwrap_or_default(), names.join(", "));
                return ExitCode::FAILURE;
            }
        },
        Ok(Parsed::Version) => {
            println!("jog {}", version());
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("jog: {error}\nTry 'jog --help' for the options.");
            return ExitCode::from(2);
        }
    };
    // What was saved from the Convert panel is the latest word on it.
    options.convert.load_saved();

    // The sessions of the folder jog is started in: one of them picked up
    // in place of what was named to open.
    let mut cwd = std::env::current_dir().unwrap_or_default();
    if options.session {
        // One asked for by its id is that one, whichever folder it is of:
        // a single word after --resume that is no file or folder.
        let asked: Option<String> = match options.paths.as_slice() {
            [only] if options.session && !only.exists() => Some(only.to_string_lossy().into_owned()),
            _ => None,
        };
        let by_id = asked.as_deref().map(sessions::by_id);
        if let Some(None) = by_id {
            eprintln!("jog: there is no session with the id {}", asked.unwrap_or_default());
            return ExitCode::FAILURE;
        }
        let named = by_id.flatten();
        // With --all, every folder's sessions, not only this one's.
        let all = || if options.all_sessions { sessions::everywhere() } else { sessions::here(&cwd) };
        let found = named.clone().map_or_else(all, |session| vec![session]);
        let Some(latest) = found.first() else {
            match options.all_sessions {
                true => eprintln!("jog: there is no session to resume"),
                false => eprintln!("jog: there is no session of this folder to resume (--all for any folder's)"),
            }
            return ExitCode::FAILURE;
        };
        // The latest is opened either way; with others to choose from,
        // and no word that it is the one, they are shown over it.
        options.paths = latest.paths.clone();
        options.listing.recursive = latest.recursive;
        options.listing.sort = latest.sort;
        options.listing.reverse = latest.reverse;
        options.listing.filelist = latest.filelist.clone();
        options.listing.start_at = Some(latest.file.clone());
        options.filter = latest.filter.clone();
        options.begin_at = Some(latest.seconds).filter(|seconds| *seconds >= 1.0);
        // It stays the session it was, of the folder it was of, when it
        // is kept again on quitting.
        options.session_id = Some(latest.id.clone());
        cwd = latest.cwd.clone();
        if !options.continue_latest && found.len() > 1 {
            options.sessions = found;
        }
    }

    // Debugging, each player keeps a timed log of its own, this run's
    // alone: what a slow start goes on. Set before any thread starts, for
    // the players' processes to take it up.
    if (options.debug || options.verbose) && std::env::var_os("JOG_MPV_LOG").is_none() {
        if let Some(folder) = positions::state_dir().map(|dir| dir.join("player-logs")) {
            let _ = std::fs::remove_dir_all(&folder);
            if std::fs::create_dir_all(&folder).is_ok() {
                eprintln!("jog: player logs in {}", folder.display());
                std::env::set_var("JOG_MPV_LOG", &folder);
            }
        }
    }

    // `skyfall:.` is this folder on skyfall: the host mounted, and the
    // path the local one that is it. Unmounted on the way out, unless
    // another jog is in it too.
    let _release = remote::Release;
    serve::set_debug(options.debug);
    // `-`: the paths are piped in; or, with nothing piped, those on the
    // clipboard.
    if options.paths.iter().any(|path| path.as_os_str() == "-") {
        use std::io::IsTerminal;
        let pasted = std::io::stdin().is_terminal();
        let named = if pasted {
            Ok(ops::clipboard().map(|text| lists::from_text(text.as_bytes())).unwrap_or_default())
        } else {
            lists::from_stdin()
        };
        match named {
            Ok(named) => {
                let at = options.paths.iter().position(|path| path.as_os_str() == "-").unwrap_or(0);
                options.paths.retain(|path| path.as_os_str() != "-");
                options.paths.splice(at..at, named);
            }
            Err(error) => eprintln!("jog: cannot read the paths piped in: {error}"),
        }
        if options.paths.is_empty() {
            eprintln!("jog: {}", if pasted { "no path or address on the clipboard" } else { "no paths piped in" });
            return ExitCode::FAILURE;
        }
    }
    let mut output = options.output_dir.take().into_iter().collect::<Vec<_>>();
    if let Err(error) = remote::open_all(&mut options.paths, &cwd).and_then(|()| remote::open_all(&mut output, &cwd)) {
        eprintln!("jog: {error}");
        return ExitCode::FAILURE;
    }
    options.output_dir = output.pop();

    let started = std::time::Instant::now();
    // A playlist named is what is open, to be saved to again: the first of
    // them, any others only read.
    if options.listing.filelist.is_none() {
        if let Some(at) = options.paths.iter().position(|path| lists::is_list(path)) {
            options.listing.filelist = Some(options.paths.remove(at));
        }
    }
    // --compare with one picture that carries the one it was made from (an
    // upscale comfyx saved): those two, the original first.
    if options.compare.is_some() && options.paths.len() == 1 && options.listing.filelist.is_none() {
        if let Some(input) = carried::extract(&options.paths[0]) {
            options.paths.insert(0, input);
        }
    }
    let mut addresses = options.paths.clone();
    if let Some(list) = &options.listing.filelist {
        for host in lists::hosts(list) {
            if let Err(error) = remote::open_all(&mut [std::path::PathBuf::from(format!("{host}:/"))], &cwd) {
                eprintln!("jog: {error}");
            }
        }
        if let Ok(found) = lists::read(list) {
            addresses.extend(found.paths);
        }
    }
    // Shown as soon as the first files are found, the rest listed on other
    // threads and coming in as they are: unless what was asked for needs
    // all of them first, as a file to start at, a filter, a conversion or
    // --info do.
    // Web addresses named: what each is, from its first bytes, before
    // anything is listed or opened.
    files::probe_urls(&addresses);
    let whole_first = options.listing.start_at.is_some() || options.filter.is_some() || options.convert_to.is_some() || options.info;
    let mut scanning = None;
    let playlist = if whole_first {
        files::collect(&options.paths, &options.listing)
    } else {
        let (found, rest) = files::first_found(&options.paths, &options.listing);
        scanning = rest;
        found
    };
    if playlist.files.is_empty() {
        // A path that is not there has been said to be missing already;
        // that is the whole of the matter.
        if options.paths.iter().all(|path| path.exists()) {
            eprintln!("jog: no images or videos to show");
        }
        return ExitCode::FAILURE;
    }
    // --info: a line on each file, and no window.
    if options.info {
        let asked = info::Asked { sort: options.info_sort.as_deref(), filters: &options.info_filters, reverse: options.listing.reverse };
        return if info::print(&playlist.files, &asked) { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    match options.convert_to {
        Some(ConvertTo::Picture(format)) => {
            let mut settings = options.convert;
            if let Some(quality) = options.convert_quality {
                settings.set_quality(format, quality);
            }
            let pictures: Vec<_> = playlist.files.iter().filter(|path| !files::is_video(path)).cloned().collect();
            if pictures.is_empty() {
                eprintln!("jog: no pictures to convert");
                return ExitCode::FAILURE;
            }
            return if convert::convert_all(&pictures, format, &settings) { ExitCode::SUCCESS } else { ExitCode::FAILURE };
        }
        Some(ConvertTo::Video(target)) => {
            let target = transcode::Target { audio: options.convert_audio.or(target.audio), ..target };
            let videos: Vec<_> = playlist.files.iter().filter(|path| files::is_video(path)).cloned().collect();
            if videos.is_empty() {
                eprintln!("jog: no videos to convert");
                return ExitCode::FAILURE;
            }
            return if transcode::transcode_all(&videos, &target, &options.convert.video) { ExitCode::SUCCESS } else { ExitCode::FAILURE };
        }
        None => {}
    }
    if options.verbose {
        let videos = playlist.files.iter().filter(|path| files::is_video(path)).count();
        let more = if scanning.is_some() { ", the rest listed meanwhile" } else { "" };
        eprintln!("jog: {} files, {videos} of them videos, listed in {:.1?}{more}", playlist.files.len(), started.elapsed());
    }
    let files = playlist.files;

    // The loader starts before the display is opened, which takes a
    // while, so that the first image is decoding meanwhile: for the
    // screen it was last shown on, which is nearly always the one it is
    // about to be. Until the event loop exists there is no one to tell of
    // a frame that is done; the window picks it up when it opens.
    let proxy_slot: Arc<OnceLock<EventLoopProxy<Event>>> = Arc::new(OnceLock::new());
    let slot = proxy_slot.clone();
    let loader = Loader::new(files.clone(), options.background, options.debug, move |job| {
        if let Some(proxy) = slot.get() {
            let _ = proxy.send_event(Event::Loaded(job));
        }
    });
    if options.debug {
        eprintln!("jog: {:>7.1?} start loader threads up", started.elapsed());
    }
    if let Some(screen) = screen::remembered().filter(|_| options.filter.is_none() && options.sessions.is_empty()) {
        let mut first = App::first_request(files.len(), playlist.start, screen, options.auto_zoom, options.hdr, loader.workers());
        // A video that plays gets no still, here as once the window is up:
        // black until the player has its first frame.
        first.wanted.retain(|id| !files.get(*id).is_some_and(|path| files::is_video(path) && mpv::crashed_on(path) != Some(mpv::Crash::Software)));
        loader.request(first);
    }

    let event_loop = match EventLoop::<Event>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            eprintln!("jog: cannot open display: {error}");
            return ExitCode::FAILURE;
        }
    };
    if options.debug {
        eprintln!("jog: {:>7.1?} start listed and display opened", started.elapsed());
    }
    let proxy = event_loop.create_proxy();
    let _ = proxy_slot.set(proxy.clone());
    // A small file can be done before then, and nothing told of it. The
    // window would find it anyway; a scripted run, which starts on being
    // told, would wait for ever. Told twice, should it finish just now,
    // is no harm.
    if loader.fitted(playlist.start).is_some() {
        let _ = proxy.send_event(Event::Loaded(loader::Job::Fitted(playlist.start)));
    }

    let (watch, filter, choosing, edit, compare) = (options.watch, options.filter.clone(), !options.sessions.is_empty(), options.edit, options.compare);
    let benchmark = options.benchmark;
    let mut app = App::new(options, files, playlist.start, loader, proxy, cwd);
    if let Some(scan) = scanning {
        app.keep_scanning(scan, started);
    }
    app.note_listed();
    if benchmark {
        app.start_benchmark(started);
    }
    if watch {
        app.set_watch(true);
    }
    // --filter narrows the list before anything is shown; with nothing
    // left there is nothing to open a window for.
    if let Some(typed) = filter {
        if !app.start_filter(&typed) {
            eprintln!("jog: nothing matches --filter '{typed}'");
            return ExitCode::FAILURE;
        }
    }
    // --edit: the first picture opens in Edit once it is loaded.
    if edit {
        app.edit_on_open();
    }
    // --compare: the two pictures, compared from the first frame.
    if compare.is_some_and(|mode| !app.compare_on_open(mode)) {
        eprintln!("jog: --compare takes two pictures");
        return ExitCode::FAILURE;
    }
    // With sessions to choose from, they are what is shown first.
    if choosing {
        app.choose_session();
    }
    // A video first: opened while the window is being made.
    app.open_first_video_early();
    let result = event_loop.run_app(&mut app);
    let leaving = std::time::Instant::now();
    app.save_session();
    app.remember_position();
    app.print_marked();
    if let Err(error) = result {
        eprintln!("jog: {error}");
        return ExitCode::FAILURE;
    }
    if app.debugging() {
        eprintln!("jog: {:>7.1?} quit, state kept", leaving.elapsed());
    }
    // Nothing is taken down on the way out: the players, the decode
    // threads and the window are the system's to reclaim, and it does so
    // at once, where closing a player that is in the middle of opening a
    // file takes it half a second, with the window standing meanwhile.
    transcode::abandon();
    quit_now()
}

/// Ends the process at once, the output written. Not by `exit`, whose
/// handlers take down the libraries loaded: the GPU decoder's, with mpv's
/// threads still in it, crashed one quit in four or so.
pub fn quit_now() -> ! {
    remote::release();
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    // SAFETY: ends the process; nothing after it runs.
    unsafe { libc::_exit(0) }
}

#[cfg(test)]
mod hdrmeta_samples {
    /// Reads every sample in a folder named by `JOG_HDR_SAMPLES`, when set,
    /// and prints what was found: a check against real files, kept out of
    /// the ordinary run of the tests.
    #[test]
    fn samples() {
        let Some(folder) = std::env::var_os("JOG_HDR_SAMPLES") else { return };
        let mut paths: Vec<_> = std::fs::read_dir(folder).unwrap().filter_map(|entry| Some(entry.ok()?.path())).collect();
        paths.sort();
        for path in paths {
            let Some(info) = crate::hdrmeta::read(&path) else { continue };
            let first = info.agtm.first().map(|t| (t.value.baseline, t.value.altr.iter().map(|a| a.headroom).collect::<Vec<_>>()));
            println!(
                "{:<46} {:?} agtm={} hdr10+={} {:?} first={:?} hdr10+target={:?}",
                path.file_name().unwrap().to_string_lossy(),
                info.badges(),
                info.agtm.len(),
                info.hdr10plus.len(),
                info.carried,
                first,
                info.hdr10plus.first().map(|t| t.value.target)
            );
        }
    }
}
