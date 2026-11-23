//! Adding mods picked or dropped together: every folder and archive is listed in one dialog at once,
//! each archive read and checked in turn (hashed, every entry looked at) while the list shows
//! where it stands, and nothing is extracted until the user says *Add* for the whole list (design,
//! section 5). Each row says where its files go and which of the game's they replace.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use decanter_mods::{ArchivePreview, ModPath, Progress};
use gpui::{Context, Div, Entity, SharedString, div, prelude::*, px, rgb};
use rust_i18n::t;

use super::ModsTab;
use super::toggles::{install_choice, install_label};
use crate::i18n::Text;
use crate::theme::{self, Tone};
use crate::widgets::input::TextInput;
use crate::widgets::{ButtonKind, Select, button, checkbox_large, progress_bar};

/// How often the progress lines are redrawn while a blocking read or extraction runs.
const TICK: Duration = Duration::from_millis(200);
const PANEL_WIDTH: f32 = 820.;
const LIST_MAX_HEIGHT: f32 = 420.;

pub(super) struct Batch {
    items: Vec<Item>,
    /// The extraction pass is running, so the list can no longer change.
    adding: bool,
}

struct Item {
    path: PathBuf,
    is_folder: bool,
    state: State,
    included: bool,
    /// Whether the name box is shown under the row.
    options: bool,
    /// The mod's name, editable before adding; a folder keeps its own.
    name: Entity<TextInput>,
}

enum State {
    Waiting,
    Reading(Arc<Progress>),
    Ready {
        preview: Arc<ArchivePreview>,
        target: Option<ModPath>,
        /// The archive's top level singled the target out, or the user chose one.
        is_target_chosen: bool,
    },
    Folder,
    Adding(Arc<Progress>),
    Added,
    Failed(Text),
}

impl Item {
    const fn is_working(&self) -> bool {
        matches!(self.state, State::Reading(_) | State::Adding(_))
    }

    const fn can_add(&self) -> bool {
        matches!(self.state, State::Ready { .. } | State::Folder)
    }

    fn cancel(&self) {
        if let State::Reading(progress) | State::Adding(progress) = &self.state {
            progress.cancel();
        }
    }
}

impl Batch {
    fn is_working(&self) -> bool {
        self.items.iter().any(Item::is_working)
    }

    pub(super) fn cancel(&self) {
        self.items.iter().for_each(Item::cancel);
        tracing::info!("mod batch cancel asked");
    }
}

enum Job {
    Archive {
        preview: Arc<ArchivePreview>,
        name: String,
        target: Option<ModPath>,
    },
    Folder(PathBuf),
}

/// How an archive's reading or extraction ended, for the row it sits in.
fn outcome_text(err: &decanter_mods::Error) -> Text {
    if matches!(err, decanter_mods::Error::Cancelled) {
        Text::new("mods.archive.cancelled")
    } else {
        Text::new("mods.archive.refused").arg("reason", err)
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn kind_label(item: &Item) -> String {
    if item.is_folder {
        return t!("mods.batch.folder").into_owned();
    }
    item.path
        .extension()
        .map_or_else(String::new, |extension| extension.to_string_lossy().to_uppercase())
}

impl ModsTab {
    pub(super) fn pick_archive(cx: &Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(files) = rfd::AsyncFileDialog::new()
                .set_title(t!("mods.archive.pick_title"))
                .add_filter(t!("mods.archive.filter"), &["zip", "ZIP", "7z", "7Z", "rar", "RAR"])
                .pick_files()
                .await
            else {
                return;
            };
            let sources = files.iter().map(|file| file.path().to_path_buf()).collect();
            let _ = this.update(cx, |this, cx| this.add_paths(sources, cx));
        })
        .detach();
    }

    /// Puts `paths` in the batch, which opens if it was not, and starts reading the archives among
    /// them one after the other.
    pub(super) fn add_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        tracing::info!(count = paths.len(), "mods picked to add");
        if self.batch.as_ref().is_some_and(|batch| batch.adding) {
            return;
        }
        let mut items = Vec::with_capacity(paths.len());
        for path in paths {
            let is_listed = self
                .batch
                .as_ref()
                .is_some_and(|batch| batch.items.iter().any(|item| item.path == path))
                || items.iter().any(|item: &Item| item.path == path);
            if is_listed {
                continue;
            }
            let is_folder = path.is_dir();
            let name = cx.new(|cx| TextInput::new(Text::new("mods.archive.name"), cx));
            if is_folder {
                let shown = file_name(&path);
                name.update(cx, |input, cx| input.set_text(shown, cx));
            }
            items.push(Item {
                state: if is_folder { State::Folder } else { State::Waiting },
                path,
                is_folder,
                included: true,
                options: false,
                name,
            });
        }
        if items.is_empty() {
            return;
        }
        let batch = self.batch.get_or_insert_with(|| Batch {
            items: Vec::new(),
            adding: false,
        });
        batch.items.extend(items);
        self.error = None;
        self.notice = None;
        Self::follow(cx);
        self.read_next(cx);
        cx.notify();
    }

    fn read_next(&mut self, cx: &mut Context<Self>) {
        let Some(mods) = self.mods.clone() else {
            return;
        };
        let Some(batch) = self.batch.as_mut() else {
            return;
        };
        if batch.is_working() {
            return;
        }
        let Some(item) = batch.items.iter_mut().find(|item| matches!(item.state, State::Waiting)) else {
            return;
        };
        let progress = Arc::new(Progress::default());
        item.state = State::Reading(Arc::clone(&progress));
        let source = item.path.clone();
        tracing::info!(path = %source.display(), "mod archive read started");
        cx.spawn(async move |this, cx| {
            let path = source.clone();
            let read = tokio::task::spawn_blocking(move || mods.preview_archive(&source, &progress)).await;
            let _ = this.update(cx, |this, cx| {
                this.finish_read(&path, read, cx);
                this.read_next(cx);
            });
        })
        .detach();
    }

    fn finish_read(
        &mut self,
        path: &Path,
        read: Result<decanter_mods::Result<ArchivePreview>, tokio::task::JoinError>,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = self
            .batch
            .as_mut()
            .and_then(|batch| batch.items.iter_mut().find(|item| item.path == path))
        else {
            return;
        };
        match read {
            Ok(Ok(preview)) => {
                let name = preview.name().to_owned();
                item.name.update(cx, |input, cx| input.set_text(name, cx));
                item.included = preview.duplicate_of().is_none() && preview.target_certain();
                item.state = State::Ready {
                    target: preview.target().cloned(),
                    is_target_chosen: preview.target_certain(),
                    preview: Arc::new(preview),
                };
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "mod archive not read");
                item.included = false;
                item.state = State::Failed(outcome_text(&err));
            }
            Err(err) => {
                tracing::error!(error = %err, "reading the mod archive stopped");
                item.included = false;
                item.state = State::Failed(Text::verbatim(err));
            }
        }
        cx.notify();
    }

    fn remove_item(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(batch) = self.batch.as_mut() else {
            return;
        };
        if index >= batch.items.len() || batch.adding {
            return;
        }
        let removed = batch.items.remove(index);
        removed.cancel();
        if batch.items.is_empty() {
            self.batch = None;
        }
        cx.notify();
        self.read_next(cx);
    }

    /// Closes the dialog, stopping what it reads; while it adds, the mod being extracted is stopped
    /// and the rest are left out, which the pass then ends on.
    pub(super) fn cancel_batch(&mut self, cx: &mut Context<Self>) {
        let Some(batch) = self.batch.as_mut() else {
            return;
        };
        batch.cancel();
        if batch.adding {
            for item in &mut batch.items {
                if !item.is_working() {
                    item.included = false;
                }
            }
        } else {
            self.batch = None;
            tracing::info!("mod batch dismissed, nothing added");
        }
        cx.notify();
    }

    fn add_batch(&mut self, cx: &mut Context<Self>) {
        let Some(mods) = self.mods.clone() else {
            return;
        };
        let Some(batch) = self.batch.as_mut() else {
            return;
        };
        if batch.adding {
            return;
        }
        batch.adding = true;
        let account_id = self.target.account_id.clone();
        let enabled = self.enables_on_install();
        self.error = None;
        Self::follow(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                let next = this.update(cx, |this, cx| this.next_to_add(cx)).ok().flatten();
                let Some((path, job)) = next else {
                    break;
                };
                let progress = this
                    .update(cx, |this, _| this.adding_progress(&path))
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let (worker, account) = (mods.clone(), account_id.clone());
                let done = tokio::task::spawn_blocking(move || match job {
                    Job::Archive { preview, name, target } => worker
                        .import_archive(&preview, &name, target, &account, enabled, &progress)
                        .map(|_| ()),
                    Job::Folder(source) => worker.import_folder(&source, &account, enabled).map(|_| ()),
                })
                .await;
                let _ = this.update(cx, |this, cx| this.finish_add(&path, done, cx));
            }
            let _ = this.update(cx, |this, cx| this.end_batch(cx));
        })
        .detach();
    }

    /// The next included item to extract, marked as being added.
    fn next_to_add(&mut self, cx: &mut Context<Self>) -> Option<(PathBuf, Job)> {
        let batch = self.batch.as_mut()?;
        let item = batch.items.iter_mut().find(|item| item.included && item.can_add())?;
        let job = match &item.state {
            State::Ready { preview, target, .. } => {
                let typed = item.name.read(cx).text().trim().to_owned();
                Job::Archive {
                    preview: Arc::clone(preview),
                    name: if typed.is_empty() {
                        preview.name().to_owned()
                    } else {
                        typed
                    },
                    target: target.clone(),
                }
            }
            _ => Job::Folder(item.path.clone()),
        };
        item.state = State::Adding(Arc::new(Progress::default()));
        cx.notify();
        Some((item.path.clone(), job))
    }

    fn adding_progress(&self, path: &Path) -> Option<Arc<Progress>> {
        self.batch.as_ref()?.items.iter().find_map(|item| match &item.state {
            State::Adding(progress) if item.path == path => Some(Arc::clone(progress)),
            _ => None,
        })
    }

    fn finish_add(
        &mut self,
        path: &Path,
        done: Result<decanter_mods::Result<()>, tokio::task::JoinError>,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = self
            .batch
            .as_mut()
            .and_then(|batch| batch.items.iter_mut().find(|item| item.path == path))
        else {
            return;
        };
        match done {
            Ok(Ok(())) => {
                item.included = false;
                item.state = State::Added;
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "mod not added");
                item.state = State::Failed(outcome_text(&err));
            }
            Err(err) => {
                tracing::error!(error = %err, "adding the mod stopped");
                item.state = State::Failed(Text::verbatim(err));
            }
        }
        cx.notify();
    }

    /// Ends the pass: what was added leaves the list; the dialog stays only for what failed or was
    /// left out.
    fn end_batch(&mut self, cx: &mut Context<Self>) {
        if let Some(batch) = self.batch.as_mut() {
            batch.items.retain(|item| !matches!(item.state, State::Added));
            batch.adding = false;
            if batch.items.iter().all(|item| !matches!(item.state, State::Failed(_))) {
                self.batch = None;
            }
        }
        self.reload(cx);
    }

    /// Redraws the progress lines until nothing reads or extracts.
    fn follow(cx: &Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let working = this.update(cx, |this, cx| {
                    cx.notify();
                    this.batch.as_ref().is_some_and(Batch::is_working)
                });
                if !matches!(working, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn batch_panel(&self, window_title: &str, cx: &Context<Self>) -> Option<Div> {
        let batch = self.batch.as_ref()?;
        let ready = batch
            .items
            .iter()
            .filter(|item| item.included && item.can_add())
            .count();
        let needs_folder = batch
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item.state,
                    State::Ready {
                        is_target_chosen: false,
                        ..
                    }
                )
            })
            .count();
        let reading = batch
            .items
            .iter()
            .any(|item| matches!(item.state, State::Waiting | State::Reading(_)));
        let size: u64 = batch
            .items
            .iter()
            .filter(|item| item.included)
            .filter_map(|item| match &item.state {
                State::Ready { preview, .. } => Some(preview.size()),
                _ => None,
            })
            .sum();
        let can_add = ready > 0 && !reading && !batch.adding;
        let header = div()
            .flex()
            .items_center()
            .gap_3()
            .px_5()
            .py_4()
            .border_b_1()
            .border_color(rgb(theme::LINE))
            .child(theme::display(18.).child(t!("mods.batch.title").to_uppercase()))
            .child(
                theme::muted(t!("mods.batch.subtitle", game = window_title))
                    .flex_1()
                    .min_w_0(),
            )
            .child(theme::chip(t!("mods.batch.ready", count = ready), Tone::Ok))
            .children(
                (needs_folder > 0)
                    .then(|| theme::chip(t!("mods.batch.needs_folder", count = needs_folder), Tone::Warn)),
            );
        let rows = div()
            .id("mod-batch-list")
            .flex()
            .flex_col()
            .max_h(px(LIST_MAX_HEIGHT))
            .overflow_y_scroll()
            .children(
                batch
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| self.batch_row(index, item, batch.adding, cx)),
            );
        let footer = div()
            .flex()
            .items_center()
            .gap_4()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(rgb(theme::LINE))
            .bg(rgb(theme::BG_DEEP))
            .child(install_choice(
                "mod-batch-enable-on-install",
                self.enables_on_install(),
                install_label(),
                ModsTab::set_enable_on_install,
                cx,
            ))
            .child(div().flex_1())
            .child(theme::muted(t!(
                "mods.batch.selected",
                count = ready,
                size = crate::format::bytes(size)
            )))
            .child(
                button("mod-batch-cancel", ButtonKind::Secondary, t!("common.cancel"), false)
                    .on_click(cx.listener(|this, _, _, cx| this.cancel_batch(cx))),
            )
            .child(
                button(
                    "mod-batch-add",
                    ButtonKind::Primary,
                    if batch.adding {
                        t!("mods.batch.adding")
                    } else {
                        t!("mods.batch.add", count = ready)
                    },
                    !can_add,
                )
                .when(can_add, |b| {
                    b.on_click(cx.listener(|this, _, _, cx| this.add_batch(cx)))
                }),
            );
        let panel = div()
            .flex()
            .flex_col()
            .w(px(PANEL_WIDTH))
            .max_w_full()
            .rounded(px(theme::RADIUS_LG))
            .border_1()
            .border_color(rgb(theme::LINE))
            .bg(rgb(theme::BG_PANEL))
            .shadow(theme::popup_shadow())
            .overflow_hidden()
            .child(header)
            .child(rows)
            .child(footer);
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(16.))
                .px_4()
                .bg(theme::alpha(theme::BG_DEEP, 0.72))
                .child(panel),
        )
    }

    fn batch_row(&self, index: usize, item: &Item, adding: bool, cx: &Context<Self>) -> Div {
        let entity = cx.entity();
        let selectable = item.can_add()
            && !adding
            && !matches!(&item.state, State::Ready { preview, .. } if preview.duplicate_of().is_some());
        let name = item.name.read(cx).text().to_owned();
        let shown_name = if name.is_empty() { file_name(&item.path) } else { name };
        let mut chips: Vec<Div> = Vec::new();
        let mut place = None;
        let line = match &item.state {
            State::Waiting => theme::muted(t!("mods.batch.waiting")),
            State::Reading(progress) | State::Adding(progress) => {
                let (done, total) = progress.snapshot().unwrap_or_default();
                let text = if progress.is_cancelled() {
                    t!("mods.archive.cancelling")
                } else if matches!(item.state, State::Reading(_)) {
                    t!(
                        "mods.archive.reading",
                        done = crate::format::bytes(done),
                        total = crate::format::bytes(total)
                    )
                } else {
                    t!(
                        "mods.archive.extracting",
                        done = crate::format::bytes(done),
                        total = crate::format::bytes(total)
                    )
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(theme::muted(text))
                    .child(progress_bar(
                        ("mod-batch-progress", index),
                        progress
                            .snapshot()
                            .map(|(done, total)| done as f64 / total.max(1) as f64),
                        4.,
                    ))
            }
            State::Folder => theme::muted(item.path.display().to_string()),
            State::Added => theme::muted(t!("mods.batch.added")),
            State::Failed(text) => theme::error(text.clone()),
            State::Ready {
                preview,
                target,
                is_target_chosen,
            } => {
                if preview.duplicate_of().is_some() {
                    chips.push(theme::chip(t!("mods.batch.duplicate"), Tone::Error));
                }
                let (_, replaced) = preview.overrides(target.as_ref());
                if replaced > 0 {
                    chips.push(theme::chip(t!("mods.batch.replaces", count = replaced), Tone::Warn));
                }
                if preview.has_installer() {
                    chips.push(theme::chip(t!("mods.batch.installer"), Tone::Warn));
                }
                if !is_target_chosen {
                    chips.push(theme::chip(t!("mods.batch.pick_folder"), Tone::Warn));
                }
                let folders = std::iter::once((
                    SharedString::default(),
                    SharedString::from(t!("mods.archive.root").into_owned()),
                ))
                .chain(preview.folders().iter().map(|folder| {
                    let folder = SharedString::from(folder.to_string());
                    (folder.clone(), folder)
                }));
                let selected = target.as_ref().map(ModPath::to_string).unwrap_or_default();
                let is_duplicate = preview.duplicate_of().is_some();
                place = Some(
                    Select::new(("mod-batch-target", index), folders, selected)
                        .on_change(move |chosen, _, cx| {
                            let chosen = (!chosen.is_empty()).then(|| ModPath::parse(chosen).ok()).flatten();
                            entity.update(cx, |this, cx| {
                                if let Some(item) = this.batch.as_mut().and_then(|batch| batch.items.get_mut(index))
                                    && let State::Ready {
                                        target,
                                        is_target_chosen,
                                        ..
                                    } = &mut item.state
                                {
                                    *target = chosen;
                                    *is_target_chosen = true;
                                    item.included = !is_duplicate;
                                }
                                cx.notify();
                            });
                        })
                        .full_width(),
                );
                theme::muted(t!(
                    "mods.archive.compact",
                    file = preview.source_file_name(),
                    files = preview.files(),
                    size = crate::format::bytes(preview.size())
                ))
            }
        };
        let rename_open = item.options && matches!(item.state, State::Ready { .. });
        let name_cell = div()
            .id(("mod-batch-name", index))
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(rgb(theme::TEXT_BRIGHT)).child(shown_name))
                    .children(chips),
            )
            .child(line)
            .when(matches!(item.state, State::Ready { .. }), |cell| {
                cell.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(item) = this.batch.as_mut().and_then(|batch| batch.items.get_mut(index)) {
                        item.options = !item.options;
                    }
                    cx.notify();
                }))
            });
        let remove = button(
            ("mod-batch-remove", index),
            ButtonKind::Icon,
            t!("mods.batch.remove"),
            adding,
        )
        .when(!adding, |b| {
            b.on_click(cx.listener(move |this, _, _, cx| this.remove_item(index, cx)))
        });
        div()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(rgb(theme::LINE))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_5()
                    .py(px(10.))
                    .child(
                        div()
                            .id(("mod-batch-include", index))
                            .when(selectable, |cell| {
                                cell.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(item) = this.batch.as_mut().and_then(|batch| batch.items.get_mut(index))
                                    {
                                        item.included = !item.included;
                                    }
                                    cx.notify();
                                }))
                            })
                            .child(checkbox_large(item.included).when(!selectable, |b| b.opacity(0.4))),
                    )
                    .child(theme::chip(kind_label(item), Tone::Neutral))
                    .child(name_cell)
                    .children(place.map(|select| div().w(px(170.)).flex_none().child(select)))
                    .child(remove),
            )
            .when(rename_open, |row| {
                row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px_5()
                        .pb(px(10.))
                        .pl(px(60.))
                        .child(div().w(px(90.)).child(theme::muted(t!("mods.archive.name"))))
                        .child(div().flex_1().min_w_0().child(item.name.clone()))
                        .children(match &item.state {
                            State::Ready { preview, .. } => preview
                                .stripped()
                                .map(|folder| theme::muted(t!("mods.archive.stripped", folder = folder.as_str()))),
                            _ => None,
                        }),
                )
            })
    }
}
