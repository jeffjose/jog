//! The wall: the gallery packed edge to edge, without names, every video on
//! it playing at once. A page is a screenful of columns, each stretched to
//! the window's height. It turns as a wave from the top left corner: the
//! tiles lift away and the next page's rise into their place.

use super::*;

/// Between tiles.
const GAP: i32 = 3;
const RADIUS: i32 = 3;
/// How long a page stays before it turns by itself, in seconds: the
/// choices, and the one to begin with.
pub(super) const HOLDS: [u64; 8] = [3, 5, 8, 12, 20, 30, 60, 120];
const HOLD: u64 = 8;
/// The turn, lift and rise: a tile leaves over half of `SPAN`, rising a
/// little as it fades, and the next arrives over 60% of it from a little
/// below. Each waits `STAGGER` for every step it is from the top left
/// corner, and the arrivals begin with 40% of the leaving still to go.
const SPAN: f64 = 0.55;
const STAGGER: f64 = 0.020;
const OVERLAP: f64 = 0.4;
/// A shape taken for a picture whose size is not known yet.
const UNKNOWN_RATIO: f64 = 1.0;
/// An off-screen run is silent: the wall turns no sound on in one.
static SILENT: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("JOG_SNAPSHOT").is_some());

pub(super) struct Wall {
    /// The list position of the page's first tile.
    pub(super) start: usize,
    /// Where the pages gone forward through began, to go back to them.
    back: Vec<usize>,
    /// How many columns, once changed by hand.
    columns: Option<i32>,
    /// Whether the pages turn by themselves, and when the next one does.
    pub(super) auto: bool,
    pub(super) next_at: Option<Instant>,
    /// How long a page stays when they do.
    pub(super) hold: Duration,
    /// The video whose sound is held on, whatever is under the pointer:
    /// one at most, let go when it leaves the page.
    pub(super) pinned: Option<usize>,
    turn: Option<Turn>,
    /// One player for each video on the page, up to what the cores allow.
    players: Vec<TilePlayer>,
    /// The player whose sound is on.
    heard: Option<usize>,
    /// When `--debug` last said how the players keep up.
    told: Instant,
    /// The frames taken from the players, all told.
    stamps: u64,
}

/// A page turning: the tiles of the page leaving, from when, and which way.
struct Turn {
    tiles: Vec<Tile>,
    since: Instant,
    forward: bool,
}
/// What a tile of the wall was drawn with, to tell whether it needs
/// drawing again.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct TileKey {
    pos: usize,
    place: [i32; 4],
    /// The frame or thumbnail it showed.
    source: u64,
    marked: bool,
}


#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Tile {
    pub(super) pos: usize,
    pub(super) place: [i32; 4],
    /// How far into the wave from the top left corner: column plus row.
    step: u32,
}

struct TilePlayer {
    trailers: Trailers,
    id: Option<usize>,
    frame: Option<Frame>,
    /// Frames taken since the last `--debug` line about the wall.
    frames: u32,
    /// The size of the tile its frames are drawn for.
    bounds: (u32, u32),
    /// Which frame it has, counted across the wall's players: what the
    /// wall drew of it last time tells it whether the tile is drawn again.
    stamp: u64,
}

impl Wall {
    pub(super) fn at(start: usize) -> Wall {
        Wall { start, back: Vec::new(), columns: kept_columns(), auto: false, next_at: None, hold: Duration::from_secs(kept_hold()), turn: None, players: Vec::new(), heard: None, pinned: None, told: Instant::now(), stamps: 0 }
    }
}

/// A setting of the wall kept between runs, a number in a file of the
/// state folder: read from there once, the first time it is wanted.
struct Kept {
    file: &'static str,
    value: std::sync::Mutex<Option<Option<i64>>>,
}

impl Kept {
    const fn new(file: &'static str) -> Kept {
        Kept { file, value: std::sync::Mutex::new(None) }
    }

    fn path(&self) -> Option<PathBuf> {
        crate::positions::state_dir().map(|dir| dir.join(self.file))
    }

    fn get(&self) -> Option<i64> {
        let mut kept = self.value.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *kept.get_or_insert_with(|| std::fs::read_to_string(self.path()?).ok()?.trim().parse().ok())
    }

    /// Keeps it for the next wall and the next run; the file is written
    /// on a thread of its own.
    fn set(&'static self, value: i64) {
        *self.value.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Some(value));
        std::thread::spawn(move || {
            let Some(file) = self.path() else { return };
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(file, format!("{value}\n"));
        });
    }
}

/// How many columns the wall was last set to, and how long its pages
/// stayed while they turned by themselves.
static COLUMNS: Kept = Kept::new("wall-columns");
static HOLD_KEPT: Kept = Kept::new("wall-hold");

fn kept_columns() -> Option<i32> {
    COLUMNS.get().and_then(|columns| i32::try_from(columns).ok()).filter(|columns| (2..=16).contains(columns))
}

fn keep_columns(columns: i32) {
    COLUMNS.set(i64::from(columns));
}

fn kept_hold() -> u64 {
    HOLD_KEPT.get().and_then(|secs| u64::try_from(secs).ok()).filter(|secs| HOLDS.contains(secs)).unwrap_or(HOLD)
}

/// Packs pictures of these shapes, each its width over its height, into
/// `columns` columns filling `size`. Each goes to the shortest column; a
/// column is done once one more would overshoot the bottom by more than
/// stopping leaves it short, and a done column is stretched to the full
/// height, its tiles cropped to fit. As many are taken as fill the page,
/// each given its place and its step into the wave, in order.
pub(super) fn pack(ratios: impl Iterator<Item = f64>, size: (i32, i32), columns: i32) -> Vec<([i32; 4], u32)> {
    struct Column {
        items: Vec<(usize, f64)>,
        height: f64,
        done: bool,
    }
    let (width, height) = (size.0.max(1), f64::from(size.1.max(1)));
    let columns = columns.max(1);
    let column_w = f64::from(width - GAP * (columns - 1)).max(1.0) / f64::from(columns);
    let mut cols: Vec<Column> = (0..columns).map(|_| Column { items: Vec::new(), height: 0.0, done: false }).collect();
    let mut ratios = ratios.peekable();
    let mut taken = 0;
    while let Some(&ratio) = ratios.peek() {
        let shortest = (0..cols.len()).filter(|&c| !cols[c].done).min_by(|&a, &b| cols[a].height.total_cmp(&cols[b].height));
        let Some(c) = shortest else { break };
        let col = &mut cols[c];
        let tall = column_w / ratio.clamp(0.05, 20.0);
        let top = col.height + if col.items.is_empty() { 0.0 } else { f64::from(GAP) };
        let over = top + tall - height;
        if over <= 0.0 || over < height - col.height || col.items.is_empty() {
            col.items.push((taken, tall));
            col.height = top + tall;
            col.done = over > 0.0 || col.height >= height * 0.97;
            taken += 1;
            ratios.next();
        } else {
            // It goes to another column; this one is as full as it gets.
            col.done = true;
        }
    }
    let mut places = vec![([0; 4], 0); taken];
    for (c, col) in cols.iter().enumerate() {
        let left = (c as f64 * (column_w + f64::from(GAP))).round() as i32;
        let right = ((c + 1) as f64 * (column_w + f64::from(GAP)) - f64::from(GAP)).round() as i32;
        let gaps = f64::from(GAP) * col.items.len().saturating_sub(1) as f64;
        let natural: f64 = col.items.iter().map(|(_, tall)| tall).sum();
        // The last page may not fill its columns; they are left as they are.
        let scale = if col.done { ((height - gaps) / natural.max(1.0)).max(0.01) } else { 1.0 };
        let mut y = 0.0_f64;
        for (row, &(index, tall)) in col.items.iter().enumerate() {
            let (top, bottom) = (y.round() as i32, (y + tall * scale).round() as i32);
            places[index] = ([left, top, right - left, (bottom - top).max(1)], (c + row) as u32);
            y += tall * scale + f64::from(GAP);
        }
    }
    places
}

fn ease_in(t: f64) -> f64 {
    t * t * t
}

fn ease_out(t: f64) -> f64 {
    1.0 - (1.0 - t).powi(3)
}

/// When, from its start, a turn has the next page's tiles begin to arrive,
/// and when it is over.
fn turn_times(leaving: &[Tile], arriving: &[Tile]) -> (f64, f64) {
    let last = |tiles: &[Tile]| f64::from(tiles.iter().map(|tile| tile.step).max().unwrap_or(0));
    let gone = SPAN * 0.5 + last(leaving) * STAGGER;
    let arrive = gone * (1.0 - OVERLAP);
    (arrive, arrive + SPAN * 0.6 + last(arriving) * STAGGER)
}

impl App {
    pub(super) fn wall(&self) -> Option<&Wall> {
        self.grid.as_ref()?.wall.as_ref()
    }

    fn wall_mut(&mut self) -> Option<&mut Wall> {
        self.grid.as_mut()?.wall.as_mut()
    }

    pub(super) fn wall_columns(&self, wall: &Wall, window: (u32, u32)) -> i32 {
        wall.columns.unwrap_or((window.0 as i32 / 260).clamp(3, 12))
    }

    /// A file's shape, width over height, from its thumbnail or its size.
    fn wall_ratio(&self, id: usize) -> f64 {
        let size = self.loader.thumb(id).map(|thumb| (thumb.width, thumb.height)).or_else(|| self.size_of(id));
        size.filter(|(w, h)| *w > 0 && *h > 0).map_or(UNKNOWN_RATIO, |(w, h)| f64::from(w) / f64::from(h))
    }

    /// The tiles of the page from `start`.
    fn wall_page(&self, wall: &Wall, start: usize, window: (u32, u32)) -> Vec<Tile> {
        // While the window is being resized, the layout it had, stretched.
        let laid = self.wall_frozen.map_or(window, |(kept, _)| kept);
        let (sx, sy) = (f64::from(window.0) / f64::from(laid.0.max(1)), f64::from(window.1) / f64::from(laid.1.max(1)));
        let columns = self.wall_columns(wall, laid);
        let ratios = self.list.iter().skip(start).map(|&id| self.wall_ratio(id));
        let size = (laid.0 as i32, laid.1 as i32);
        let stretch = |[x, y, w, h]: [i32; 4]| {
            let (left, top) = ((f64::from(x) * sx).round() as i32, (f64::from(y) * sy).round() as i32);
            [left, top, (f64::from(x + w) * sx).round() as i32 - left, (f64::from(y + h) * sy).round() as i32 - top]
        };
        pack(ratios, size, columns).into_iter().enumerate().map(|(at, (place, step))| Tile { pos: start + at, place: stretch(place), step }).collect()
    }

    /// The tiles of the page on show.
    pub(super) fn wall_tiles(&self, window: (u32, u32)) -> Vec<Tile> {
        self.wall().map_or_else(Vec::new, |wall| self.wall_page(wall, wall.start, window))
    }

    /// The list position of the tile under a window position.
    pub(super) fn wall_tile_at(&self, x: f64, y: f64) -> Option<usize> {
        let (x, y) = (x as i32, y as i32);
        let tiles = self.wall_tiles(self.window_size());
        tiles.iter().find(|tile| (tile.place[0]..tile.place[0] + tile.place[2]).contains(&x) && (tile.place[1]..tile.place[1] + tile.place[3]).contains(&y)).map(|tile| tile.pos)
    }

    /// Where a list position's tile is, when it is on the page showing.
    pub(super) fn wall_place(&self, pos: usize) -> Option<[i32; 4]> {
        self.wall_tiles(self.window_size()).into_iter().find(|tile| tile.pos == pos).map(|tile| tile.place)
    }

    /// The positions whose thumbnails the wall wants: the page on show,
    /// then as many again after it and before it, to lay those out.
    pub(super) fn wall_wanted(&self) -> Vec<usize> {
        let Some(wall) = self.wall() else { return Vec::new() };
        let shown = self.wall_tiles(self.window_size()).len().max(8);
        let len = self.list.len();
        let (start, end) = (wall.start.min(len), (wall.start + shown).min(len));
        (start..end).chain(end..(end + 2 * shown).min(len)).chain(start.saturating_sub(shown)..start).collect()
    }

    /// Opens the wall, or closes it: from the grid it takes the grid's
    /// place on the same files; closed, it leaves for the file under its
    /// pointer as the grid does.
    pub(super) fn toggle_wall(&mut self) {
        if self.wall().is_some() {
            return self.flip_grid();
        }
        let from_grid = self.grid.is_some();
        if !from_grid {
            self.flip_grid();
        }
        let window = self.window_size();
        let layout = self.grid_layout(window);
        let Some(cursor) = self.grid.as_ref().map(|grid| grid.cursor) else { return };
        // From the grid, its page goes on in the wall; from a file, the
        // wall begins with it.
        let mut wall = Wall::at(if from_grid { cursor / layout.per_page() * layout.per_page() } else { cursor });
        if self.wall_page(&wall, wall.start, window).last().is_none_or(|tile| tile.pos < cursor) {
            wall.start = cursor;
        }
        if let Some(grid) = &mut self.grid {
            grid.wall = Some(wall);
        }
        // The video that was on view stops: everything on the wall plays.
        self.pip = false;
        self.trailer_due = None;
        self.request();
        self.sync_video();
        self.apply_video_view();
        self.redraw();
    }

    /// From the wall to the grid, on the same file.
    pub(super) fn wall_to_grid(&mut self) {
        let layout = self.grid_layout(self.window_size());
        if let Some(grid) = &mut self.grid {
            grid.wall = None;
            *grid = Grid { moved: true, ..Grid::at(grid.cursor, &layout) };
        }
        self.ring_snap.set(true);
        self.request();
        self.redraw();
    }

    /// More columns on the wall, or fewer.
    pub(super) fn zoom_wall(&mut self, larger: bool) {
        let window = self.window_size();
        let Some(wall) = self.wall() else { return };
        let columns = (self.wall_columns(wall, window) + if larger { -1 } else { 1 }).clamp(2, 16);
        if let Some(wall) = self.wall_mut() {
            wall.columns = Some(columns);
            wall.back.clear();
        }
        keep_columns(columns);
        self.toast(format!("{columns} across"));
        self.request();
        self.redraw();
    }

    /// The pages turning by themselves, or not.
    pub(super) fn wall_autoplay(&mut self) {
        let Some(wall) = self.wall_mut() else { return };
        wall.auto = !wall.auto;
        wall.next_at = wall.auto.then(|| Instant::now() + wall.hold);
        let on = wall.auto;
        let hold = wall.hold.as_secs();
        self.toast(if on { format!("Pages turn · every {hold} s") } else { "Pages stay".to_string() });
        self.redraw();
    }

    /// The pages staying longer before they turn by themselves, or less
    /// long: the next of the choices either way. The page on show now has
    /// its time from when it came, as if it had been set so all along.
    pub(super) fn wall_hold_by(&mut self, longer: bool) {
        let Some(wall) = self.wall_mut() else { return };
        let now = wall.hold.as_secs();
        let next = match longer {
            true => HOLDS.iter().copied().find(|&secs| secs > now),
            false => HOLDS.iter().rev().copied().find(|&secs| secs < now),
        };
        let Some(secs) = next else { return };
        let hold = Duration::from_secs(secs);
        if let Some(at) = wall.next_at {
            let came = at.checked_sub(wall.hold).unwrap_or(at);
            wall.next_at = Some((came + hold).max(Instant::now()));
        }
        wall.hold = hold;
        HOLD_KEPT.set(secs as i64);
        self.toast(format!("Every {secs} s"));
        self.redraw();
    }

    /// Turns the page, forward or back. At the end, a page turning by
    /// itself goes round to the first.
    pub(super) fn turn_wall(&mut self, forward: bool) {
        let window = self.window_size();
        let len = self.list.len();
        let Some(wall) = self.wall() else { return };
        let leaving = self.wall_page(wall, wall.start, window);
        let end = leaving.last().map_or(wall.start, |tile| tile.pos + 1);
        let start = match forward {
            true if end < len => Some(end),
            true if wall.auto && wall.start > 0 => Some(0),
            true => None,
            false if wall.start == 0 => None,
            false => {
                // The page it came from, or as many as fill a page before it.
                let gone_back = wall.back.last().copied().filter(|at| *at < wall.start);
                Some(gone_back.unwrap_or_else(|| {
                    let ratios = self.list[..wall.start].iter().rev().map(|&id| self.wall_ratio(id));
                    let count = pack(ratios, (window.0 as i32, window.1 as i32), self.wall_columns(wall, window)).len();
                    wall.start.saturating_sub(count.max(1))
                }))
            }
        };
        let Some(start) = start else {
            if let Some(wall) = self.wall_mut() {
                wall.next_at = None;
                wall.auto = false;
            }
            return;
        };
        let pointer = self.mouse;
        if let Some(wall) = self.wall_mut() {
            match forward {
                true if start == 0 => wall.back.clear(),
                true => wall.back.push(wall.start),
                false => drop(wall.back.pop()),
            }
            wall.turn = Some(Turn { tiles: leaving, since: Instant::now(), forward });
            wall.start = start;
            wall.next_at = wall.auto.then(|| Instant::now() + Duration::from_secs_f64(SPAN * 2.0) + wall.hold);
        }
        if let Some(grid) = &mut self.grid {
            grid.cursor = start.min(len.saturating_sub(1));
        }
        // The tile now under the pointer is the one picked out.
        if self.wall_tile_at(pointer.0, pointer.1).is_some() {
            self.point_cursor();
        }
        self.request();
        self.redraw();
    }

    /// Keeps the page on show holding the cursor, after it has been moved
    /// some other way than by turning the page.
    pub(super) fn wall_follow(&mut self) {
        let window = self.window_size();
        let (Some(wall), Some(cursor)) = (self.wall(), self.grid.as_ref().map(|grid| grid.cursor)) else { return };
        let tiles = self.wall_page(wall, wall.start, window);
        let on_page = tiles.first().is_some_and(|tile| tile.pos <= cursor) && tiles.last().is_some_and(|tile| tile.pos >= cursor);
        if !on_page {
            if let Some(wall) = self.wall_mut() {
                (wall.start, wall.turn) = (cursor, None);
                wall.back.clear();
            }
        }
    }

    /// The keys that mean something else on the wall: whether this was one.
    pub(super) fn wall_key(&mut self, key: &Key<&str>, event_loop: &ActiveEventLoop) -> bool {
        if self.wall().is_none() {
            return false;
        }
        let ctrl = self.modifiers.control_key();
        match key {
            Key::Named(NamedKey::Escape) => self.toggle_wall(),
            Key::Named(NamedKey::Tab) => self.execute(Command::GridMenu, event_loop),
            Key::Named(NamedKey::Space) => self.wall_autoplay(),
            Key::Named(NamedKey::PageDown | NamedKey::ArrowRight | NamedKey::ArrowDown) => self.turn_wall(true),
            Key::Named(NamedKey::PageUp | NamedKey::ArrowLeft | NamedKey::ArrowUp | NamedKey::Backspace) => self.turn_wall(false),
            Key::Named(NamedKey::Home) => {
                if let Some(wall) = self.wall_mut() {
                    (wall.start, wall.turn) = (0, None);
                    wall.back.clear();
                }
                self.request();
                self.redraw();
            }
            // With Ctrl or without: the wall has no zoom of its own.
            Key::Character("+" | "=") => self.zoom_wall(true),
            Key::Character("-" | "_") => self.zoom_wall(false),
            // As for a video's speed: faster turns, or slower.
            Key::Character("]") => self.wall_hold_by(false),
            Key::Character("[") => self.wall_hold_by(true),
            Key::Character("G") => self.toggle_wall(),
            Key::Character("g") if !ctrl => self.wall_to_grid(),
            // Titles are the grid's; the wall has none.
            Key::Character("i") => {}
            _ => return false,
        }
        true
    }

    /// Keeps a player on each video of the page, the sound on for the one
    /// under the pointer, and the turn going. Called on each redraw;
    /// nothing here waits on a player.
    pub(super) fn tend_wall(&mut self) {
        let window = self.window_size();
        let Some(wall) = self.wall() else { return };
        let tiles = self.wall_page(wall, wall.start, window);
        if let Some(turn) = &wall.turn {
            let (_, over) = turn_times(&turn.tiles, &tiles);
            if turn.since.elapsed().as_secs_f64() >= over {
                if let Some(wall) = self.wall_mut() {
                    wall.turn = None;
                }
            } else {
                self.grid_due = Some(Instant::now() + Duration::from_millis(8));
            }
        }
        // A player a core, between 4 and 24: past that, stills.
        static WALL_MOST: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let most = *WALL_MOST.get_or_init(|| std::thread::available_parallelism().map_or(4, |cores| cores.get()).clamp(4, 24));
        let cursor = self.grid.as_ref().map(|grid| grid.cursor);
        let videos: Vec<&Tile> = tiles.iter().filter(|tile| files::is_video(&self.files[self.list[tile.pos]]) && !self.not_playable(self.list[tile.pos])).collect();
        let mut wanted: Vec<(usize, (u32, u32))> = videos.iter().take(most).map(|tile| (self.list[tile.pos], self.wall_bounds(tile))).collect();
        // The one whose sound is held, and the one under the pointer, play,
        // whatever else has to give way.
        let held = self.wall().and_then(|wall| wall.pinned);
        let pinned = held.filter(|id| videos.iter().any(|tile| self.list[tile.pos] == *id));
        let must = |id: usize| Some(id) == pinned || cursor.is_some_and(|cursor| self.list.get(cursor) == Some(&id));
        for tile in videos.iter().skip(most).filter(|tile| must(self.list[tile.pos])) {
            // The last that is neither gives way.
            if let Some(at) = wanted.iter().rposition(|(id, _)| !must(*id)) {
                wanted.remove(at);
            }
            wanted.push((self.list[tile.pos], self.wall_bounds(tile)));
        }
        let hovered = self.wall_tile_at(self.mouse.0, self.mouse.1).filter(|_| self.pointer_inside() && !self.wall_bar_up).map(|pos| self.list[pos]);
        // A tile with its sound held is heard, wherever the pointer is;
        // otherwise the one under the pointer. Off-screen runs and
        // benchmarks are silent, as the main player is.
        let heard_id = pinned.or(hovered).filter(|_| !self.muted && !*SILENT && self.bench.is_none());
        // Gone from the page, it lets go.
        let unpin = held.is_some() && pinned.is_none();
        let proxy = self.proxy.clone();
        let debug = self.options.debug;
        let paths: Vec<PathBuf> = wanted.iter().map(|(id, _)| self.files[*id].clone()).collect();
        let Some(wall) = self.wall_mut() else { return };
        if unpin {
            wall.pinned = None;
        }
        while wall.players.len() < wanted.len() {
            let proxy = proxy.clone();
            wall.players.push(TilePlayer { trailers: Trailers::new(true, move |note| proxy.send_event(Event::Trailer(note)).is_ok()), id: None, frame: None, frames: 0, bounds: (0, 0), stamp: 0 });
        }
        // Those already on a wanted video stay on it; the rest move on.
        let mut free: Vec<usize> = (0..wall.players.len()).filter(|&at| wall.players[at].id.is_none_or(|id| !wanted.iter().any(|(want, _)| *want == id))).collect();
        for ((id, bounds), path) in wanted.iter().zip(paths) {
            if let Some(player) = wall.players.iter_mut().find(|player| player.id == Some(*id)) {
                // Its tile changed size: the frames follow, the video playing on.
                if player.bounds != *bounds {
                    player.bounds = *bounds;
                    player.trailers.resize(*bounds);
                }
                continue;
            }
            let Some(at) = free.pop() else { break };
            let player = &mut wall.players[at];
            player.trailers.play(*id, path, *bounds, None);
            (player.id, player.frame, player.bounds) = (Some(*id), None, *bounds);
            if wall.heard == Some(at) {
                player.trailers.sound(false);
                wall.heard = None;
            }
        }
        // Those with nothing on this page are gone: their processes quit,
        // sound and all, the moment the page turns. Nothing of the page
        // before plays on unseen.
        let heard_was = wall.heard.and_then(|at| wall.players.get(at)).and_then(|player| player.id);
        for at in free {
            wall.players[at].id = None;
        }
        let before = wall.players.len();
        wall.players.retain(|player| player.id.is_some());
        if debug && wall.players.len() != before {
            eprintln!("jog: wall    {} players quit, {} left", before - wall.players.len(), wall.players.len());
        }
        // Who is heard, found again among those left.
        wall.heard = heard_was.and_then(|id| wall.players.iter().position(|player| player.id == Some(id)));
        let heard = heard_id.and_then(|id| wall.players.iter().position(|player| player.id == Some(id)));
        if heard != wall.heard {
            if let Some(was) = wall.heard {
                wall.players[was].trailers.sound(false);
            }
            if let Some(now) = heard {
                wall.players[now].trailers.sound(true);
            }
            wall.heard = heard;
        }
        // With --debug, every 2 s: how many frames a second each player
        // has given, `-` for one with no video.
        let every = wall.told.elapsed();
        if debug && every >= Duration::from_secs(2) {
            let rates: Vec<String> = wall.players.iter_mut().map(|player| {
                let rate = f64::from(std::mem::take(&mut player.frames)) / every.as_secs_f64();
                if player.id.is_some() { format!("{rate:.0}") } else { "-".to_string() }
            }).collect();
            wall.told = Instant::now();
            eprintln!("jog: wall    {} players, frames a second: {}", rates.len(), rates.join(" "));
        }
    }

    /// Whether the pointer is over the window.
    fn pointer_inside(&self) -> bool {
        let (w, h) = self.window_size();
        (0.0..f64::from(w)).contains(&self.mouse.0) && (0.0..f64::from(h)).contains(&self.mouse.1)
    }

    /// A video the player has crashed on decoding in software: shown by
    /// its thumbnail alone.
    fn not_playable(&self, id: usize) -> bool {
        crate::mpv::crashed_on(&self.files[id]) == Some(crate::mpv::Crash::Software)
    }

    /// The tile a player draws for: its frames just cover it, at the
    /// shape the video turns out to have.
    fn wall_bounds(&self, tile: &Tile) -> (u32, u32) {
        (tile.place[2].max(1) as u32, tile.place[3].max(1) as u32)
    }

    /// Takes the frames the wall's players have ready. Whether there were any.
    pub(super) fn take_wall_frames(&mut self) -> bool {
        let Some(wall) = self.wall_mut() else { return false };
        let mut any = false;
        for player in &mut wall.players {
            if let Some((id, frame)) = player.trailers.take() {
                if player.id == Some(id) {
                    player.frame = Some(frame);
                    player.frames += 1;
                    wall.stamps += 1;
                    player.stamp = wall.stamps;
                    any = true;
                }
            }
        }
        any
    }

    /// Whether the player of a file has its sound on.
    fn wall_heard(&self, id: usize) -> bool {
        self.wall().and_then(|wall| wall.heard.map(|at| wall.players[at].id == Some(id))).unwrap_or(false)
    }

    pub(super) fn draw_wall(&self, canvas: &mut Canvas) {
        let Some(wall) = self.wall() else { return };
        let window = (canvas.width as u32, canvas.height as u32);
        let tiles = self.wall_page(wall, wall.start, window);
        let lift = f64::from((canvas.height / 60).max(12));
        let draw = |canvas: &mut Canvas, tile: &Tile, dy: f64, shown: f64| {
            let id = self.list[tile.pos];
            let [x, y, w, h] = tile.place;
            let y = y + dy.round() as i32;
            let playing = wall.players.iter().find(|player| player.id == Some(id)).and_then(|player| player.frame.as_ref()).filter(|frame| !frame.pixels.is_empty());
            let thumb = self.loader.thumb(id);
            match playing.or(thumb.as_deref()) {
                Some(frame) => canvas.image_cover(frame, x, y, w, h),
                None => canvas.fill(x, y, w, h, PLACEHOLDER_COLOR),
            }
            canvas.round_off(x, y, w, h, RADIUS, GRID_COLOR);
            if self.marks.contains(&id) {
                let dot = (canvas.height / 90).max(8);
                canvas.round_fill(x + dot / 2, y + dot / 2, dot, dot, dot / 2, MARK_COLOR, 256);
            }
            if shown < 1.0 {
                canvas.round_fill(x, y, w, h, RADIUS, GRID_COLOR, ((1.0 - shown) * 256.0) as u32);
            }
        };
        match &wall.turn {
            Some(turn) => {
                let t = turn.since.elapsed().as_secs_f64();
                let (arrive, _) = turn_times(&turn.tiles, &tiles);
                let way = if turn.forward { 1.0 } else { -1.0 };
                for tile in &turn.tiles {
                    let part = ((t - f64::from(tile.step) * STAGGER) / (SPAN * 0.5)).clamp(0.0, 1.0);
                    if part < 1.0 {
                        let eased = ease_in(part);
                        draw(canvas, tile, -way * lift * eased, 1.0 - eased);
                    }
                }
                for tile in &tiles {
                    let part = ((t - arrive - f64::from(tile.step) * STAGGER) / (SPAN * 0.6)).clamp(0.0, 1.0);
                    if part > 0.0 {
                        let eased = ease_out(part);
                        draw(canvas, tile, way * lift * 1.2 * (1.0 - eased), eased);
                    }
                }
            }
            None => {
                // All the pictures in one pass, then what goes over them.
                let thumbs: Vec<Option<Arc<Frame>>> = tiles.iter().map(|tile| self.loader.thumb(self.list[tile.pos])).collect();
                let mut blits: Vec<(&Frame, [i32; 4])> = Vec::with_capacity(tiles.len());
                for (tile, thumb) in tiles.iter().zip(&thumbs) {
                    let id = self.list[tile.pos];
                    let playing = wall.players.iter().find(|player| player.id == Some(id)).and_then(|player| player.frame.as_ref()).filter(|frame| !frame.pixels.is_empty());
                    match playing.or(thumb.as_deref()) {
                        Some(frame) => blits.push((frame, tile.place)),
                        None => canvas.fill(tile.place[0], tile.place[1], tile.place[2], tile.place[3], PLACEHOLDER_COLOR),
                    }
                }
                canvas.images_cover(&blits);
                for tile in &tiles {
                    let [x, y, w, h] = tile.place;
                    canvas.round_off(x, y, w, h, RADIUS, GRID_COLOR);
                    if self.marks.contains(&self.list[tile.pos]) {
                        let dot = (canvas.height / 90).max(8);
                        canvas.round_fill(x + dot / 2, y + dot / 2, dot, dot, dot / 2, MARK_COLOR, 256);
                    }
                }
            }
        }
    }

    /// Paints the wall into the window. The tiles are kept in a copy of
    /// their own between frames, and only those whose picture changed are
    /// drawn again: most frames bring a new picture for one or two of
    /// them, and drawing every tile each time was most of a frame's paint.
    /// While a page turns, the window is resized or a picture grows out of
    /// a tile, it is all drawn afresh.
    pub(super) fn paint_wall(&mut self, pixels: &mut [u32], window: (u32, u32)) {
        // Out of the way while the players' frames are drawn into it.
        let mut copy = std::mem::take(&mut self.wall_copy);
        let Some(wall) = self.wall() else { return };
        let len = window.0 as usize * window.1 as usize;
        let settled = wall.turn.is_none() && self.wall_frozen.is_none() && self.grow.is_none() && pixels.len() == len;
        if !settled {
            self.wall_copy = copy;
            self.wall_kept.clear();
            ui::fill_all(pixels, GRID_COLOR);
            return self.draw_wall(&mut Canvas::new(pixels, window.0, window.1));
        }
        let tiles = self.wall_page(wall, wall.start, window);
        // What each tile shows: a player's frame, a thumbnail, or nothing yet.
        let thumbs = self.loader.thumbs_batch(tiles.iter().map(|tile| self.list[tile.pos]));
        let sources: Vec<(Option<&Frame>, u64)> = tiles
            .iter()
            .zip(&thumbs)
            .map(|(tile, thumb)| {
                let id = self.list[tile.pos];
                let player = wall.players.iter().find(|player| player.id == Some(id) && player.frame.as_ref().is_some_and(|frame| !frame.pixels.is_empty()));
                match (player, thumb) {
                    (Some(player), _) => (player.frame.as_ref(), (1 << 63) | player.stamp),
                    (None, Some(thumb)) => (Some(&**thumb), Arc::as_ptr(thumb) as u64),
                    (None, None) => (None, 0),
                }
            })
            .collect();
        let keys: Vec<TileKey> = tiles.iter().zip(&sources).map(|(tile, (_, source))| TileKey { pos: tile.pos, place: tile.place, source: *source, marked: self.marks.contains(&self.list[tile.pos]) }).collect();
        // Another page, size or shape: the copy starts afresh.
        let same_page = self.wall_kept.len() == keys.len() && self.wall_kept.iter().zip(&keys).all(|(was, now)| was.pos == now.pos && was.place == now.place) && copy.len() == len;
        if !same_page {
            ui::size_for(&mut copy, len);
            ui::fill_all(&mut copy, GRID_COLOR);
        }
        let changed: Vec<usize> = (0..keys.len()).filter(|&at| !same_page || self.wall_kept[at] != keys[at]).collect();
        let mut canvas = Canvas::new(&mut copy, window.0, window.1);
        let blits: Vec<(&Frame, [i32; 4])> = changed.iter().filter_map(|&at| sources[at].0.map(|frame| (frame, keys[at].place))).collect();
        for &at in &changed {
            if sources[at].0.is_none() {
                let [x, y, w, h] = keys[at].place;
                canvas.fill(x, y, w, h, PLACEHOLDER_COLOR);
            }
        }
        canvas.images_cover(&blits);
        for &at in &changed {
            let [x, y, w, h] = keys[at].place;
            canvas.round_off(x, y, w, h, RADIUS, GRID_COLOR);
            if keys[at].marked {
                let dot = (window.1 as i32 / 90).max(8);
                canvas.round_fill(x + dot / 2, y + dot / 2, dot, dot, dot / 2, MARK_COLOR, 256);
            }
        }
        drop(canvas);
        ui::copy_into(pixels, &copy);
        self.wall_copy = copy;
        self.wall_kept = keys;
    }

    /// While the pages turn by themselves, a line along the top that fills
    /// up until the next turn.
    pub(super) fn draw_wall_progress(&self, canvas: &mut Canvas) {
        let Some(wall) = self.wall() else { return };
        if let Some(next) = wall.next_at.filter(|_| wall.auto && wall.turn.is_none()) {
            let left = next.saturating_duration_since(Instant::now()).as_secs_f64() / wall.hold.as_secs_f64();
            let thick = (canvas.height / 400).max(2);
            canvas.fill(0, 0, (f64::from(canvas.width) * (1.0 - left.min(1.0))) as i32, thick, accent_soft());
            self.animating.set(true);
        }
    }

    /// Holds the sound on a video of the wall, so that it is heard
    /// wherever the pointer goes; on the one held already, lets it go.
    pub(super) fn wall_pin(&mut self, id: usize) {
        let Some(wall) = self.wall_mut() else { return };
        wall.pinned = if wall.pinned == Some(id) { None } else { Some(id) };
        // Asking to hear one is asking for sound.
        if wall.pinned.is_some() && self.muted {
            self.muted = false;
            if let Some(player) = &self.player {
                player.set("mute", "no");
            }
        }
        self.redraw();
    }

    /// The video whose speaker is at a window position.
    pub(super) fn wall_speaker_at(&self, x: f64, y: f64) -> Option<usize> {
        let inside = |[bx, by, bw, bh]: [i32; 4]| (bx..bx + bw).contains(&(x as i32)) && (by..by + bh).contains(&(y as i32));
        self.wall_speakers.iter().find(|(place, _)| inside(*place)).map(|(_, id)| *id)
    }

    /// The speaker at the top right of a video's tile: lit on the one whose
    /// sound is held, plain on one heard for being under the pointer, and
    /// crossed on one under it while another is held. A click holds it.
    fn draw_wall_speaker(&mut self, canvas: &mut Canvas, text: &mut Text, px: u32, [x, y, w, _]: [i32; 4], id: usize) {
        let line = Text::line_height(px);
        let pad = px as i32 / 2;
        let side = line + pad;
        let (left, top) = (x + w - side - pad, y + pad);
        let place = [left, top, side, side];
        let held = self.wall().is_some_and(|wall| wall.pinned == Some(id));
        let (mx, my) = (self.mouse.0 as i32, self.mouse.1 as i32);
        let over = !self.wall_bar_up && (left..left + side).contains(&mx) && (top..top + side).contains(&my);
        let heard = self.wall_heard(id) || (held && !self.muted);
        let icon = if heard || held { commands::icons::VOLUME_2 } else { commands::icons::VOLUME_X };
        let (fill, amount, color) = match () {
            _ if held || over => (accent(), 256, on_accent()),
            _ => (0x000000, 170, if heard { TEXT_COLOR } else { DIM_TEXT_COLOR }),
        };
        canvas.round_fill(left, top, side, side, side / 2, fill, amount);
        let icon_w = text.width(icon, px);
        text.draw(canvas, left + (side - icon_w) / 2, top + (side - line) / 2, px, color, icon);
        self.wall_speakers.push((place, id));
    }

    /// The words on the wall: the name of the file under the pointer, at
    /// the foot of its tile, and on a video a speaker to hold its sound.
    pub(super) fn draw_wall_labels(&mut self, canvas: &mut Canvas, text: &mut Text, px: u32) {
        self.wall_name = None;
        self.wall_speakers.clear();
        if self.wall().is_some_and(|wall| wall.turn.is_some()) {
            return;
        }
        // The speaker of the one held stays up, wherever the pointer is.
        let held = self.wall().and_then(|wall| wall.pinned);
        let held_place = held.and_then(|id| self.wall_tiles(self.window_size()).into_iter().find(|tile| self.list[tile.pos] == id).map(|tile| (tile.place, id)));
        if let Some((place, id)) = held_place {
            self.draw_wall_speaker(canvas, text, px, place, id);
        }
        // With the bar up, no tile is picked out.
        if self.wall_bar_up || !self.pointer_inside() {
            return;
        }
        let Some(pos) = self.wall_tile_at(self.mouse.0, self.mouse.1) else { return };
        let Some([x, y, w, h]) = self.wall_place(pos) else { return };
        let id = self.list[pos];
        canvas.round_outline(x, y, w, h, RADIUS, 2, accent_soft());
        let line = Text::line_height(px);
        let pad = px as i32 / 2;
        let band = (line + pad * 3).min(h);
        canvas.fade_down(x + 2, y + h - band, w - 4, band - 2, 70);
        let name = clipped(text, &title_of(&self.files[id]), w - 2 * pad, px);
        let (left, top) = (x + pad, y + h - line - pad);
        // A click on the name copies it; under the pointer it says so by
        // a pill behind it.
        let place = [left - pad / 2, top - pad / 3, text.width(&name, px) + pad, line + pad * 2 / 3];
        let [px0, py0, pw, ph] = place;
        let over = (px0..px0 + pw).contains(&(self.mouse.0 as i32)) && (py0..py0 + ph).contains(&(self.mouse.1 as i32));
        if over {
            canvas.round_fill(px0, py0, pw, ph, ph / 2, 0x000000, 170);
        }
        text.draw(canvas, left, top, px, TEXT_COLOR, &name);
        self.wall_name = Some(place);
        let video = files::is_video(&self.files[id]) && !self.not_playable(id);
        if video && held != Some(id) {
            self.draw_wall_speaker(canvas, text, px, [x, y, w, h], id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ratios(shapes: &[f64]) -> impl Iterator<Item = f64> + '_ {
        shapes.iter().copied()
    }

    #[test]
    fn a_page_fills_the_window_edge_to_edge() {
        let shapes: Vec<f64> = (0..200).map(|at| [9.0 / 16.0, 16.0 / 9.0, 1.0, 4.0 / 5.0][at % 4]).collect();
        let places = pack(ratios(&shapes), (1600, 1000), 5);
        assert!(places.len() > 5 && places.len() < 200);
        // Every column reaches the bottom, and its tiles do not overlap.
        let mut columns: Vec<Vec<[i32; 4]>> = vec![Vec::new(); 5];
        for (place, _) in &places {
            let column = columns.iter().position(|col| col.first().is_none_or(|first: &[i32; 4]| first[0] == place[0])).unwrap();
            columns[column].push(*place);
        }
        for column in &columns {
            assert_eq!(column.first().unwrap()[1], 0);
            let last = column.last().unwrap();
            assert!((last[1] + last[3] - 1000).abs() <= 1, "column ends at {}", last[1] + last[3]);
            for pair in column.windows(2) {
                assert_eq!(pair[0][1] + pair[0][3] + GAP, pair[1][1], "{pair:?}");
            }
        }
        // The columns span the width.
        let right = places.iter().map(|(place, _)| place[0] + place[2]).max().unwrap();
        assert_eq!(right, 1600);
    }

    #[test]
    fn the_wave_starts_at_the_top_left() {
        let places = pack(std::iter::repeat(1.0), (900, 900), 3);
        assert_eq!(places[0], ([0, 0, 298, places[0].0[3]], 0));
        assert!(places.iter().filter(|(_, step)| *step == 0).all(|(place, _)| place[0] == 0 && place[1] == 0));
    }

    #[test]
    fn a_short_last_page_is_left_as_it_is() {
        let places = pack(ratios(&[1.0, 1.0]), (1000, 1000), 4);
        assert_eq!(places.len(), 2);
        assert!(places.iter().all(|(place, _)| place[3] == place[2]));
    }

    #[test]
    fn one_very_tall_picture_still_takes_a_column() {
        let places = pack(ratios(&[0.1, 1.0, 1.0]), (300, 300), 1);
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].0, [0, 0, 300, 300]);
    }
}
