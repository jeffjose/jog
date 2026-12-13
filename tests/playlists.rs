//! Playlists, by the files they make: jog is run off-screen on one with
//! keys that change and save it, and what it wrote is read. With no display
//! to open a window on, they are passed over.

use std::path::{Path, PathBuf};
use std::process::Command;

/// A folder with pictures and a playlist of them, made afresh.
fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("jog-playlists-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pics")).unwrap();
    for (at, letter) in ["a", "b", "c", "d"].iter().enumerate() {
        image::RgbImage::from_pixel(64, 40, image::Rgb([at as u8 * 60, 90, 120])).save(dir.join(format!("pics/{letter}.png"))).unwrap();
    }
    let dir = dir.canonicalize().unwrap();
    std::fs::write(dir.join("trip.txt"), "# mine\npics/a.png\npics/b.png\npics/c.png\npics/d.png\n").unwrap();
    dir
}

/// Runs jog on `what` in the folder with these keys. None with no display.
fn run(dir: &Path, what: &str, keys: &str) -> Option<String> {
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        eprintln!("no display: passed over");
        return None;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_jog"))
        .args(["--no-animations", "--no-positions", "-w", "1000x700", what])
        .current_dir(dir)
        .env("JOG_SNAPSHOT", dir.join("out.ppm"))
        .env("JOG_SNAPSHOT_KEYS", keys)
        .env("JOG_SNAPSHOT_WAIT", "400")
        .env("JOG_CONFIG", "/dev/null")
        .env("JOG_STATE", dir.join("state"))
        .output()
        .unwrap();
    Some(format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr)))
}

fn list(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_default()
}

#[test]
fn rows_removed_and_moved_are_saved_and_undone() {
    let dir = folder("edit");
    // The first row, clicked for the list to have the keys: removed; then
    // the one that is first now two down.
    let edit = "p{Wait}{Move:150,90}{Click}{Wait}{Delete}{Alt+Down}{Alt+Down}{Wait}";
    let Some(said) = run(&dir, "trip.txt", &format!("{edit}{{Ctrl+s}}{{Wait}}")) else { return };
    assert_eq!(list(&dir, "trip.txt"), "# mine\npics/c.png\npics/d.png\npics/b.png\n", "{said}");
    assert!(dir.join("pics/a.png").exists());

    // Both moves are one to undo, and then the removal.
    let dir = folder("undo");
    run(&dir, "trip.txt", &format!("{edit}uu{{Wait}}L{{Wait}}{{Backspace}}{{Backspace}}x{{Enter}}{{Wait}}"));
    assert_eq!(list(&dir, "trx.txt"), "# mine\npics/a.png\npics/b.png\npics/c.png\npics/d.png\n");
    // And done again.
    let dir = folder("redo");
    run(&dir, "trip.txt", &format!("{edit}uuUU{{Wait}}{{Ctrl+s}}{{Wait}}"));
    assert_eq!(list(&dir, "trip.txt"), "# mine\npics/c.png\npics/d.png\npics/b.png\n");
}

#[test]
fn a_row_is_dragged_by_its_number() {
    let dir = folder("drag");
    if run(&dir, "trip.txt", "p{Wait}{Move:15,90}{Wait}{Press}{Move:15,120}{Move:15,140}{Release}{Wait}{Ctrl+s}{Wait}").is_none() {
        return;
    }
    assert_eq!(list(&dir, "trip.txt"), "# mine\npics/b.png\npics/c.png\npics/a.png\npics/d.png\n");
}

#[test]
fn the_marked_go_to_the_top_or_to_a_list_of_their_own() {
    let dir = folder("marks");
    if run(&dir, "trip.txt", "p{Right}x{Right}{Right}xL{Wait}{Enter}{Wait}{Ctrl+k}>top of the list{Wait}{Enter}{Ctrl+s}{Wait}").is_none() {
        return;
    }
    assert_eq!(list(&dir, "trip-marked.txt"), "pics/b.png\npics/d.png\n");
    assert_eq!(list(&dir, "trip.txt"), "# mine\npics/b.png\npics/d.png\npics/a.png\npics/c.png\n");
}

#[test]
fn a_folder_is_saved_with_full_paths_and_no_file_replaced_unasked() {
    let dir = folder("folder");
    std::fs::write(dir.join("pics.txt"), "words\n").unwrap();
    // Offered beside the folder: once is asked about, twice replaces.
    if run(&dir, "pics", "p{Wait}{Delete}L{Wait}{Enter}{Wait}").is_none() {
        return;
    }
    assert_eq!(list(&dir, "pics.txt"), "words\n");
    run(&dir, "pics", "p{Wait}{Delete}L{Wait}{Enter}{Enter}{Wait}");
    let full: String = ["b", "c", "d"].iter().map(|letter| format!("{}\n", dir.join(format!("pics/{letter}.png")).display())).collect();
    assert_eq!(list(&dir, "pics.txt"), full);
}

#[test]
fn files_not_there_stay_until_their_folder_is_changed() {
    let dir = folder("missing");
    std::fs::rename(dir.join("pics"), dir.join("new")).unwrap();
    std::fs::create_dir(dir.join("pics")).unwrap();
    std::fs::rename(dir.join("new/a.png"), dir.join("pics/a.png")).unwrap();
    let typed = "{Ctrl+k}>change folder{Wait}{Enter}{Wait}{Backspace}{Backspace}{Backspace}{Backspace}new{Wait}{Enter}{Wait}{Ctrl+s}{Wait}";
    // A refresh keeps them too.
    if run(&dir, "trip.txt", "r{Wait}L{Wait}{Backspace}{Backspace}x{Enter}{Wait}").is_none() {
        return;
    }
    assert_eq!(list(&dir, "trx.txt").lines().count(), 5);
    run(&dir, "trip.txt", typed);
    assert_eq!(list(&dir, "trip.txt"), "# mine\nnew/a.png\nnew/b.png\nnew/c.png\nnew/d.png\n");
}

#[test]
fn quitting_asks_to_save_a_playlist_changed_by_hand() {
    let dir = folder("quit");
    if run(&dir, "trip.txt", "p{Wait}{Delete}q{Wait}{Enter}{Wait}").is_none() {
        return;
    }
    assert_eq!(list(&dir, "trip.txt"), "# mine\npics/b.png\npics/c.png\npics/d.png\n");
    run(&dir, "trip.txt", "p{Wait}{Delete}q{Wait}d{Wait}");
    assert_eq!(list(&dir, "trip.txt").lines().count(), 4);
}

#[test]
fn another_playlist_opens_and_files_are_added() {
    let dir = folder("open");
    std::fs::write(dir.join("other.txt"), "pics/d.png\npics/c.png\npics/d.png\n").unwrap();
    let keys = "{Ctrl+k}>open playlist{Wait}{Enter}{Wait}other.txt{Enter}{Wait}{Wait}{Delete}{Wait}{Ctrl+k}>add files{Wait}{Enter}{Wait}pics/b.png{Enter}{Wait}{Wait}{Ctrl+s}{Wait}";
    let Some(said) = run(&dir, "trip.txt", keys) else { return };
    assert_eq!(list(&dir, "other.txt"), "pics/c.png\npics/d.png\npics/b.png\n", "{said}");
    assert_eq!(list(&dir, "trip.txt").lines().count(), 5);
}

#[test]
fn paths_are_piped_in_and_lists_printed_from_anywhere() {
    use std::io::Write;
    let dir = folder("pipe");
    let mut child = Command::new(env!("CARGO_BIN_EXE_jog"))
        .args(["--info", "-"])
        .current_dir(&dir)
        .env("JOG_CONFIG", "/dev/null")
        .env("JOG_STATE", dir.join("state"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"pics/a.png\npics/c.png\n").unwrap();
    let said = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    assert!(said.contains("a.png") && said.contains("c.png") && !said.contains("b.png"), "{said}");
    let out = Command::new(env!("CARGO_BIN_EXE_jog")).args(["--info"]).arg(dir.join("trip.txt")).current_dir("/").env("JOG_CONFIG", "/dev/null").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("d.png"));
}
