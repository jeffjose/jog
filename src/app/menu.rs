//! The menu: laid out, and driven from the keyboard and the mouse.

use super::*;

impl App {

    /// Opens a menu of `entries`. One with a title is keyboard-first: it
    /// sits in the middle of the window with its first item selected. One
    /// without opens at the pointer.
    pub(super) fn open_menu(&mut self, entries: &'static [Option<MenuItem>], title: Option<String>) {
        let at = (self.mouse.0 as i32, self.mouse.1 as i32);
        self.menu = Some(self.build_menu(entries, title, at));
    }

    /// Opens the menu belonging to the selected item, beside it. From the
    /// keyboard its first item is selected, ready for the arrow keys.
    pub(super) fn open_submenu(&mut self, select_first: bool) {
        let Some(menu) = &self.menu else { return };
        let Some(row) = menu.selected.map(|row| &menu.rows[row]) else { return };
        let Some(item) = row.item.filter(|item| !item.sub.is_empty()) else { return };
        let (left, right, top) = (menu.x, menu.x + menu.width - 1, menu.y + row.top - menu.px as i32 / 2);
        let (upward, row_bottom) = (menu.upward, menu.y + row.top + row.height + menu.px as i32 / 2);
        let mut sub = self.build_menu(item.sub, None, (right, top));
        // Where there is no room to the right, it opens to the left.
        if sub.x < right {
            sub.x = (left - sub.width + 1).max(0);
        }
        // From a menu that opened upwards, it ends at its row rather than
        // starting there.
        if upward {
            sub.y = (row_bottom - sub.height).max(0);
            sub.upward = true;
        }
        if select_first {
            sub.selected = sub.rows.iter().position(|row| row.item.is_some());
        }
        if let Some(menu) = &mut self.menu {
            menu.sub = Some(Box::new(sub));
        }
    }

    /// Lays out a menu of `entries` with its corner at `at`, or as near as
    /// the window allows; one with a title goes in the middle instead.
    pub(super) fn build_menu(&mut self, all_entries: &'static [Option<MenuItem>], title: Option<String>, at: (i32, i32)) -> Menu {
        let (width, height) = self.window_size();
        let px = ui_px(height);

        // Leave out what does not apply to the files in question: zooming a
        // video, say, or pausing a photo. A marked set can hold both kinds.
        let ids = if title.is_some() { self.targets() } else { vec![self.list[self.focus()]] };
        let videos = ids.iter().filter(|id| files::is_video(&self.files[**id])).count();
        let applies = |item: &MenuItem| match item.applies {
            Applies::Always => true,
            Applies::Images => videos < ids.len(),
            Applies::Videos => videos > 0,
            Applies::Filtered => self.filter.is_some(),
            Applies::Mixed => self.mixed(),
            Applies::ChangedFile => self.playing.file.is_some() && self.list_changed(),
            Applies::Missing => self.missing_count() > 0,
        };
        let mut entries: Vec<Option<&'static MenuItem>> = Vec::new();
        for entry in all_entries {
            match entry {
                Some(item) if applies(item) => entries.push(Some(item)),
                // A separator only after an item, so none double up.
                None if matches!(entries.last(), Some(Some(_))) => entries.push(None),
                _ => {}
            }
        }
        if matches!(entries.last(), Some(None)) {
            entries.pop();
        }

        let output = self.options.output_dir.as_deref().map(short_dir);
        let text = self.text.get_or_insert_with(Text::load);
        let (mut row_height, mut separator_height, pad) = (px as i32 * 2, px as i32 * 4 / 5, px as i32 / 2);
        // Rows with room around them, unless that would not fit the window:
        // then closer together.
        let (items, separators) = (entries.iter().flatten().count() as i32, entries.iter().filter(|entry| entry.is_none()).count() as i32);
        let rows_count = items + i32::from(title.is_some());
        if rows_count * row_height + separators * separator_height + 2 * pad > height as i32 {
            (row_height, separator_height) = (px as i32 * 9 / 5, px as i32 * 3 / 5);
        }

        let items = entries.iter().flatten();
        let label_width = items.clone().map(|i| text.width(&Self::label_for(i, output.as_deref()), px)).max().unwrap_or(0);
        let keys_width = items.map(|i| text.width(i.keys, px)).max().unwrap_or(0);
        let title_width = title.as_ref().map_or(0, |title| text.width(title, px));
        // Padding, a gutter for check marks, the label, a gap and the keys.
        let content_width = (px as i32 * 2 + label_width + px as i32 * 2 + keys_width).max(title_width);
        let menu_width = content_width + 2 * pad;

        let mut top = pad + if title.is_some() { row_height } else { 0 };
        let mut rows = Vec::new();
        for &item in &entries {
            let row_height = if item.is_some() { row_height } else { separator_height };
            rows.push(MenuRow { top, height: row_height, item });
            top += row_height;
        }
        let menu_height = top + pad;

        let centered = ((width as i32 - menu_width) / 2, (height as i32 - menu_height) / 2);
        let (x, y) = if title.is_some() { centered } else { at };
        Menu {
            x: x.clamp(0, (width as i32 - menu_width).max(0)),
            y: y.clamp(0, (height as i32 - menu_height).max(0)),
            width: menu_width,
            height: menu_height,
            px,
            selected: title.as_ref().and(rows.iter().position(|row| row.item.is_some())),
            rows,
            title,
            sub: None,
            upward: false,
        }
    }

    /// The playlist's menu, under its name.
    pub(super) fn open_playlist_menu(&mut self) {
        self.menu = None;
        let heading = self.list_extra.borrow().iter().find(|button| button.command == Command::PlaylistMenu).map(|button| (button.x, button.y + button.height));
        let left = self.list_panel().map_or(0, |panel| panel.left);
        let popped = self.popped(Popped::List);
        match heading.filter(|_| !popped) {
            Some((x, y)) => self.menu = Some(self.build_menu(commands::PLAYLIST, None, (left + x, y))),
            None => self.open_menu(commands::PLAYLIST, Some("Playlist".to_string())),
        }
    }

    /// The `X` menu: what can be done with the marked images.
    pub(super) fn open_mark_menu(&mut self) {
        let title = match self.marks.len() {
            0 => format!("Nothing marked  ·  {}", self.name_of(self.list[self.focus()])),
            1 => "1 marked image".to_string(),
            count => format!("{count} marked images"),
        };
        self.open_menu(commands::MARK_MENU, Some(title));
    }

    /// Moves the target files to the trash, by gio. Like a delete, it is
    /// not undone here.
    pub(super) fn trash(&mut self, event_loop: &ActiveEventLoop) {
        if self.dry(|app| app.targets().iter().map(|id| format!("move to trash: {}", crate::remote::shown(&app.files[*id]))).collect(), "would move to trash") {
            return;
        }
        // Out of the list at once; gio, a process a file, on another thread,
        // and what it could not trash comes back.
        let mut items = Vec::new();
        for id in self.targets() {
            let Some(pos) = self.list.iter().position(|&other| other == id) else { continue };
            items.push(Moved { id, pos, from: self.files[id].clone(), to: self.files[id].clone() });
        }
        self.toast(format!("Trashed {}", items.len()));
        let removed: Vec<(usize, usize)> = items.iter().map(|item| (item.id, item.pos)).collect();
        if !removed.is_empty() {
            self.drop_from_list(&removed, event_loop);
        }
        self.file_work(Work::Trash, items);
    }

    pub(super) fn menu_key(&mut self, key: Key<&str>, event_loop: &ActiveEventLoop) {
        let Some(menu) = &mut self.menu else { return };
        let step = |menu: &mut Menu, forward: bool| {
            let len = menu.rows.len();
            let mut at = menu.selected.unwrap_or(if forward { len - 1 } else { 0 });
            loop {
                at = if forward { (at + 1) % len } else { (at + len - 1) % len };
                if menu.rows[at].item.is_some() {
                    break menu.selected = Some(at);
                }
            }
        };
        // The keys go to the menu opened last.
        let opens = menu.sub.is_none() && menu.selected.is_some_and(|row| menu.rows[row].item.is_some_and(|item| !item.sub.is_empty()));
        let inner = menu.sub.is_some();
        let active = match &mut menu.sub {
            Some(sub) => &mut **sub,
            None => menu,
        };
        match key {
            Key::Named(NamedKey::ArrowDown) => step(active, true),
            Key::Named(NamedKey::ArrowUp) => step(active, false),
            Key::Named(NamedKey::ArrowRight) if opens => self.open_submenu(true),
            Key::Named(NamedKey::ArrowLeft | NamedKey::Escape) if inner => menu.sub = None,
            Key::Named(NamedKey::Enter) => self.activate_menu(event_loop),
            Key::Named(NamedKey::Escape | NamedKey::Tab) => self.menu = None,
            _ => {}
        }
        self.redraw();
    }

    /// Runs the selected item and closes the menu, or opens the menu that
    /// the item stands for. With nothing selected it only closes.
    pub(super) fn activate_menu(&mut self, event_loop: &ActiveEventLoop) {
        let Some(menu) = &self.menu else { return };
        let active = menu.sub.as_deref().unwrap_or(menu);
        match active.selected.and_then(|row| active.rows[row].item) {
            Some(item) if !item.sub.is_empty() => self.open_submenu(true),
            Some(item) => {
                self.menu = None;
                self.execute(item.command, event_loop);
            }
            None => self.menu = None,
        }
        self.redraw();
    }

}
