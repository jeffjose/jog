//! The playlist: the list as something to edit and keep. What is open may
//! come from a file of paths or be saved as one; rows leave it, move and
//! join it; and all of that can be undone, no file being touched.

use crate::lists;

use super::*;

/// What is known of the playlist open, beside the list itself.
#[derive(Clone, Default)]
pub(super) struct Playing {
    /// The file it was read from, or last saved to.
    pub(super) file: Option<PathBuf>,
    /// The comments it opens with, and how it writes its paths.
    head: Vec<String>,
    relative: bool,
    /// Its files in the order the file has them, once all are listed.
    saved: Option<Vec<usize>>,
    /// Where files were in it before their folder was changed here.
    elsewhere: HashMap<usize, PathBuf>,
    /// Files renamed since it was saved.
    renamed: HashSet<usize>,
    /// How many changes made by hand it is away from how it was saved, or
    /// from how the folder was listed: fewer than none with one undone.
    by_hand: i64,
    /// Put in an order of its own, which a refresh leaves alone.
    pub(super) arranged: bool,
}

/// A change to the list, which Undo and Redo each make the other way.
pub(super) enum ListEdit {
    Drop(Vec<usize>),
    /// Files put back, each with its place in the list, if it was in what
    /// the list was narrowed to, and among all the files.
    PutBack(Vec<(usize, Option<usize>, usize)>),
    Place { id: usize, to: usize },
    Order { list: Vec<usize>, all: Option<Vec<usize>> },
    /// Files said to be elsewhere.
    Paths(Vec<(usize, PathBuf)>),
}

/// Files being looked for where Change folder would have them.
pub(super) struct FolderRow {
    from: PathBuf,
    ids: Vec<usize>,
    field: TextField,
    lost: usize,
    /// How many are in the folder typed, once looked for.
    found: Option<usize>,
}

/// The Change folder box: a row for each folder the list has files in.
pub(super) struct FolderMoves {
    rows: Vec<FolderRow>,
    at: usize,
    ticket: u64,
    /// Where each row's field was drawn.
    drawn: Vec<[i32; 4]>,
}

/// A playlist or folder opened from jog, listed on another thread.
pub struct Opened {
    filelist: Option<PathBuf>,
    paths: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

/// A playlist being written, and what to go back to should it fail.
pub(super) struct Writing {
    ticket: u64,
    thread: std::thread::JoinHandle<std::io::Result<()>>,
    before: Option<Playing>,
}

/// How many folders Change folder shows: with more, those deepest go under
/// the folder they are in.
const FOLDER_ROWS: usize = 6;

impl App {
    /// Takes the list as the playlist its file holds, once it is all here.
    pub fn note_listed(&mut self) {
        if self.playing.file.is_none() {
            if let Some(file) = self.options.listing.filelist.clone() {
                let found = lists::read(&file).unwrap_or_default();
                self.playing = Playing { file: Some(file), head: found.head, relative: found.relative, ..Playing::default() };
            }
        }
        if self.playing.file.is_some() && self.playing.saved.is_none() && !self.scanning() {
            self.playing.saved = Some(self.everything());
            self.look_for_missing();
        }
    }

    /// Whether the playlist is not as its file has it, or a folder's list
    /// is not as it was listed, by what was done to it here.
    pub(super) fn list_changed(&self) -> bool {
        let playing = &self.playing;
        if playing.file.is_none() {
            return playing.by_hand != 0;
        }
        let all = self.filter.as_ref().map_or(&self.list, |(_, all)| all);
        !playing.elsewhere.is_empty() || !playing.renamed.is_empty() || playing.saved.as_ref().is_some_and(|saved| saved != all)
    }

    /// What the playlist is called: its file's name.
    pub(super) fn playlist_name(&self) -> Option<String> {
        self.playing.file.as_ref().map(|file| file.file_name().unwrap_or(file.as_os_str()).to_string_lossy().into_owned())
    }

    /// A file now goes by another name, which the playlist's file does not
    /// know of.
    pub(super) fn note_renamed(&mut self, id: usize) {
        if self.playing.file.is_some() {
            self.playing.renamed.insert(id);
        }
    }

    // ---- Editing -------------------------------------------------------

    /// Makes a change to the list, for Undo to take back.
    pub(super) fn edit_list(&mut self, edit: ListEdit, event_loop: &ActiveEventLoop) -> bool {
        // The rest of a folder would come in and be put in order.
        if self.scanning() {
            self.toast("Still listing");
            return false;
        }
        self.playing.by_hand += 1;
        if let Some(back) = self.apply_edit(edit, event_loop) {
            self.did(Undo::List(back));
        }
        true
    }

    /// Takes back the last change to the list, or makes it again.
    pub(super) fn turn_edit(&mut self, edit: ListEdit, undoing: bool, event_loop: &ActiveEventLoop) {
        self.playing.by_hand += if undoing { -1 } else { 1 };
        let said = match &edit {
            ListEdit::PutBack(items) if items.len() == 1 => format!("  ·  {} back", self.name_of(items[0].0)),
            ListEdit::PutBack(items) => format!("  ·  {} back", items.len()),
            ListEdit::Drop(ids) => format!("  ·  {} removed", ids.len()),
            ListEdit::Place { id, .. } => format!("  ·  {}", self.name_of(*id)),
            ListEdit::Order { .. } => "  ·  order".to_string(),
            ListEdit::Paths(_) => "  ·  folder".to_string(),
        };
        let Some(back) = self.apply_edit(edit, event_loop) else { return };
        match undoing {
            true => self.redo.push(Redo::List(back)),
            false => self.undo.push(Undo::List(back)),
        }
        self.toast(format!("{}{said}", if undoing { "Undone" } else { "Redone" }));
    }

    /// Changes the list, and gives back the change that undoes it. None
    /// when nothing is left to show.
    fn apply_edit(&mut self, edit: ListEdit, event_loop: &ActiveEventLoop) -> Option<ListEdit> {
        let mut all = self.filter.as_ref().map(|(_, all)| all.clone());
        let mut list = self.list.clone();
        let mut fallback = self.pos;
        let back = match edit {
            ListEdit::Drop(ids) => {
                let gone: HashSet<usize> = ids.into_iter().collect();
                let places: HashMap<usize, usize> = list.iter().enumerate().filter(|(_, id)| gone.contains(id)).map(|(at, id)| (*id, at)).collect();
                let whole = all.as_ref().unwrap_or(&list);
                let items = whole.iter().enumerate().filter(|(_, id)| gone.contains(id)).map(|(at, id)| (*id, places.get(id).copied(), at)).collect();
                fallback -= places.values().filter(|at| **at < self.pos).count();
                list.retain(|id| !gone.contains(id));
                if let Some(all) = &mut all {
                    all.retain(|id| !gone.contains(id));
                }
                self.marks.retain(|id| !gone.contains(id));
                ListEdit::PutBack(items)
            }
            ListEdit::PutBack(items) => {
                let ids = items.iter().map(|(id, ..)| *id).collect();
                match &mut all {
                    Some(all) => {
                        insert_at(all, items.iter().map(|(id, _, at)| (*id, *at)).collect());
                        insert_at(&mut list, items.iter().filter_map(|(id, at, _)| Some((*id, (*at)?))).collect());
                    }
                    None => insert_at(&mut list, items.iter().map(|(id, _, at)| (*id, *at)).collect()),
                }
                ListEdit::Drop(ids)
            }
            ListEdit::Place { id, to } => {
                let from = list.iter().position(|other| *other == id)?;
                let was = all.is_some().then(|| ListEdit::Order { list: list.clone(), all: all.clone() });
                list.remove(from);
                let to = to.min(list.len());
                list.insert(to, id);
                // Among all the files, next to the same neighbor.
                if let Some(all) = &mut all {
                    all.retain(|other| *other != id);
                    let beside = |all: &[usize], at: usize| list.get(at).and_then(|near| all.iter().position(|other| other == near));
                    let at = to.checked_sub(1).and_then(|before| beside(all, before)).map(|at| at + 1).or_else(|| beside(all, to + 1));
                    all.insert(at.unwrap_or(0), id);
                }
                self.hand_order();
                was.unwrap_or(ListEdit::Place { id, to: from })
            }
            ListEdit::Order { list: order, all: whole } => {
                let was = ListEdit::Order { list: std::mem::replace(&mut list, order), all: all.take() };
                // The search it was made in may have been left since.
                all = match (&self.filter, whole) {
                    (Some((_, now)), None) => Some(now.clone()),
                    (Some(_), whole) => whole,
                    (None, Some(whole)) => {
                        list = whole;
                        None
                    }
                    (None, None) => None,
                };
                self.hand_order();
                was
            }
            ListEdit::Paths(paths) => ListEdit::Paths(self.change_paths(paths)),
        };
        self.put_list(list, all, fallback, event_loop).then_some(back)
    }

    /// The order is one made by hand: no sort's, and none to go back to.
    fn hand_order(&mut self) {
        (self.sort, self.reversed, self.shuffled) = (None, false, false);
        self.playing.arranged = true;
    }

    /// Puts another list in place of this one. The file on view stays so
    /// if it is still there, as does the row under the pointer.
    fn put_list(&mut self, list: Vec<usize>, all: Option<Vec<usize>>, fallback: usize, event_loop: &ActiveEventLoop) -> bool {
        let first = self.list_panel().map(|panel| panel.first);
        let viewed = self.id();
        let focus = self.grid.as_ref().and_then(|grid| self.list.get(grid.cursor).copied());
        self.list = list;
        if let (Some((_, kept)), Some(all)) = (&mut self.filter, all) {
            *kept = all;
        }
        if !self.refill(event_loop) {
            return false;
        }
        let fallback = if fallback < self.list.len() { fallback } else { 0 };
        self.pos = self.list.iter().position(|id| *id == viewed).unwrap_or(fallback);
        let cursor = focus.and_then(|focus| self.list.iter().position(|id| *id == focus)).unwrap_or(self.pos);
        if let Some(grid) = &mut self.grid {
            grid.cursor = cursor;
        }
        self.list_scroll = first.map(|first| (self.pos, self.list.len(), first));
        (self.row_target, self.list_hover) = (None, None);
        if self.id() != viewed {
            self.error = None;
            self.reset_view();
        }
        self.request();
        self.refresh();
        self.redraw();
        true
    }

    /// Takes files out of the list, the files themselves left as they are.
    pub(super) fn remove_from_list(&mut self, ids: Vec<usize>, event_loop: &ActiveEventLoop) {
        let said = match ids.as_slice() {
            [] => return,
            // The last of them leaves nothing to show: jog quits, as ever.
            [only] => format!("Removed  ·  {}", self.name_of(*only)),
            many if many.len() >= self.total() => return self.toast("Nothing would be left"),
            many => format!("Removed {}", many.len()),
        };
        if self.edit_list(ListEdit::Drop(ids), event_loop) {
            self.toast_with(said, vec![("Undo".into(), ToastLink::Undo)]);
        }
    }

    /// Moves a file to another place in the list. With the arrows, one move
    /// after another is undone as one.
    pub(super) fn place_in_list(&mut self, id: usize, to: usize, by_keys: bool, event_loop: &ActiveEventLoop) {
        let from = self.list.iter().position(|other| *other == id);
        if from.is_none_or(|from| from == to) || to >= self.list.len() {
            return;
        }
        let again = by_keys && matches!(self.undo.last(), Some(Undo::List(ListEdit::Place { id: last, .. })) if *last == id) && self.filter.is_none();
        match again {
            true => drop(self.apply_edit(ListEdit::Place { id, to }, event_loop)),
            false => drop(self.edit_list(ListEdit::Place { id, to }, event_loop)),
        }
    }

    /// Alt with Up or Down: the row picked one place up or down.
    pub(super) fn nudge_in_list(&mut self, down: bool, event_loop: &ActiveEventLoop) {
        let at = self.focus();
        let Some(to) = (if down { Some(at + 1) } else { at.checked_sub(1) }) else { return };
        self.place_in_list(self.list[at], to, true, event_loop);
        // It stays in view.
        if let Some(panel) = self.list_panel() {
            let first = panel.first.clamp((to + 1).saturating_sub(panel.rows), to.max(panel.first.min(to)));
            self.list_scroll = Some((self.pos, self.list.len(), first.min(self.list.len() - panel.rows)));
        }
    }

    /// The marked files before all others, in the order they have.
    pub(super) fn marks_to_top(&mut self, event_loop: &ActiveEventLoop) {
        let lift = |ids: &[usize]| -> Vec<usize> {
            let (mut top, rest): (Vec<usize>, Vec<usize>) = ids.iter().partition(|id| self.marks.contains(id));
            top.extend(rest);
            top
        };
        let (list, all) = (lift(&self.list), self.filter.as_ref().map(|(_, all)| lift(all)));
        let count = self.marks.len();
        if count > 0 && self.edit_list(ListEdit::Order { list, all }, event_loop) {
            self.list_scroll = Some((self.pos, self.list.len(), 0));
            self.toast_with(format!("{count} to the top"), vec![("Undo".into(), ToastLink::Undo)]);
        }
    }

    /// The playlist as its file has it, everything done since let go.
    pub(super) fn back_to_saved(&mut self, event_loop: &ActiveEventLoop) {
        let Some(saved) = self.playing.saved.clone() else { return self.toast("Not saved yet") };
        if self.filter.is_some() {
            self.clear_filter(true);
        }
        let paths: Vec<(usize, PathBuf)> = self.playing.elsewhere.drain().collect();
        self.change_paths(paths);
        self.playing.elsewhere.clear();
        (self.playing.by_hand, self.playing.arranged) = (0, false);
        self.forget_edits();
        (self.sort, self.reversed, self.shuffled) = (None, false, false);
        if self.put_list(saved, None, 0, event_loop) {
            self.toast("As saved");
        }
    }

    /// Lets go of the changes to this list that Undo and Redo have: they
    /// are no good to another.
    pub(super) fn forget_edits(&mut self) {
        self.undo.retain(|undo| !matches!(undo, Undo::List(_)));
        self.redo.retain(|redo| !matches!(redo, Redo::List(_)));
    }

    // ---- Saving ----------------------------------------------------------

    /// Saves the playlist where it came from, or asks where to.
    pub(super) fn save_playlist(&mut self) {
        // With only its pictures or its videos listed, the rest of it
        // would be lost.
        match self.playing.file.clone().filter(|_| self.options.listing.only.is_none()) {
            None => self.ask_save(),
            Some(_) if !self.list_changed() => self.toast("Nothing to save"),
            Some(file) => self.write_playlist(file, false),
        }
    }

    /// Asks where to save the list, or the marked files as one of their own.
    pub(super) fn ask_save(&mut self) {
        let marked = !self.marks.is_empty();
        let near = match (&self.playing.file, self.options.paths.as_slice()) {
            (Some(file), _) => std::path::absolute(file).unwrap_or_else(|_| file.clone()),
            (None, [only]) if only.is_dir() => only.canonicalize().unwrap_or_else(|_| only.clone()).with_extension("txt"),
            _ => std::env::current_dir().unwrap_or_default().join("playlist.txt"),
        };
        let near = match marked {
            true => near.with_file_name(format!("{}-marked.{}", near.file_stem().unwrap_or_default().to_string_lossy(), near.extension().unwrap_or_default().to_string_lossy())),
            false => near,
        };
        let shown = match crate::remote::split(&near) {
            Some(_) => crate::remote::shown(&near),
            None => home_dir(&near),
        };
        let text: Vec<char> = shown.chars().collect();
        let end = text.iter().rposition(|letter| *letter == '.').unwrap_or(text.len());
        self.replace_asked = None;
        self.recent_pick = Some(usize::from(self.playing.relative));
        self.prompt = Some(Prompt { id: self.id(), kind: PromptKind::SaveList { marked }, field: TextField::new(text, end) });
        (self.menu, self.palette) = (None, None);
        self.redraw();
    }

    /// The two ways of writing paths, under the box that asks where to.
    pub(super) fn path_choices(&self, typed: &str) -> Vec<String> {
        let path = &self.files[self.id()];
        let to = typed_path(typed);
        let dir = std::path::absolute(to.parent().unwrap_or(Path::new("."))).unwrap_or_default();
        [("Full", false), ("Relative", true)].map(|(name, relative)| format!("{name}  ·  {}", lists::written(path, &dir, relative).display())).to_vec()
    }

    /// Enter in that box. A file there already is only replaced when asked
    /// again.
    pub(super) fn finish_save(&mut self, marked: bool, typed: &str) {
        let typed = typed.trim();
        if typed.is_empty() {
            return;
        }
        let mut to = typed_path(typed);
        if to.is_dir() || typed.ends_with('/') {
            return self.toast("A name too");
        }
        if files::is_known(&to) {
            return self.toast("A picture or video by its name");
        }
        if to.extension().is_none() {
            to.as_mut_os_string().push(".txt");
        }
        let own = self.playing.file.as_ref().is_some_and(|file| !marked && std::path::absolute(file).ok() == std::path::absolute(&to).ok());
        if to.exists() && !own && self.replace_asked.as_deref() != Some(typed) {
            self.replace_asked = Some(typed.to_string());
            return;
        }
        self.prompt = None;
        self.playing.relative = self.recent_pick == Some(1);
        self.write_playlist(to, marked);
    }

    /// Writes the playlist on a thread of its own, as if it were done: it
    /// is said, and all put back, should it fail.
    fn write_playlist(&mut self, to: PathBuf, marked: bool) {
        let all = self.everything();
        let ids: Vec<usize> = all.iter().copied().filter(|id| !marked || self.marks.contains(id)).collect();
        let count = ids.len();
        if self.dry(|_| vec![format!("write the list of {count} files to {}", to.display())], "would save the list") {
            return;
        }
        let to = std::path::absolute(&to).unwrap_or(to);
        self.finish_writing();
        let paths: Vec<PathBuf> = ids.iter().map(|id| self.files[*id].clone()).collect();
        let (head, relative, proxy, place) = (self.playing.head.clone(), self.playing.relative, self.proxy.clone(), to.clone());
        static TICKETS: atomic::AtomicU64 = atomic::AtomicU64::new(0);
        let ticket = TICKETS.fetch_add(1, atomic::Ordering::Relaxed);
        let thread = std::thread::spawn(move || {
            let result = lists::write(&place, &paths, if marked { &[][..] } else { &head[..] }, relative);
            match &result {
                Ok(()) => println!("[playlist] {}", place.display()),
                Err(error) => eprintln!("jog: cannot write {}: {error}", place.display()),
            }
            let _ = proxy.send_event(Event::ListSaved(ticket));
            result
        });
        let before = (!marked).then(|| self.playing.clone());
        self.writing = Some(Writing { ticket, thread, before });
        self.toast(format!("Saved {}  ·  {count} files", short_dir(&to)));
        if marked {
            return;
        }
        let arranged = self.playing.arranged;
        self.playing = Playing { file: Some(to.clone()), head: std::mem::take(&mut self.playing.head), relative, saved: Some(all), arranged, ..Playing::default() };
        // From here on it is the playlist that is open: what a refresh
        // reads, and a session comes back to.
        (self.options.paths, self.options.listing.filelist, self.options.listing.only) = (Vec::new(), Some(to.clone()), None);
        let name = to.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        // A workspace of the config file stays what it is.
        if self.spaces[self.space].saved {
            let space = list_space(name, Vec::new(), Some(to));
            self.spaces.push(space);
            self.space = self.spaces.len() - 1;
        } else {
            let space = &mut self.spaces[self.space];
            (space.name, space.paths, space.filelist) = (name, Vec::new(), Some(to));
        }
        if self.watch.is_some() {
            self.set_watch(true);
        }
    }

    /// A playlist written, or not.
    pub(super) fn list_saved(&mut self, ticket: u64) {
        if self.writing.as_ref().is_some_and(|writing| writing.ticket == ticket) {
            self.finish_writing();
        }
    }

    /// Waits for a playlist being written. Whether it was: if not, that is
    /// said, and the playlist is one not saved again.
    pub(super) fn finish_writing(&mut self) -> bool {
        let Some(writing) = self.writing.take() else { return true };
        let reason = match writing.thread.join() {
            Ok(Ok(())) => return true,
            Ok(Err(error)) => error.to_string(),
            Err(_) => "it broke off".to_string(),
        };
        if let Some(before) = writing.before {
            self.playing.saved = before.saved.or_else(|| Some(Vec::new()));
            self.playing.by_hand += before.by_hand.max(1);
            self.playing.elsewhere.extend(before.elsewhere);
            self.playing.renamed.extend(before.renamed);
        }
        self.toast(format!("Not saved · {reason}"));
        false
    }

    /// Whether quitting would lose what was done to a playlist by hand. A
    /// folder's list is not asked about, nor an order only looked at.
    fn would_lose(&self) -> bool {
        self.playing.file.is_some() && self.list_changed() && (self.playing.by_hand != 0 || !self.playing.renamed.is_empty())
    }

    /// Quits, unless there is a playlist to be saved first: then that is
    /// asked.
    pub(super) fn ask_leave(&mut self, event_loop: &ActiveEventLoop) {
        let asking = self.confirm.as_ref().is_some_and(|confirm| confirm.kind == ConfirmKind::Leave);
        if asking || !self.would_lose() || self.options.dry_run {
            return self.leave(event_loop);
        }
        let question = format!("Save {}?", self.playlist_name().unwrap_or_default());
        (self.menu, self.palette, self.prompt, self.help) = (None, None, None, false);
        self.confirm = Some(Confirm { question, note: self.what_changed(), kind: ConfirmKind::Leave, at: 2, drawn: Vec::new() });
        self.redraw();
    }

    /// What is different from how it was saved, in few words.
    fn what_changed(&self) -> String {
        let saved = self.playing.saved.as_deref().unwrap_or_default();
        let all = self.everything();
        let (was, is): (HashSet<usize>, HashSet<usize>) = (saved.iter().copied().collect(), all.iter().copied().collect());
        let mut words = Vec::new();
        for (count, word) in [(was.difference(&is).count(), "removed"), (is.difference(&was).count(), "added"), (self.playing.renamed.len(), "renamed")] {
            if count > 0 {
                words.push(format!("{count} {word}"));
            }
        }
        if saved.iter().filter(|id| is.contains(id)).ne(all.iter().filter(|id| was.contains(id))) {
            words.push("reordered".to_string());
        }
        if !self.playing.elsewhere.is_empty() {
            words.push("folder changed".to_string());
        }
        words.join("  ·  ")
    }

    // ---- Opening and adding ----------------------------------------------

    pub(super) fn ask_list_path(&mut self, adding: bool) {
        let kind = if adding { PromptKind::AddFiles } else { PromptKind::OpenList };
        self.prompt = Some(Prompt { id: self.id(), kind, field: TextField::default() });
        (self.menu, self.palette) = (None, None);
        self.redraw();
    }

    /// Ctrl+O: the box for a file, folder, playlist or address. A path or
    /// an address on the clipboard is in it already, to be opened with
    /// Enter or typed over; read off the main thread, as a clipboard's
    /// owner can be slow to answer.
    pub(super) fn ask_open(&mut self) {
        self.ask_list_path(false);
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let Some(text) = ops::clipboard() else { return };
            let text = text.trim();
            let one = !text.is_empty() && !text.contains('\n');
            if one && lists::from_text(text.as_bytes()).first().is_some_and(|path| openable(path)) {
                let _ = proxy.send_event(Event::OpenSuggested(text.to_string()));
            }
        });
    }

    /// The clipboard's path or address, put in the Open box if it is
    /// still up and nothing has been typed in it.
    pub(super) fn open_suggested(&mut self, text: String) {
        let Some(prompt) = &mut self.prompt else { return };
        if prompt.kind != PromptKind::OpenList || !prompt.field.text.is_empty() {
            return;
        }
        let text: Vec<char> = text.chars().collect();
        prompt.field = TextField::new(text.clone(), text.len());
        prompt.field.anchor = Some(0);
        self.redraw();
    }

    /// Ctrl+V: what the clipboard names, a path or an address a line,
    /// opened as Ctrl+O would.
    pub(super) fn open_clipboard(&mut self) {
        self.open_from(true, || ops::clipboard().unwrap_or_default());
    }

    /// Opens a playlist, a folder, a file or an address, or several a
    /// line, in place of what is open, which is gone back to as a
    /// workspace is.
    pub(super) fn open_list(&mut self, typed: &str) {
        let typed = typed.to_string();
        self.open_from(false, move || typed);
    }

    fn open_from(&mut self, pasted: bool, text: impl FnOnce() -> String + Send + 'static) {
        let (recursive, proxy) = (self.options.listing.recursive, self.proxy.clone());
        std::thread::spawn(move || {
            let named = lists::from_text(text().trim().as_bytes());
            let missing = named.iter().find(|path| !openable(path));
            let said = match (named.is_empty(), missing) {
                (true, _) if pasted => Some("Clipboard empty".to_string()),
                (true, _) => return,
                (false, Some(_)) if pasted && named.len() == 1 => Some("No path or address on the clipboard".to_string()),
                (false, Some(path)) => Some(format!("Not there · {}", short_dir(path))),
                (false, None) => None,
            };
            if let Some(said) = said {
                let _ = proxy.send_event(Event::ListOpened(Err(said)));
                return;
            }
            let (filelist, paths) = match &named[..] {
                [one] if lists::is_list(one) => (Some(one.clone()), Vec::new()),
                _ => (None, named),
            };
            let files = list_now(&paths, filelist.clone(), recursive);
            let _ = proxy.send_event(Event::ListOpened(Ok(Opened { filelist, paths, files })));
        });
    }

    pub(super) fn list_opened(&mut self, opened: Result<Opened, String>) {
        let Opened { filelist, paths, files } = match opened {
            Ok(opened) if !opened.files.is_empty() => opened,
            Ok(_) => return self.toast("Nothing in it to show"),
            Err(said) => return self.toast(said),
        };
        if self.scanning() {
            return self.toast("Still listing");
        }
        let from = filelist.as_ref().or(paths.first()).cloned().unwrap_or_default();
        let name = from.canonicalize().unwrap_or(from).file_stem().unwrap_or_default().to_string_lossy().into_owned();
        // Opened before in this run: that one, as it was left.
        let known = self.spaces.iter().position(|space| !space.saved && space.filelist == filelist && space.paths == paths && (space.kept.is_some() || space.filelist.is_some()));
        if let Some(known) = known {
            return self.switch_space(known);
        }
        let list = self.ids_for(files);
        let mut space = list_space(name, paths, filelist);
        space.kept = Some(Kept { list, pos: 0, cursor: 0, filter: None, filter_from: Vec::new(), sort: None, reversed: false, shuffled: false, playing: Playing::default() });
        space.recursive = self.options.listing.recursive;
        self.spaces.push(space);
        self.switch_space(self.spaces.len() - 1);
    }

    /// Adds a file, a folder's files or another playlist's to the end.
    pub(super) fn add_to_list(&mut self, typed: &str) {
        let path = typed_path(typed.trim());
        if path.as_os_str().is_empty() {
            return;
        }
        let (recursive, proxy) = (self.options.listing.recursive, self.proxy.clone());
        std::thread::spawn(move || drop(proxy.send_event(Event::ListAdded(list_now(&[path], None, recursive)))));
    }

    pub(super) fn list_added(&mut self, found: Vec<PathBuf>, event_loop: &ActiveEventLoop) {
        if found.is_empty() {
            return self.toast("Nothing there to add");
        }
        let ids = self.ids_for(found);
        let listed: HashSet<usize> = self.everything().into_iter().collect();
        let mut seen = HashSet::new();
        let new: Vec<usize> = ids.into_iter().filter(|id| !listed.contains(id) && seen.insert(*id)).collect();
        if new.is_empty() {
            return self.toast("In the list already");
        }
        let (count, end) = (new.len(), self.total());
        // A search is left for them, or they would not be seen.
        if self.filter.is_some() {
            self.clear_filter(true);
        }
        let items = new.into_iter().enumerate().map(|(at, id)| (id, None, end + at)).collect();
        if self.edit_list(ListEdit::PutBack(items), event_loop) {
            self.look_for_missing();
            self.toast_with(format!("Added {count}"), vec![("Undo".into(), ToastLink::Undo)]);
        }
    }

    // ---- Files that are not there ------------------------------------------

    /// Looks, on another thread, for the playlist's files that are not
    /// where it has them. In a folder as it was listed there are none.
    pub(super) fn look_for_missing(&mut self) {
        if self.playing.file.is_none() && self.playing.by_hand == 0 {
            return self.missing.clear();
        }
        let paths: Vec<(usize, PathBuf)> = self.everything().into_iter().map(|id| (id, self.files[id].clone())).filter(|(_, path)| !files::is_url(path)).collect();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let gone = if paths.len() >= 64 {
                use rayon::prelude::*;
                paths.into_par_iter().filter(|(_, path)| !path.exists()).collect()
            } else {
                paths.into_iter().filter(|(_, path)| !path.exists()).collect()
            };
            let _ = proxy.send_event(Event::ListMissing(gone));
        });
    }

    pub(super) fn list_missing(&mut self, gone: Vec<(usize, PathBuf)>) {
        self.missing = gone.into_iter().filter(|(id, path)| self.files[*id] == *path).map(|(id, _)| id).collect();
        self.redraw();
    }

    /// How many of the files listed are not there.
    pub(super) fn missing_count(&self) -> usize {
        match self.missing.is_empty() {
            true => 0,
            false => self.filter.as_ref().map_or(&self.list, |(_, all)| all).iter().filter(|id| self.missing.contains(id)).count(),
        }
    }

    pub(super) fn remove_missing(&mut self, event_loop: &ActiveEventLoop) {
        let ids = self.everything().into_iter().filter(|id| self.missing.contains(id)).collect();
        self.remove_from_list(ids, event_loop);
    }

    // ---- Change folder -------------------------------------------------------

    /// Has files be elsewhere, and gives back where they were.
    fn change_paths(&mut self, paths: Vec<(usize, PathBuf)>) -> Vec<(usize, PathBuf)> {
        let mut were = Vec::with_capacity(paths.len());
        for (id, path) in paths {
            let was = self.files[id].clone();
            // Back where its file has it, it is no change.
            let saved = self.playing.elsewhere.entry(id).or_insert_with(|| was.clone());
            if *saved == path {
                self.playing.elsewhere.remove(&id);
            }
            self.loader.set_path(id, path.clone());
            self.loader.invalidate(id);
            self.files[id] = path;
            self.durations.remove(&id);
            self.missing.remove(&id);
            were.push((id, was));
        }
        if were.iter().any(|(id, _)| *id == self.id()) {
            (self.error, self.meta, self.meta_asked) = (None, None, None);
        }
        self.sizes.clear();
        self.look_for_missing();
        were
    }

    /// Opens the box that says which folders the list has files in, for any
    /// to be said to be elsewhere.
    pub(super) fn ask_change_folder(&mut self) {
        let all = self.everything();
        let mut folders: Vec<PathBuf> = all.iter().map(|id| &self.files[*id]).filter(|path| !files::is_url(path)).filter_map(|path| path.parent()).map(Path::to_path_buf).collect();
        folders.sort();
        folders.dedup();
        gather_folders(&mut folders, FOLDER_ROWS);
        let mut rows: Vec<FolderRow> = folders.into_iter().map(|from| FolderRow { field: TextField::default(), from, ids: Vec::new(), lost: 0, found: None }).collect();
        for id in all {
            // The closest folder it is under.
            let path = &self.files[id];
            let row = rows.iter_mut().filter(|row| !files::is_url(path) && path.starts_with(&row.from)).max_by_key(|row| row.from.components().count());
            if let Some(row) = row {
                row.ids.push(id);
                row.lost += usize::from(self.missing.contains(&id));
            }
        }
        rows.retain(|row| !row.ids.is_empty());
        if rows.is_empty() {
            return self.toast("No folders in it");
        }
        // Those with files missing are what it was opened for.
        rows.sort_by_key(|row| std::cmp::Reverse(row.lost));
        for row in &mut rows {
            let text: Vec<char> = home_dir(&std::path::absolute(&row.from).unwrap_or_else(|_| row.from.clone())).chars().collect();
            row.field = TextField::new(text.clone(), text.len());
        }
        self.folder_moves = Some(FolderMoves { rows, at: 0, ticket: 0, drawn: Vec::new() });
        self.prompt = Some(Prompt { id: self.id(), kind: PromptKind::ChangeFolder, field: TextField::default() });
        (self.menu, self.palette) = (None, None);
        self.redraw();
    }

    /// A key in that box: Up and Down go between the folders, Tab finishes
    /// a name, Enter has it be so.
    pub(super) fn folder_key(&mut self, key: Key<&str>, event_loop: &ActiveEventLoop) {
        let Some(moves) = &mut self.folder_moves else { return self.prompt = None };
        let (at, last) = (moves.at, moves.rows.len() - 1);
        let row = &mut moves.rows[at];
        let before = row.field.string();
        match key {
            Key::Named(NamedKey::Escape) => {
                (self.prompt, self.folder_moves) = (None, None);
                return self.redraw();
            }
            Key::Named(NamedKey::Enter) => return self.finish_folders(event_loop),
            Key::Named(NamedKey::ArrowUp) => moves.at = at.checked_sub(1).unwrap_or(last),
            Key::Named(NamedKey::ArrowDown) => moves.at = if at == last { 0 } else { at + 1 },
            Key::Named(NamedKey::Tab) => {
                let typed: String = row.field.text[..row.field.cursor].iter().collect();
                if let Some(done) = complete_folder(Path::new(""), &typed) {
                    let after = row.field.text.split_off(row.field.cursor);
                    row.field.cursor = done.chars().count();
                    row.field.text = done.chars().chain(after).collect();
                    row.field.anchor = None;
                }
            }
            key => drop(row.field.key(key, self.modifiers)),
        }
        self.look_in_folder(at, &before);
        self.redraw();
    }

    /// Counts, on another thread, how many of a row's files are in the
    /// folder typed for it, if that has changed.
    fn look_in_folder(&mut self, at: usize, before: &str) {
        let Some(moves) = &mut self.folder_moves else { return };
        let typed = moves.rows[at].field.string();
        if typed == before {
            return;
        }
        moves.ticket += 1;
        moves.rows[at].found = None;
        let (ticket, proxy) = (moves.ticket, self.proxy.clone());
        let paths: Vec<PathBuf> = moved_files(&moves.rows[at], &self.files).into_iter().map(|(_, path)| path).collect();
        std::thread::spawn(move || {
            let found = paths.iter().filter(|path| path.exists()).count();
            let _ = proxy.send_event(Event::FolderFound(ticket, at, found));
        });
    }

    pub(super) fn folder_found(&mut self, ticket: u64, at: usize, found: usize) {
        if let Some(moves) = self.folder_moves.as_mut().filter(|moves| moves.ticket == ticket) {
            moves.rows[at].found = Some(found);
            self.redraw();
        }
    }

    fn finish_folders(&mut self, event_loop: &ActiveEventLoop) {
        self.prompt = None;
        let Some(moves) = self.folder_moves.take() else { return };
        let paths: Vec<(usize, PathBuf)> = moves.rows.iter().flat_map(|row| moved_files(row, &self.files)).filter(|(id, path)| self.files[*id] != *path).collect();
        let count = paths.len();
        if count > 0 && self.edit_list(ListEdit::Paths(paths), event_loop) {
            self.toast_with(format!("Folder changed  ·  {count} files"), vec![("Undo".into(), ToastLink::Undo)]);
        }
        self.redraw();
    }

    /// A press in that box goes to the folder pressed.
    pub(super) fn folder_press(&mut self) {
        let (x, y) = (self.mouse.0 as i32, self.mouse.1 as i32);
        let Some(moves) = &mut self.folder_moves else { return };
        if let Some(at) = moves.drawn.iter().position(|[left, top, w, h]| (*left..left + w).contains(&x) && (*top..top + h).contains(&y)) {
            moves.at = at;
            self.redraw();
        }
    }

    /// Draws that box in the middle of the window: a folder a row, where it
    /// is said to be beside it, and how many of its files are there.
    pub(super) fn draw_folder_moves(&mut self, canvas: &mut Canvas, text: &mut Text, px: u32) {
        let Some(moves) = &mut self.folder_moves else { return };
        let (pad, line, small) = (px as i32, Text::line_height(px), (px * 5 / 6).max(11));
        let hint = "Enter to change  ·  ↑ ↓ the next  ·  Tab completes  ·  Esc to cancel";
        let width = (px as i32 * 54).min(canvas.width - 2 * pad);
        let row_height = line + pad * 3 / 2;
        let height = pad + line + pad / 2 + moves.rows.len() as i32 * row_height + 2 * line + pad * 3 / 2;
        let (left, top) = ((canvas.width - width) / 2, (canvas.height - height) / 2);
        panel(canvas, left, top, width, height, pad);
        let inner = left + pad * 3 / 2;
        text.draw_strong(canvas, inner, top + pad, px, TEXT_COLOR, &format!("{}  Change folder", commands::icons::FOLDER_INPUT));
        let count_width = text.width("0000 missing", px) + pad;
        let from_width = (width - 3 * pad - count_width) * 2 / 5;
        let field_left = inner + from_width + pad * 2;
        let field_width = left + width - pad * 3 / 2 - count_width - field_left;
        moves.drawn.clear();
        for (at, row) in moves.rows.iter().enumerate() {
            let place = [field_left, top + pad + line + pad / 2 + at as i32 * row_height, field_width, line + pad];
            let word = place[1] + pad / 2;
            let changed = moved_to(row) != row.from;
            let from = short_dir(&row.from);
            let color = if row.lost > 0 { MARK_COLOR } else { TEXT_COLOR };
            let from = clipped(text, &from, from_width, px);
            text.draw(canvas, inner, word, px, color, &from);
            text.draw(canvas, field_left - pad * 3 / 2, word, px, DIM_TEXT_COLOR, "→");
            let active = at == moves.at;
            canvas.round_fill(place[0], place[1], place[2], place[3], pad / 2, 0x141518, 256);
            canvas.round_outline(place[0], place[1], place[2], place[3], pad / 2, if active { 2 } else { 1 }, if active { accent() } else { MENU_EDGE_COLOR });
            // The end of a long one is what differs: cut from its start.
            let room = field_width - pad;
            let from = (0..row.field.text.len()).find(|from| text.width(&row.field.text[*from..].iter().collect::<String>(), px) <= room).unwrap_or(0);
            let from = from.min(row.field.cursor);
            if from == 0 && active {
                draw_selection(canvas, text, &row.field, place[0] + pad / 2, word, px);
            }
            let typed: String = row.field.text[from..].iter().collect();
            let typed = clipped(text, &typed, room, px);
            text.draw(canvas, place[0] + pad / 2, word, px, TEXT_COLOR, &typed);
            if active {
                let before: String = row.field.text[from..row.field.cursor].iter().collect();
                canvas.fill(place[0] + pad / 2 + text.width(&before, px), word, (px as i32 / 10).max(2), line, TEXT_COLOR);
            }
            let total = row.ids.len();
            let (said, color) = match (changed, row.found) {
                (false, _) if row.lost > 0 => (format!("{} missing", row.lost), MARK_COLOR),
                (false, _) => (total.to_string(), DIM_TEXT_COLOR),
                (true, None) => ("…".to_string(), DIM_TEXT_COLOR),
                (true, Some(found)) => (format!("{found} of {total}"), if found == total { KEPT_COLOR } else { MARK_COLOR }),
            };
            let said_left = left + width - pad * 3 / 2 - text.width(&said, px);
            text.draw(canvas, said_left, word, px, color, &said);
            moves.drawn.push(place);
        }
        let foot = top + height - pad - 2 * line;
        text.draw(canvas, inner, foot, small, DIM_TEXT_COLOR, "Files stay where they are  ·  only the list changes");
        let hint = clipped(text, hint, width - 3 * pad, small);
        text.draw(canvas, inner, foot + line, small, DIM_TEXT_COLOR, &hint);
    }

    // ---- A row taken hold of ---------------------------------------------------

    /// The row whose number, at its left end, is at a window position: what
    /// it is taken hold of by.
    pub(super) fn list_grip_at(&self, x: f64, y: f64) -> Option<usize> {
        let panel = self.list_panel()?;
        self.list_row_at(x, y).filter(|_| (x as i32) - panel.left < self.list_numbers.get())
    }

    /// The row whose cross, before its menu, is at a window position.
    pub(super) fn list_cross_at(&self, x: f64, y: f64) -> Option<usize> {
        let panel = self.list_panel()?;
        let pos = self.list_row_at(x, y)?;
        let room = panel.px as i32 * 2;
        let before = if files::is_video(&self.files[self.list[pos]]) { 3 } else { 2 };
        let right = panel.width - room * before;
        (right - room..right).contains(&(x as i32 - panel.left)).then_some(pos)
    }

    /// A row held follows the pointer: where it would go is under it, and
    /// past either end the list scrolls.
    pub(super) fn drag_row(&mut self, y: f64) {
        let Some(panel) = self.list_panel() else { return };
        let Some(Drag::Row { over, from_y, moved, .. }) = &mut self.drag else { return };
        *moved |= (y - *from_y).abs() > f64::from(panel.row_height) / 3.0;
        let row = (y as i32 - panel.top).div_euclid(panel.row_height);
        let last = panel.rows as i32 - 1;
        let first = match row {
            row if row < 0 => panel.first.saturating_sub(1),
            row if row > last => (panel.first + 1).min(self.list.len() - panel.rows),
            _ => panel.first,
        };
        *over = first + row.clamp(0, last) as usize;
        self.list_scroll = Some((self.pos, self.list.len(), first));
        self.list_hover = None;
        self.redraw();
    }

    /// A row let go of: put where it is, or, not having moved, gone to.
    pub(super) fn drop_row(&mut self, event_loop: &ActiveEventLoop) {
        let Some(Drag::Row { id, over, moved, .. }) = self.drag.take() else { return };
        match moved {
            true => self.place_in_list(id, over, false, event_loop),
            false => {
                let Some(pos) = self.list.iter().position(|other| *other == id) else { return };
                let first = self.list_panel().map(|panel| panel.first);
                self.go_to(pos, pos > self.pos);
                self.list_scroll = first.map(|first| (self.pos, self.list.len(), first));
            }
        }
        self.redraw();
    }
}

/// Where a row of Change folder has its folder be.
fn moved_to(row: &FolderRow) -> PathBuf {
    let typed = row.field.string();
    let to = typed_path(typed.trim());
    // As it was, however it is spelled.
    match typed.trim().is_empty() || std::path::absolute(&to).ok() == std::path::absolute(&row.from).ok() {
        true => row.from.clone(),
        false => to,
    }
}

fn moved_files(row: &FolderRow, files: &[PathBuf]) -> Vec<(usize, PathBuf)> {
    let to = moved_to(row);
    row.ids.iter().filter_map(|id| Some((*id, to.join(files[*id].strip_prefix(&row.from).ok()?)))).collect()
}

/// What is typed as a path: from home, or on a machine that is open.
/// Whether a path or address named can be opened: a playlist, a file or
/// folder that is there, or an address.
fn openable(path: &Path) -> bool {
    lists::is_list(path) || files::is_url(path) || path.exists()
}

fn typed_path(typed: &str) -> PathBuf {
    if files::is_url(Path::new(typed)) {
        return PathBuf::from(typed);
    }
    crate::remote::mounted_path(typed, &std::env::current_dir().unwrap_or_default()).unwrap_or_else(|| crate::options::expand_home(typed))
}

/// A path whole, home as `~`: to be typed over.
fn home_dir(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_ref().and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => crate::remote::shown(path),
    }
}

/// Lists a playlist or paths, web addresses looked at first. For a thread.
fn list_now(paths: &[PathBuf], filelist: Option<PathBuf>, recursive: bool) -> Vec<PathBuf> {
    let mut addresses = paths.to_vec();
    if let Some(Ok(found)) = filelist.as_ref().map(|file| lists::read(file)) {
        addresses.extend(found.paths);
    }
    files::probe_urls(&addresses);
    files::collect(paths, &files::Listing { recursive, filelist, ..files::Listing::default() }).files
}

fn list_space(name: String, paths: Vec<PathBuf>, filelist: Option<PathBuf>) -> Space {
    Space { name, paths, recursive: false, sort: None, reverse: false, key: None, start: Start::Resume, filelist, saved: false, kept: None, caption: None, spot: None, asked: false }
}

/// Puts each of `items`, in the order of their places, where it was.
fn insert_at(list: &mut Vec<usize>, items: Vec<(usize, usize)>) {
    let old = std::mem::take(list);
    list.reserve(old.len() + items.len());
    let mut old = old.into_iter();
    for (id, at) in items {
        let before = at.saturating_sub(list.len());
        list.extend(old.by_ref().take(before));
        list.push(id);
    }
    list.extend(old);
}

/// Folders made no more than `most`, the deepest first giving way to the
/// one they are in.
fn gather_folders(folders: &mut Vec<PathBuf>, most: usize) {
    while folders.len() > most {
        let Some(at) = (0..folders.len()).max_by_key(|at| folders[*at].components().count()) else { return };
        let depth = folders[at].components().count();
        let mut lifted = false;
        for folder in folders.iter_mut().filter(|folder| folder.components().count() == depth) {
            if let Some(parent) = folder.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                *folder = parent.to_path_buf();
                lifted = true;
            }
        }
        folders.sort();
        folders.dedup();
        if !lifted {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_taken_out_goes_back_where_it_was() {
        let whole: Vec<usize> = (0..10).collect();
        for gone in [vec![0], vec![9], vec![0, 1, 2], vec![3, 5, 9], vec![8, 9], (0..10).collect()] {
            let mut list: Vec<usize> = whole.iter().copied().filter(|id| !gone.contains(id)).collect();
            insert_at(&mut list, gone.iter().map(|id| (*id, *id)).collect());
            assert_eq!(list, whole, "{gone:?}");
        }
        // Past the end, when the list is shorter by now.
        let mut list = vec![1, 2];
        insert_at(&mut list, vec![(7, 9), (8, 10)]);
        assert_eq!(list, [1, 2, 7, 8]);
    }

    #[test]
    fn many_folders_are_gathered_under_the_ones_they_are_in() {
        let mut folders: Vec<PathBuf> = (0..9).map(|n| PathBuf::from(format!("/old/photos/day{n}"))).chain([PathBuf::from("/srv")]).collect();
        gather_folders(&mut folders, 6);
        assert_eq!(folders, [Path::new("/old/photos"), Path::new("/srv")]);
        let mut few = vec![PathBuf::from("/a"), PathBuf::from("/b/c")];
        gather_folders(&mut few, 6);
        assert_eq!(few.len(), 2);
        // Nothing above them to go to: left as they are.
        let mut bare: Vec<PathBuf> = (0..9).map(|n| PathBuf::from(format!("d{n}"))).collect();
        gather_folders(&mut bare, 6);
        assert_eq!(bare.len(), 9);
    }
}
