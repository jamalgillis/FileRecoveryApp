//! The main window: sources on the left, results in the middle, a preview on
//! the right.

use std::{
    collections::HashMap,
    mem,
    path::{Path, PathBuf},
    sync::mpsc::TryRecvError,
    time::Duration,
};

use gpui_macos::gpui_kit::prelude::FluentBuilder as _;
use gpui_macos::{
    ActiveTheme, ButtonVariant, ChoiceItem, IconName, Status, alert, button, button_group,
    gpui_kit::{
        base::input::{InputEvent, InputState},
        *,
    },
    icon,
    kit::table::{DataTable, TableEvent, TableState},
    native_spinner, progress, search_field, sidebar, sidebar_item, sidebar_section, status_bar,
    title_bar,
};
use recovery_core::{CancelToken, Drive, Error, FoundFile, Progress, RecoverReport, drives};

use crate::{
    CloseQuickLook, CloseWindow, OpenImage, ToggleQuickLook, format,
    preview::{self, Preview},
    quick_look::{self, QuickLook},
    results::{FILTERS, Found, Results, confidence, keep_selection},
    work::{Event, Job, describe, start_recovery, start_scan},
};

const NOTHING_FOUND: (&str, &str) = (
    "Nothing found",
    "No recoverable files were found on this source.",
);
const NOT_SCANNED: (&str, &str) = (
    "Ready to scan",
    "Scanning only reads. Nothing is written to this source.",
);

struct Source {
    path: PathBuf,
    name: String,
    detail: String,
}

enum Activity {
    Scan,
    Recover,
}

struct Running {
    activity: Activity,
    job: Job,
    progress: Option<Progress>,
    /// A scan got as far as opening its source.
    opened: bool,
}

struct Message {
    text: String,
    status: Status,
    /// Offered as "Show in Finder".
    folder: Option<PathBuf>,
}

pub struct MainWindow {
    drives: Vec<Source>,
    images: Vec<Source>,
    /// The selected source.
    selected: Option<PathBuf>,
    /// Results of the other sources.
    stored: HashMap<PathBuf, Found>,
    table: Entity<TableState<Results>>,
    search: Entity<InputState>,
    running: Option<Running>,
    /// Waiting for the user to choose where to recover to.
    choosing_folder: bool,
    message: Option<Message>,
    previewed: Option<(FoundFile, Preview)>,
    preview_task: Task<()>,
    preview_cancel: CancelToken,
    /// The large preview, while it is open. It follows the selected file.
    quick_look: Option<QuickLook>,
    quick_look_task: Task<()>,
    quick_look_cancel: CancelToken,
    focus: FocusHandle,
}

impl MainWindow {
    pub fn new(image: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let table =
            cx.new(|cx| TableState::new(Results::default(), window, cx).col_selectable(false));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        cx.subscribe(&table, |this, table, event, cx| match event {
            TableEvent::SelectRow(row) => {
                let results = table.read(cx).delegate();
                let index = results.index_at(*row);
                // It may only have moved.
                if index.is_none() || index != results.selected {
                    this.show_preview(index, cx);
                }
            }
            TableEvent::DoubleClickedRow(row) => {
                table.update(cx, |table, cx| {
                    let results = table.delegate_mut();
                    if let Some(index) = results.index_at(*row) {
                        results.toggle(index);
                    }
                    cx.notify();
                });
            }
            _ => {}
        })
        .detach();
        // The counts and the button depend on the table's ticks.
        cx.observe(&table, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&search, |this, search, event, cx| {
            if matches!(event, InputEvent::Change) {
                let query = search.read(cx).value();
                this.change_rows(cx, |results| results.set_query(&query));
            }
        })
        .detach();

        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut this = Self {
            drives: vec![],
            images: vec![],
            selected: None,
            stored: HashMap::new(),
            table,
            search,
            running: None,
            choosing_folder: false,
            message: None,
            previewed: None,
            preview_task: Task::ready(()),
            preview_cancel: CancelToken::default(),
            quick_look: None,
            quick_look_task: Task::ready(()),
            quick_look_cancel: CancelToken::default(),
            focus,
        };
        this.refresh_drives(cx);
        if let Some(path) = image {
            this.add_image(path, cx);
        }
        this
    }

    fn results<'a>(&self, cx: &'a App) -> &'a Results {
        self.table.read(cx).delegate()
    }

    /// Changes which rows are shown. Row numbers then mean other files, so the
    /// selected row is cleared; ticks stay.
    fn change_rows(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Results)) {
        self.table.update(cx, |table, cx| {
            change(table.delegate_mut());
            table.clear_selection(cx);
        });
        self.show_preview(None, cx);
    }

    fn busy(&self) -> bool {
        self.running.is_some() || self.choosing_folder
    }

    fn refresh_drives(&mut self, cx: &mut Context<Self>) {
        self.forget_unplugged(cx);
        let list = cx.background_spawn(async { drives() });
        cx.spawn(async move |this, cx| {
            let list = list.await;
            this.update(cx, |this, cx| {
                match list {
                    Ok(list) => this.drives = list.into_iter().map(drive_source).collect(),
                    Err(e) => this.fail(describe(&e)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Drops results that can no longer be recovered. The next drive to be
    /// plugged in may get the same name.
    fn forget_unplugged(&mut self, cx: &mut Context<Self>) {
        let is_gone = |found: &Found| found.source.as_ref().is_some_and(|s| !s.is_connected());
        self.stored.retain(|_, found| !is_gone(found));
        if !self.busy() && is_gone(&self.results(cx).found) {
            self.change_rows(cx, |results| {
                results.hint = NOT_SCANNED;
                results.found = Found::default();
                results.refresh();
            });
            self.fail("This drive was unplugged. Scan it again to recover files.".into());
        }
    }

    fn fail(&mut self, text: String) {
        self.message = Some(Message {
            text,
            status: Status::Error,
            folder: None,
        });
    }

    fn open_image(&mut self, cx: &mut Context<Self>) {
        let choice = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = choice.await
                && let Some(path) = paths.into_iter().next()
            {
                this.update(cx, |this, cx| this.add_image(path, cx)).ok();
            }
        })
        .detach();
    }

    fn add_image(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        match path.metadata() {
            Ok(info) if info.is_file() => {
                if !self.images.iter().any(|s| s.path == path) {
                    let name = path.file_name().unwrap_or(path.as_os_str());
                    self.images.push(Source {
                        name: name.to_string_lossy().into_owned(),
                        detail: format::size(info.len()),
                        path: path.clone(),
                    });
                }
                self.select(&path, cx);
            }
            Ok(_) => self.fail(format!("{} is not an image file", path.display())),
            Err(e) => self.fail(format!("Cannot open {}: {e}", path.display())),
        }
        cx.notify();
    }

    fn select(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.busy() || self.selected.as_deref() == Some(path) {
            return;
        }
        let next = self.stored.remove(path).unwrap_or_default();
        let last = self.selected.replace(path.to_owned());
        self.message = None;
        let mut previous = None;
        self.change_rows(cx, |results| {
            results.hint = if next.finished {
                NOTHING_FOUND
            } else {
                NOT_SCANNED
            };
            previous = Some(mem::replace(&mut results.found, next));
            results.refresh();
        });
        if let (Some(path), Some(found)) = (last, previous) {
            self.stored.insert(path, found);
        }
        cx.notify();
    }

    fn scan(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone().filter(|_| !self.busy()) else {
            return;
        };
        self.table.update(cx, |table, _| {
            table.delegate_mut().hint = ("Scanning…", "Files appear here as they are found.");
        });
        self.run(Activity::Scan, start_scan(&path), cx);
    }

    fn recover(&mut self, cx: &mut Context<Self>) {
        let results = self.results(cx);
        let files = results.ticked();
        let Some(source) = results.found.source.clone() else {
            return;
        };
        if self.busy() || files.is_empty() {
            return;
        }
        // The window stays usable behind the panel.
        self.choosing_folder = true;
        cx.notify();
        let choice = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Recover Here".into()),
        });
        cx.spawn(async move |this, cx| {
            let chosen = match choice.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            this.update(cx, |this, cx| {
                this.choosing_folder = false;
                if let Some(folder) = chosen {
                    let job = start_recovery(source, files, folder);
                    this.run(Activity::Recover, job, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn run(&mut self, activity: Activity, job: Job, cx: &mut Context<Self>) {
        self.message = None;
        self.running = Some(Running {
            activity,
            job,
            progress: None,
            opened: false,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let running = this.update(cx, |this, cx| {
                    this.handle_events(cx);
                    this.running.is_some()
                });
                if !running.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    fn handle_events(&mut self, cx: &mut Context<Self>) {
        let Some(running) = &mut self.running else {
            return;
        };
        let mut found = Vec::new();
        let mut opened = None;
        let mut end = None;
        loop {
            match running.job.events.try_recv() {
                Ok(Event::Opened(source)) => opened = Some(source),
                Ok(Event::Found(file)) => found.push(file),
                Ok(Event::Progress(progress)) => running.progress = Some(progress),
                Ok(event) => end = Some(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // The thread always reports how it ended, unless it crashed.
                    let crashed = || Event::Failed("Stopped by an error in this app.".into());
                    end = end.or_else(|| Some(crashed()));
                    break;
                }
            }
        }
        if let Some(source) = opened {
            running.opened = true;
            // Only now, so a scan that cannot start costs no results.
            self.change_rows(cx, |results| {
                results.found = Found::new(source);
                results.refresh();
            });
        }
        if !found.is_empty() {
            self.table.update(cx, |table, cx| {
                table.delegate_mut().add(found);
                keep_selection(table, false, cx);
                cx.notify();
            });
        }
        if let Some(event) = end {
            self.finish(event, cx);
        }
        cx.notify();
    }

    fn finish(&mut self, event: Event, cx: &mut Context<Self>) {
        let Some(running) = self.running.take() else {
            return;
        };
        let scanning = matches!(running.activity, Activity::Scan);
        let mut unreadable = 0;
        let mut finished = false;
        self.message = match event {
            Event::Scanned { unreadable: bytes } => {
                (unreadable, finished) = (bytes, true);
                None
            }
            Event::Recovered { report, folder } => {
                let (text, status) = summary(&report);
                Some(Message {
                    text,
                    status,
                    folder: Some(folder),
                })
            }
            Event::Failed(text) => Some(Message {
                text,
                status: Status::Error,
                folder: None,
            }),
            _ => Some(Message {
                text: if running.opened && !self.results(cx).found.files.is_empty() {
                    "Scan stopped. The files found so far can be recovered."
                } else {
                    "Scan stopped."
                }
                .into(),
                status: Status::Neutral,
                folder: None,
            }),
        };
        if scanning {
            self.table.update(cx, |table, cx| {
                let results = table.delegate_mut();
                if running.opened {
                    results.found.finished = finished;
                    results.found.unreadable = unreadable;
                }
                results.hint = if results.found.finished {
                    NOTHING_FOUND
                } else {
                    NOT_SCANNED
                };
                cx.notify();
            });
        }
    }

    /// Shows a file, given by its index in the results, or nothing.
    fn show_preview(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        self.preview_task = Task::ready(());
        // Dropping the task does not stop a read that has begun.
        self.preview_cancel.cancel();
        self.preview_cancel = CancelToken::default();
        if let Some((_, Preview::Image(image))) = self.previewed.take() {
            // Frees its texture. Deferred, since the window may be in use now.
            cx.defer(move |cx| cx.drop_image(image, None));
        }
        let (file, source) = self.table.update(cx, |table, _| {
            let results = table.delegate_mut();
            results.selected = index;
            let file = index.and_then(|i| results.found.files.get(i).cloned());
            (file, results.found.source.clone())
        });
        if let (Some(file), Some(source)) = (file, source) {
            self.previewed = Some((file.clone(), Preview::Loading));
            let load = {
                let cancel = self.preview_cancel.clone();
                cx.background_spawn(async move { preview::load(&*source, &file, &cancel) })
            };
            // Replacing the task drops an outdated preview.
            self.preview_task = cx.spawn(async move |this, cx| {
                let loaded = load.await;
                this.update(cx, |this, cx| {
                    if let Some((_, preview)) = &mut this.previewed {
                        *preview = loaded;
                    }
                    cx.notify();
                })
                .ok();
            });
        }
        if self.previewed.is_none() {
            self.close_quick_look();
        } else if self.quick_look.is_some() {
            self.load_quick_look(cx);
        }
        cx.notify();
    }

    fn toggle_quick_look(&mut self, cx: &mut Context<Self>) {
        if self.quick_look.as_ref().is_some_and(|q| !q.is_closed()) {
            self.close_quick_look();
        } else if self.previewed.is_some() {
            self.quick_look = QuickLook::open();
            self.load_quick_look(cx);
        }
    }

    fn close_quick_look(&mut self) {
        self.quick_look_cancel.cancel();
        self.quick_look_task = Task::ready(());
        self.quick_look = None;
    }

    /// Shows the previewed file in the large preview.
    fn load_quick_look(&mut self, cx: &mut Context<Self>) {
        self.quick_look_cancel.cancel();
        self.quick_look_cancel = CancelToken::default();
        let source = self.results(cx).found.source.clone();
        let (Some(quick_look), Some((file, _)), Some(source)) =
            (&mut self.quick_look, &self.previewed, source)
        else {
            return;
        };
        quick_look.show_loading(&file.file_name());
        let file = file.clone();
        let cancel = self.quick_look_cancel.clone();
        self.quick_look_task = cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let pause = |ms| executor.timer(Duration::from_millis(ms));
            // Skips the files passed while an arrow key is held down.
            pause(150).await;
            let copy =
                cx.background_spawn(async move { quick_look::copy(&source, &file, &cancel) });
            let copy = copy.await;
            this.update(cx, |this, _| {
                if let Some(quick_look) = &mut this.quick_look {
                    quick_look.show(copy);
                }
            })
            .ok();
            // Frees the copy once the user closes the window.
            loop {
                pause(500).await;
                let open = this.update(cx, |this, _| {
                    let open = this.quick_look.as_ref().is_some_and(|q| !q.is_closed());
                    if !open {
                        this.quick_look = None;
                    }
                    open
                });
                if !open.unwrap_or(false) {
                    break;
                }
            }
        });
    }

    fn selected_source(&self) -> Option<&Source> {
        let path = self.selected.as_ref()?;
        let mut sources = self.images.iter().chain(&self.drives);
        sources.find(|s| s.path == *path)
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy();
        let item = |index: usize, kind: &'static str, source: &Source, cx: &mut Context<Self>| {
            let selected = self.selected.as_ref() == Some(&source.path);
            let path = source.path.clone();
            let symbol = match kind {
                "drive" => IconName::HardDrive,
                _ => IconName::FileArchive,
            };
            sidebar_item((kind, index), source.name.clone(), symbol, selected, cx)
                .disabled(busy && !selected)
                .child(div().flex_1())
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(rems(0.6875))
                        .opacity(0.6)
                        .child(source.detail.clone()),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.select(&path, cx)))
        };
        let drives: Vec<_> = (self.drives.iter().enumerate())
            .map(|(i, s)| item(i, "drive", s, cx))
            .collect();
        let images: Vec<_> = (self.images.iter().enumerate())
            .map(|(i, s)| item(i, "image", s, cx))
            .collect();
        sidebar("sources", cx)
            .w(rems(15.5))
            .pt(rems(3.25))
            .child(
                div()
                    .id("source-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(sidebar_section("Drives", cx).children(drives))
                    .child(
                        sidebar_section("Images", cx).children(images).child(
                            sidebar_item("open-image", "Open Image…", IconName::Plus, false, cx)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.open_image(cx))),
                        ),
                    ),
            )
            .child(
                sidebar_item("refresh", "Refresh Drives", IconName::RefreshCw, false, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_drives(cx))),
            )
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let results = self.results(cx);
        let ticked = results.found.ticked.len();
        let name = self
            .selected_source()
            .map_or("File Recovery".into(), |s| s.name.clone());
        let bar = title_bar(name, cx).pl(rems(1.)).child(div().flex_1());
        if self.selected.is_none() {
            return bar;
        }
        if self.running.is_some() {
            return bar.child(
                button("stop", "Stop", ButtonVariant::Secondary, cx).on_click(cx.listener(
                    |this, _, _, _| {
                        if let Some(running) = &this.running {
                            running.job.cancel();
                        }
                    },
                )),
            );
        }
        let scanned = results.found.source.is_some();
        let scan = if scanned { "Scan Again" } else { "Scan" };
        let recover = match ticked {
            0 => "Recover Selected to…".to_owned(),
            n => format!("Recover {} to…", format::files(n)),
        };
        // One prominent button: the next step.
        let (first, second) = if scanned {
            (ButtonVariant::Secondary, ButtonVariant::Primary)
        } else {
            (ButtonVariant::Primary, ButtonVariant::Secondary)
        };
        bar.child(
            button("scan", scan, first, cx)
                .disabled(self.choosing_folder)
                .on_click(cx.listener(|this, _, _, cx| this.scan(cx))),
        )
        .when(scanned, |bar| {
            bar.child(
                button("recover", recover, second, cx)
                    .disabled(ticked == 0 || self.choosing_folder)
                    .on_click(cx.listener(|this, _, _, cx| this.recover(cx))),
            )
        })
    }

    fn render_activity(&self, cx: &mut Context<Self>) -> Option<Div> {
        let row = div().px(rems(1.)).pb(rems(0.75));
        if let Some(running) = &self.running {
            let verb = match running.activity {
                Activity::Scan => "Scanning",
                Activity::Recover => "Recovering",
            };
            let (text, percent) = match running.progress {
                Some(Progress { done, total }) if total > 0 => {
                    let percent = 100. * done as f32 / total as f32;
                    (format!("{verb}… {percent:.0}%"), percent)
                }
                _ => (format!("{verb}…"), 0.),
            };
            return Some(
                row.flex()
                    .items_center()
                    .gap(rems(0.75))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(cx.macos().secondary)
                            .child(text),
                    )
                    .child(div().flex_1().child(progress("progress", percent, cx))),
            );
        }
        let message = self.message.as_ref()?;
        let folder = message.folder.clone();
        Some(row.child(
            alert(message.text.clone(), message.status, cx).children(folder.map(|folder| {
                button("reveal", "Show in Finder", ButtonVariant::Secondary, cx)
                    .on_click(move |_, _, cx| cx.reveal_path(&folder))
            })),
        ))
    }

    fn render_filters(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let filter = self.results(cx).filter;
        let items = FILTERS.map(|(name, _)| ChoiceItem::new(name, name)).into();
        let this = cx.weak_entity();
        let change = move |index, _: &mut Window, cx: &mut App| {
            this.update(cx, |this, cx| {
                this.change_rows(cx, |results| {
                    results.filter = index;
                    results.refresh();
                });
            })
            .ok();
        };
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(rems(0.75))
            .px(rems(1.))
            .pb(rems(0.75))
            .child(button_group(
                "filter",
                items,
                Some(filter),
                change,
                window,
                cx,
            ))
            .child(search_field("search", &self.search, window, cx).w(rems(13.)))
    }

    fn render_preview(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.macos().clone();
        let pane = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(rems(17.))
            .h_full()
            .p(rems(0.875))
            .gap(rems(0.75))
            .border_l_1()
            .border_color(theme.divider());
        let centered = || div().size_full().flex().items_center().justify_center();
        let Some((file, preview)) = &self.previewed else {
            return pane.child(
                centered()
                    .text_color(theme.secondary)
                    .child("Select a file to preview it"),
            );
        };
        let nothing = move |text: &'static str| {
            centered()
                .flex_col()
                .gap(rems(0.5))
                .text_color(theme.secondary)
                .child(icon(IconName::File).size(rems(2.)))
                .child(text)
        };
        let content = match preview {
            Preview::Loading => centered().child(native_spinner(cx)).into_any_element(),
            Preview::None(reason) => nothing(reason).into_any_element(),
            Preview::Image(image) => img(image.clone())
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            Preview::Text(text) => div()
                .id("preview-text")
                .size_full()
                .overflow_y_scroll()
                .font_family(theme.mono_font.clone())
                .text_size(rems(0.6875))
                .child(text.clone())
                .into_any_element(),
        };
        let (label, status) = confidence(file.confidence);
        let fact = |name: &'static str, value: String| {
            div()
                .flex()
                .gap(rems(0.5))
                .child(
                    div()
                        .w(rems(4.75))
                        .flex_shrink_0()
                        .text_color(theme.secondary)
                        .child(name),
                )
                .child(div().min_w_0().child(value))
        };
        let folder = file.path.as_deref().and_then(|p| p.rsplit_once('/'));
        let pieces = file.extents.len();
        pane.child(
            div()
                .w_full()
                .h(rems(15.))
                .flex_shrink_0()
                .p(rems(0.5))
                .rounded(rems(0.5))
                .overflow_hidden()
                .bg(theme.normal_fill())
                .child(content),
        )
        .child(
            button(
                "quick-look",
                "Quick Look (Space)",
                ButtonVariant::Secondary,
                cx,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                // So the arrow keys choose files.
                this.table.focus_handle(cx).focus(window, cx);
                this.toggle_quick_look(cx);
            })),
        )
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .child(file.file_name()),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(rems(0.25))
                .child(fact("Size", format::size(file.size)))
                .children(folder.map(|(folder, _)| fact("Folder", folder.replace('/', " › "))))
                .children(file.created.map(|t| fact("Created", format::date(t))))
                .children(file.modified.map(|t| fact("Modified", format::date(t))))
                .children((pieces > 1).then(|| fact("Stored in", format!("{pieces} pieces")))),
        )
        .child(
            div()
                .text_color(status.color(cx))
                .child(format!("{label} confidence")),
        )
        .child(
            div()
                .text_color(theme.secondary)
                .text_size(rems(0.75))
                .child(match label {
                    "High" => "The file looks complete.",
                    "Medium" => "Probably fine, but this could not be confirmed.",
                    _ => "Likely damaged or partly overwritten.",
                }),
        )
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let results = self.results(cx);
        let (shown, total) = (results.shown(), results.found.files.len());
        let mut left = if shown == total {
            format::files(total)
        } else {
            format!("{} of {}", format::count(shown), format::files(total))
        };
        if results.found.finished && results.found.unreadable > 0 {
            left += &format!(
                " · {} could not be read",
                format::size(results.found.unreadable)
            );
        }
        let ticked = &results.found.ticked;
        let right = match ticked.len() {
            0 => String::new(),
            n => {
                let size = ticked.iter().map(|i| results.found.files[*i].size).sum();
                let hidden = match results.ticked_hidden() {
                    0 => String::new(),
                    n => format!(" ({} hidden by filter)", format::count(n)),
                };
                let (count, size) = (format::count(n), format::size(size));
                format!("{count} selected{hidden}, {size}")
            }
        };
        status_bar(cx).child(left).child(right)
    }
}

/// What became of a recovery, in a few sentences.
fn summary(report: &RecoverReport) -> (String, Status) {
    let saved = format::files(report.files.len());
    let mut text = format!("Recovered {saved}.");
    let mut status = Status::Success;
    let damaged = report.files.iter().filter(|f| f.unreadable > 0).count();
    if damaged > 0 {
        let damaged = format::files(damaged);
        text += &format!(" {damaged} had parts that could not be read.");
        status = Status::Warning;
    }
    if let Some(first) = report.failed.first() {
        let failed = format::files(report.failed.len());
        let reason = describe(&first.error);
        text += &format!(" {failed} could not be saved: {}: {reason}.", first.name);
        status = Status::Warning;
    }
    match &report.stopped {
        None => {}
        Some(Error::Cancelled) => {
            text = format!("Stopped. {text}");
            status = Status::Neutral;
        }
        Some(error) => {
            text = format!("{}. {text}", describe(error));
            status = Status::Error;
        }
    }
    (text, status)
}

fn drive_source(drive: Drive) -> Source {
    Source {
        detail: format::size(drive.size),
        path: drive.device,
        name: drive.name,
    }
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.macos().clone();
        let body = if self.selected.is_some() {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .border_t_1()
                .border_color(theme.divider())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(DataTable::new(&self.table).stripe(true).bordered(false)),
                )
                .child(self.render_preview(cx))
        } else {
            div().flex_1().flex().items_center().justify_center().child(
                gpui_macos::empty_state(
                    "Choose a drive or open an image",
                    "Stop using the drive that lost files: anything written to it can overwrite them.",
                    cx,
                ),
            )
        };
        div()
            .id("main")
            .key_context("FileRecovery")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &OpenImage, _, cx| {
                if !this.busy() {
                    this.open_image(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleQuickLook, window, cx| {
                // A checkbox in the list uses the space bar itself.
                if this.table.focus_handle(cx).is_focused(window) {
                    this.toggle_quick_look(cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &CloseQuickLook, _, cx| {
                // Otherwise the list clears its selection.
                if this.quick_look.is_some() {
                    this.close_quick_look();
                } else {
                    cx.propagate();
                }
            }))
            .on_action(|_: &CloseWindow, window, _| window.remove_window())
            .size_full()
            .flex()
            .text_color(theme.foreground)
            .font_family(theme.font.clone())
            .text_size(rems(0.8125))
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(theme.background)
                    .child(self.render_header(cx))
                    .children(self.render_activity(cx))
                    .when(self.selected.is_some(), |main| {
                        main.child(self.render_filters(window, cx))
                    })
                    .child(body)
                    .when(self.selected.is_some(), |main| {
                        main.child(self.render_status(cx))
                    }),
            )
    }
}
