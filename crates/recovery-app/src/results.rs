//! The list of found files: filtering, sorting, ticking and drawing.

use std::{cmp::Ordering, collections::HashSet, sync::Arc};

use gpui_macos::{
    ActiveTheme, IconName, Status, badge, checkbox, empty_state,
    gpui_kit::{base::CheckboxState, *},
    icon,
    kit::table::{Column, ColumnSort, TableDelegate, TableState},
};
use recovery_core::{Confidence, FileSource, FoundFile};

use crate::format;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    Video,
    Audio,
    Document,
    Other,
}

impl Kind {
    pub fn of(file: &FoundFile) -> Self {
        match file.extension.as_str() {
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "heic" | "heif"
            | "svg" | "psd" | "dng" | "cr2" | "cr3" | "nef" | "arw" | "raf" | "orf" | "rw2" => {
                Self::Image
            }
            "mp4" | "mov" | "m4v" | "avi" | "mkv" | "mts" | "m2ts" | "webm" | "wmv" | "3gp"
            | "mxf" => Self::Video,
            "mp3" | "m4a" | "wav" | "aif" | "aiff" | "flac" | "aac" | "ogg" | "wma" => Self::Audio,
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "rtf" | "md"
            | "csv" | "pages" | "numbers" | "key" | "odt" | "ods" | "odp" | "epub" => {
                Self::Document
            }
            _ => Self::Other,
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Image => IconName::Image,
            Self::Video => IconName::Film,
            Self::Audio => IconName::Music,
            Self::Document => IconName::FileText,
            Self::Other => IconName::File,
        }
    }
}

/// The filters, in the order shown. `None` is everything.
pub const FILTERS: [(&str, Option<Kind>); 6] = [
    ("All", None),
    ("Images", Some(Kind::Image)),
    ("Video", Some(Kind::Video)),
    ("Audio", Some(Kind::Audio)),
    ("Documents", Some(Kind::Document)),
    ("Other", Some(Kind::Other)),
];

/// What one source's scan has found so far.
#[derive(Default)]
pub struct Found {
    pub source: Option<Arc<FileSource>>,
    pub files: Vec<FoundFile>,
    /// For sorting, one per file.
    keys: Vec<Keys>,
    /// Indexes into `files`.
    pub ticked: HashSet<usize>,
    /// How many files are still on the source.
    pub existing: usize,
    pub finished: bool,
    pub unreadable: u64,
}

impl Found {
    pub fn new(source: Arc<FileSource>) -> Self {
        Self {
            source: Some(source),
            ..Self::default()
        }
    }
}

struct Keys {
    name: Vec<u8>,
    folder: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Tick,
    Name,
    Kind,
    Size,
    Folder,
    Modified,
    Confidence,
}

const FIELDS: [Field; 7] = [
    Field::Tick,
    Field::Name,
    Field::Kind,
    Field::Size,
    Field::Folder,
    Field::Modified,
    Field::Confidence,
];

#[derive(Default)]
pub struct Results {
    pub found: Found,
    /// Indexes into the files, filtered and in display order.
    rows: Vec<usize>,
    pub filter: usize,
    /// Whether to list files that were most likely never deleted.
    pub show_existing: bool,
    query: String,
    sort: Option<(usize, ColumnSort)>,
    /// The file whose row is selected.
    pub selected: Option<usize>,
    /// Shown when there are no rows.
    pub hint: (&'static str, &'static str),
}

/// The folder part of a file's path.
fn folder(file: &FoundFile) -> &str {
    let path = file.path.as_deref().unwrap_or_default();
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

impl Results {
    pub fn add(&mut self, files: impl IntoIterator<Item = FoundFile>) {
        let first = self.found.files.len();
        for file in files {
            self.found.keys.push(Keys {
                name: natural_key(&file.file_name()),
                folder: natural_key(folder(&file)),
            });
            self.found.existing += usize::from(file.existing);
            self.found.files.push(file);
        }
        let new = first..self.found.files.len();
        if new.is_empty() {
            return;
        }
        let shown: Vec<_> = new.filter(|i| self.matches(*i)).collect();
        if !shown.is_empty() {
            self.rows.extend(shown);
            self.sort_rows();
        }
    }

    fn matches(&self, index: usize) -> bool {
        let file = &self.found.files[index];
        let kind = FILTERS[self.filter].1;
        (self.show_existing || !file.existing)
            && kind.is_none_or(|k| k == Kind::of(file))
            && (self.query.is_empty()
                || file.file_name().to_lowercase().contains(&self.query)
                || folder(file).to_lowercase().contains(&self.query))
    }

    pub fn set_query(&mut self, query: &str) {
        self.query = query.trim().to_lowercase();
        self.refresh();
    }

    pub fn refresh(&mut self) {
        self.rows = (0..self.found.files.len())
            .filter(|i| self.matches(*i))
            .collect();
        self.sort_rows();
    }

    /// Fast if most rows are in order already, as when a few were added.
    fn sort_rows(&mut self) {
        let Found { files, keys, .. } = &self.found;
        if let Some((column, direction)) = self.sort {
            let compare = |a: usize, b: usize| match FIELDS[column] {
                Field::Name => keys[a].name.cmp(&keys[b].name),
                Field::Kind => files[a].extension.cmp(&files[b].extension),
                Field::Size => files[a].size.cmp(&files[b].size),
                Field::Folder => keys[a].folder.cmp(&keys[b].folder),
                Field::Modified => files[a].modified.cmp(&files[b].modified),
                Field::Confidence => files[a].confidence.cmp(&files[b].confidence),
                Field::Tick => Ordering::Equal,
            };
            match direction {
                ColumnSort::Ascending => self.rows.sort_by(|a, b| compare(*a, *b)),
                ColumnSort::Descending => self.rows.sort_by(|a, b| compare(*b, *a)),
                ColumnSort::Default => {}
            }
        }
    }

    /// Which file is in a row. Rows move; this number stays.
    pub fn index_at(&self, row: usize) -> Option<usize> {
        self.rows.get(row).copied()
    }

    pub fn file_at(&self, row: usize) -> Option<&FoundFile> {
        self.found.files.get(self.index_at(row)?)
    }

    pub fn shown(&self) -> usize {
        self.rows.len()
    }

    /// How many files there are without a filter or search.
    pub fn total(&self) -> usize {
        let hidden = if self.show_existing {
            0
        } else {
            self.found.existing
        };
        self.found.files.len() - hidden
    }

    /// How many ticked files the filter or search hides.
    pub fn ticked_hidden(&self) -> usize {
        let ticked = &self.found.ticked;
        if ticked.is_empty() || self.rows.len() == self.found.files.len() {
            return 0;
        }
        ticked.len() - self.rows.iter().filter(|i| ticked.contains(i)).count()
    }

    /// The ticked files, in the order they were found.
    pub fn ticked(&self) -> Vec<FoundFile> {
        let mut indexes: Vec<_> = self.found.ticked.iter().copied().collect();
        indexes.sort_unstable();
        let files = &self.found.files;
        indexes.into_iter().map(|i| files[i].clone()).collect()
    }

    pub fn toggle(&mut self, index: usize) {
        if !self.found.ticked.remove(&index) {
            self.found.ticked.insert(index);
        }
    }

    fn all_ticked(&self) -> CheckboxState {
        let ticked = |i: &usize| self.found.ticked.contains(i);
        if self.rows.is_empty() || !self.rows.iter().any(ticked) {
            CheckboxState::Unchecked
        } else if self.rows.iter().all(ticked) {
            CheckboxState::Checked
        } else {
            CheckboxState::Indeterminate
        }
    }

    /// Ticks every shown file, or clears them if all were ticked.
    pub fn toggle_all(&mut self) {
        if self.all_ticked() == CheckboxState::Checked {
            for index in &self.rows {
                self.found.ticked.remove(index);
            }
        } else {
            self.found.ticked.extend(&self.rows);
        }
    }

    fn text(&self, row: usize, field: Field) -> String {
        let Some(file) = self.file_at(row) else {
            return String::new();
        };
        match field {
            Field::Tick => String::new(),
            Field::Name => file.file_name(),
            Field::Kind if file.extension.is_empty() => "—".into(),
            Field::Kind => file.extension.to_uppercase(),
            Field::Size => format::size(file.size),
            Field::Folder if file.path.is_none() => "—".into(),
            Field::Folder if folder(file).is_empty() => "/".into(),
            Field::Folder => folder(file).replace('/', " › "),
            Field::Modified => file.modified.map_or("—".into(), format::date),
            Field::Confidence => confidence(file.confidence).0.into(),
        }
    }
}

pub fn confidence(confidence: Confidence) -> (&'static str, Status) {
    match confidence {
        Confidence::High => ("High", Status::Success),
        Confidence::Medium => ("Medium", Status::Warning),
        Confidence::Low => ("Low", Status::Error),
    }
}

/// Sorts names ignoring case, with numbers by value, like Finder.
fn natural_key(name: &str) -> Vec<u8> {
    let mut key = String::new();
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if !c.is_ascii_digit() {
            key.extend(c.to_lowercase());
            continue;
        }
        let mut number = String::from(c);
        while let Some(digit) = chars.next_if(char::is_ascii_digit) {
            number.push(digit);
        }
        // With the length first, a longer number is a larger one. The zero
        // keeps numbers where digits belong among other characters.
        let number = number.trim_start_matches('0');
        key.push('0');
        key.extend(char::from_u32(number.len() as u32));
        key.push_str(number);
    }
    key.into_bytes()
}

/// Moves the selection to where the selected file is after rows have moved, or
/// clears it if that would scroll the table and `scroll` is false.
pub fn keep_selection(
    table: &mut TableState<Results>,
    scroll: bool,
    cx: &mut Context<TableState<Results>>,
) {
    let results = table.delegate();
    let Some(row) = table.selected_row() else {
        return;
    };
    if results.selected.is_some() && results.index_at(row) == results.selected {
        return;
    }
    let moved = results
        .rows
        .iter()
        .position(|i| Some(*i) == results.selected);
    match moved.filter(|row| scroll || table.visible_range().rows().contains(row)) {
        Some(row) => table.set_selected_row(row, cx),
        None => table.clear_selection(cx),
    }
}

/// Handles a checkbox, without also selecting the row behind it.
fn on_tick(
    cx: &Context<TableState<Results>>,
    change: impl Fn(&mut Results) + 'static,
) -> impl Fn(CheckboxState, &ClickEvent, &mut Window, &mut App) + 'static {
    let table = cx.weak_entity();
    move |_, _, _, cx| {
        cx.stop_propagation();
        table
            .update(cx, |table, cx| {
                change(table.delegate_mut());
                cx.notify();
            })
            .ok();
    }
}

impl TableDelegate for Results {
    fn columns_count(&self, _: &App) -> usize {
        FIELDS.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, index: usize, _: &App) -> Column {
        let column = |key: &'static str, name: &'static str, width: f32| {
            Column::new(key, name).width(width).movable(false)
        };
        let column = match FIELDS[index] {
            Field::Tick => return column("tick", "", 36.).resizable(false).selectable(false),
            Field::Name => column("name", "Name", 210.),
            Field::Kind => column("kind", "Type", 64.),
            Field::Size => column("size", "Size", 80.),
            Field::Folder => column("folder", "Folder", 138.),
            Field::Modified => column("modified", "Modified", 108.),
            Field::Confidence => column("confidence", "Confidence", 100.),
        };
        match self.sort {
            Some((sorted, direction)) if sorted == index => column.sort(direction),
            _ => column.sortable(),
        }
    }

    fn perform_sort(
        &mut self,
        column: usize,
        sort: ColumnSort,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        self.sort = (sort != ColumnSort::Default).then_some((column, sort));
        self.refresh();
        // The table is busy with this click.
        cx.defer_in(window, |table, _, cx| keep_selection(table, true, cx));
    }

    fn render_th(
        &mut self,
        index: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if FIELDS[index] != Field::Tick {
            return div().child(self.column(index, cx).name).into_any_element();
        }
        checkbox("tick-all", "", self.all_ticked(), cx)
            .self_center()
            .accessibility_label("Select all shown files")
            .on_change(on_tick(cx, Self::toggle_all))
            .into_any_element()
    }

    fn render_td(
        &mut self,
        row: usize,
        column: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(file) = self.file_at(row) else {
            return div().into_any_element();
        };
        let theme = cx.macos();
        let text = self.text(row, FIELDS[column]);
        match FIELDS[column] {
            Field::Tick => {
                let index = self.rows[row];
                let ticked = self.found.ticked.contains(&index);
                let state = if ticked {
                    CheckboxState::Checked
                } else {
                    CheckboxState::Unchecked
                };
                let tick = checkbox(("tick", index), "", state, cx)
                    .accessibility_label(format!("Select {}", file.file_name()))
                    .on_change(on_tick(cx, move |results| results.toggle(index)));
                div().pt(rems(0.1875)).child(tick).into_any_element()
            }
            Field::Name => div()
                .flex()
                .items_center()
                .gap(rems(0.5))
                .min_w_0()
                .child(
                    icon(Kind::of(file).icon())
                        .size(rems(0.875))
                        .flex_shrink_0()
                        .text_color(theme.secondary),
                )
                .child(div().min_w_0().truncate().child(text))
                .into_any_element(),
            Field::Confidence => {
                let (label, status) = confidence(file.confidence);
                div()
                    .flex()
                    .child(badge(label, status, cx))
                    .into_any_element()
            }
            _ => div()
                .truncate()
                .text_color(theme.secondary)
                .child(text)
                .into_any_element(),
        }
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let (title, text) = if self.found.files.is_empty() {
            self.hint
        } else if self.total() == 0 {
            (
                "No deleted files found",
                "Everything found is still on this source.",
            )
        } else {
            ("No matches", "No found file matches the filter.")
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(empty_state(title, text, cx))
    }

    fn cell_text(&self, row: usize, column: usize, _: &App) -> String {
        self.text(row, FIELDS[column])
    }
}

#[cfg(test)]
mod tests {
    // GPUI has a `test` of its own.
    use std::prelude::v1::test;

    use super::*;

    fn file(path: &str, size: u64) -> FoundFile {
        FoundFile {
            offset: 0,
            size,
            extension: path.rsplit('.').next().unwrap().into(),
            confidence: Confidence::High,
            path: Some(path.into()),
            created: None,
            modified: None,
            extents: vec![],
            inline: None,
            existing: false,
        }
    }

    fn names(results: &Results) -> Vec<String> {
        (0..results.shown())
            .map(|row| results.file_at(row).unwrap().file_name())
            .collect()
    }

    #[test]
    fn files_that_still_exist_are_only_shown_when_asked_for() {
        let mut results = Results::default();
        let existing = FoundFile {
            existing: true,
            ..file("there.jpg", 1)
        };
        results.add([file("gone.jpg", 1), existing]);
        assert_eq!(names(&results), ["gone.jpg"]);
        assert_eq!(results.total(), 1);
        results.show_existing = true;
        results.refresh();
        assert_eq!(names(&results).len(), 2);
        assert_eq!(results.total(), 2);
    }

    #[test]
    fn filters_sorting_and_ticks_survive_new_results() {
        let mut results = Results::default();
        results.add([file("Trip/IMG_10.jpg", 3), file("notes.txt", 1)]);
        results.filter = 1;
        results.sort = Some((1, ColumnSort::Ascending));
        results.refresh();
        assert_eq!(names(&results), ["IMG_10.jpg"]);
        results.toggle(results.index_at(0).unwrap());

        // Arrives later, yet belongs first.
        results.add([file("Trip/img_9.jpg", 2), file("clip.mov", 9)]);
        assert_eq!(names(&results), ["img_9.jpg", "IMG_10.jpg"]);
        assert_eq!(results.all_ticked(), CheckboxState::Indeterminate);
        assert_eq!(results.ticked()[0].file_name(), "IMG_10.jpg");

        // "Select all" covers what is shown, not what is filtered out.
        results.toggle_all();
        assert_eq!(results.ticked().len(), 2);
        assert_eq!(results.ticked_hidden(), 0);
        results.set_query("img_9");
        assert_eq!(results.ticked_hidden(), 1);
        results.filter = 0;
        results.set_query(" TRIP ");
        assert_eq!(names(&results).len(), 2);
        results.toggle_all();
        assert!(results.ticked().is_empty());
    }
}
