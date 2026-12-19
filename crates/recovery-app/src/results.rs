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
    /// Indexes into `files`.
    pub ticked: HashSet<usize>,
    pub finished: bool,
    pub unreadable: u64,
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
    query: String,
    sort: Option<(usize, ColumnSort)>,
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
        self.found.files.extend(files);
        let new = first..self.found.files.len();
        if new.is_empty() {
            return;
        }
        if self.sort.is_some() {
            self.refresh();
        } else {
            let shown: Vec<_> = new.filter(|i| self.matches(*i)).collect();
            self.rows.extend(shown);
        }
    }

    fn matches(&self, index: usize) -> bool {
        let file = &self.found.files[index];
        let kind = FILTERS[self.filter].1;
        kind.is_none_or(|k| k == Kind::of(file))
            && (self.query.is_empty()
                || file.file_name().to_lowercase().contains(&self.query)
                || folder(file).to_lowercase().contains(&self.query))
    }

    pub fn set_query(&mut self, query: &str) {
        self.query = query.trim().to_lowercase();
        self.refresh();
    }

    pub fn refresh(&mut self) {
        let mut rows: Vec<_> = (0..self.found.files.len())
            .filter(|i| self.matches(*i))
            .collect();
        let files = &self.found.files;
        if let Some((column, direction)) = self.sort {
            let compare = |a: &FoundFile, b: &FoundFile| match FIELDS[column] {
                Field::Name => natural(&a.file_name(), &b.file_name()),
                Field::Kind => a.extension.cmp(&b.extension),
                Field::Size => a.size.cmp(&b.size),
                Field::Folder => natural(folder(a), folder(b)),
                Field::Modified => a.modified.cmp(&b.modified),
                Field::Confidence => a.confidence.cmp(&b.confidence),
                Field::Tick => Ordering::Equal,
            };
            match direction {
                ColumnSort::Ascending => rows.sort_by(|a, b| compare(&files[*a], &files[*b])),
                ColumnSort::Descending => rows.sort_by(|a, b| compare(&files[*b], &files[*a])),
                ColumnSort::Default => {}
            }
        }
        self.rows = rows;
    }

    pub fn file_at(&self, row: usize) -> Option<&FoundFile> {
        self.found.files.get(*self.rows.get(row)?)
    }

    pub fn shown(&self) -> usize {
        self.rows.len()
    }

    /// The ticked files, in the order they were found.
    pub fn ticked(&self) -> Vec<FoundFile> {
        let mut indexes: Vec<_> = self.found.ticked.iter().copied().collect();
        indexes.sort_unstable();
        let files = &self.found.files;
        indexes.into_iter().map(|i| files[i].clone()).collect()
    }

    pub fn toggle(&mut self, row: usize) {
        if let Some(index) = self.rows.get(row)
            && !self.found.ticked.remove(index)
        {
            self.found.ticked.insert(*index);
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

/// Compares names ignoring case, with numbers by value, like Finder.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    let number = |chars: &mut std::iter::Peekable<std::str::Chars>| {
        let mut digits = String::new();
        while let Some(digit) = chars.next_if(char::is_ascii_digit) {
            digits.push(digit);
        }
        let digits = digits.trim_start_matches('0').to_owned();
        (digits.len(), digits)
    };
    loop {
        let order = match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                number(&mut a).cmp(&number(&mut b))
            }
            (Some(_), Some(_)) => {
                let lower = |c: Option<char>| c.into_iter().flat_map(char::to_lowercase);
                lower(a.next()).cmp(lower(b.next()))
            }
            (x, y) => return x.is_some().cmp(&y.is_some()),
        };
        if order != Ordering::Equal {
            return order;
        }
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
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) {
        self.sort = (sort != ColumnSort::Default).then_some((column, sort));
        self.refresh();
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
                let ticked = self.found.ticked.contains(&self.rows[row]);
                let state = if ticked {
                    CheckboxState::Checked
                } else {
                    CheckboxState::Unchecked
                };
                let tick = checkbox(("tick", row), "", state, cx)
                    .accessibility_label(format!("Select {}", file.file_name()))
                    .on_change(on_tick(cx, move |results| results.toggle(row)));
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
        }
    }

    fn names(results: &Results) -> Vec<String> {
        (0..results.shown())
            .map(|row| results.file_at(row).unwrap().file_name())
            .collect()
    }

    #[test]
    fn filters_sorting_and_ticks_survive_new_results() {
        let mut results = Results::default();
        results.add([file("Trip/IMG_10.jpg", 3), file("notes.txt", 1)]);
        results.filter = 1;
        results.sort = Some((1, ColumnSort::Ascending));
        results.refresh();
        assert_eq!(names(&results), ["IMG_10.jpg"]);
        results.toggle(0);

        // Arrives later, yet belongs first.
        results.add([file("Trip/img_9.jpg", 2), file("clip.mov", 9)]);
        assert_eq!(names(&results), ["img_9.jpg", "IMG_10.jpg"]);
        assert_eq!(results.all_ticked(), CheckboxState::Indeterminate);
        assert_eq!(results.ticked()[0].file_name(), "IMG_10.jpg");

        // "Select all" covers what is shown, not what is filtered out.
        results.toggle_all();
        assert_eq!(results.ticked().len(), 2);
        results.filter = 0;
        results.set_query(" TRIP ");
        assert_eq!(names(&results).len(), 2);
        results.toggle_all();
        assert!(results.ticked().is_empty());
    }
}
