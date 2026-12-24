//! The game's third-party mods: add a folder of loose files or a zip, 7z or RAR archive, turn each
//! on or off for this account, see which files they replace, and remove one after saying what goes.
//! Changes apply at the next launch, never while the game runs (docs/concepts/third-party-mods-design.md).
//!
//! A tab of the game's detail view, which keeps it while the same game stays selected and drops it
//! on another selection or an uninstall; dropping it stops what it still reads, extracts or
//! downloads, since nothing would be left to show the outcome.

mod attention;
mod batch;
mod credits;
mod dll;
mod modio;
mod nexus;
mod order;
mod packs;
mod replace;
mod saves;
mod search;
mod steam;
mod thunderstore;
mod toggles;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use decanter_core::Game;
use decanter_mods::{EffectiveOverride, GameMods, ModConflicts, ModId, ModManifest, ModPath, SaveState};
use gpui::{Context, Div, ExternalPaths, SharedString, Window, div, prelude::*, px};
use rust_i18n::t;

use crate::i18n::Text;
use crate::state::AppState;
use crate::theme::{self, Tone};
use crate::widgets::{ButtonKind, button, confirm_panel};
use batch::Batch;
use nexus::Browser as NexusBrowser;
use order::PendingMove;
use thunderstore::{Browser, UpdateCheck};

/// How many paths an expanded conflict lists before summing up the rest.
const SHOWN_PATHS: usize = 50;
/// How many of the game's own files in the play tree are named before summing up the rest.
const SHOWN_WRITTEN: usize = 5;
/// The narrowest the mod list and the open panels get side by side; narrower, the panels go below.
const COLUMN_MIN: f32 = 440.;
/// The tab's least height while the add dialog is open, so the dialog laid over it is not cut short.
const BATCH_MIN_HEIGHT: f32 = 620.;

/// Which game the tab is about, shared with the browsers.
struct Target {
    account_id: String,
    product_id: String,
    title: String,
}

/// A line of controls, at most 520px wide.
fn field_row() -> Div {
    div().flex().gap(px(10.)).mb_3().max_w(px(520.))
}

struct Row {
    manifest: ModManifest,
    enabled: bool,
    /// Its slot in this account's load order, on or off; `None` for a mod only other accounts have
    /// had.
    position: Option<usize>,
    /// The game files an update changed under it, which leave it out until kept or disabled.
    attention: Option<Vec<ModPath>>,
    /// Accounts whose set has it enabled.
    users: usize,
    conflicts: Option<ModConflicts>,
    /// Names of the mods a hard constraint wants before this one that come after it.
    unmet: Vec<String>,
}

struct Loaded {
    /// The account's load order, on and off alike, then the mods it never had as they were added.
    rows: Vec<Row>,
    names: HashMap<ModId, String>,
    written_by_game: Vec<ModPath>,
    saves: SaveState,
    slot_count: usize,
    /// What the enabled mods ask Wine for, the later one winning a DLL.
    dll: Vec<EffectiveOverride>,
    /// The account's switch for every mod of the game.
    is_active: bool,
    enable_on_install: bool,
    /// For a Steam game, the pass that copied the mods into its folder before this read.
    applied: Option<steam::Applied>,
}

pub(super) struct ModsTab {
    target: Rc<Target>,
    mods: Option<GameMods>,
    loaded: Option<Loaded>,
    running: bool,
    /// Whether the app's run list had the game at the last look, so a launch or an exit reloads.
    listed_running: bool,
    busy: Option<Text>,
    expanded: HashSet<ModId>,
    confirm_remove: Option<ModId>,
    confirm_move: Option<PendingMove>,
    /// *Activar todos* waiting for the user's answer, with the winners it takes from mods on now.
    confirm_enable_all: Option<decanter_mods::OrderChange>,
    /// Whether *Copiar las partidas* waits for the user's answer.
    confirm_copy_saves: bool,
    /// The row *Ver en Instalados* came to.
    highlight: Option<ModId>,
    /// Whether a mod installed from here starts on; `None` until the set file is first read, so a
    /// reload never undoes a choice still being written.
    enable_on_install: Option<bool>,
    /// The folders and archives picked or dropped, listed together until they are added or dismissed.
    batch: Option<Batch>,
    /// A plain line about the last action, such as a cancelled import.
    notice: Option<Text>,
    /// Per mod, the files that are no longer what was imported, once checked.
    verified: HashMap<ModId, Vec<ModPath>>,
    /// The Thunderstore browser, while open.
    thunderstore: Option<Browser>,
    /// Per mod from Thunderstore, its last update check.
    updates: HashMap<ModId, UpdateCheck>,
    /// The mod.io browser, while open.
    modio: Option<modio::Browser>,
    /// Per mod from mod.io, its last update check.
    modio_updates: HashMap<ModId, modio::UpdateCheck>,
    /// The Nexus Mods browser, while open.
    nexus: Option<NexusBrowser>,
    /// Per mod from Nexus Mods, its last update check, only ever asked by its button.
    nexus_updates: HashMap<ModId, nexus::UpdateCheck>,
    /// The Packs section's state, once it was shown.
    packs: Option<packs::Packs>,
    /// Which section fills the tab (TODO: the full sub-navigation of feat-mods-search replaces
    /// Ajustes' experimental switch for Nexus Mods (decision #1635), read at every reload.
    nexus_experimental: bool,
    /// Which section the tab shows, and the query box its provider sections share.
    search: search::Surface,
    error: Option<Text>,
}

impl ModsTab {
    pub(super) fn new(game: &Game, cx: &mut Context<Self>) -> Self {
        let background = AppState::get(cx).background.clone();
        let listed_running = background.read(cx).running.contains(&game.id);
        // Play sits right above the tab, so the lock has to follow a launch and an exit, after
        // which the play tree may also hold new files the game wrote.
        cx.observe(&background, |this: &mut Self, background, cx| {
            let listed = background.read(cx).running.contains(&this.target.product_id);
            if listed != this.listed_running {
                this.listed_running = listed;
                this.reload(cx);
            }
        })
        .detach();
        cx.on_release(|this: &mut Self, _| this.stop_work()).detach();
        let search = search::Surface::new(cx);
        let mut this = Self {
            target: Rc::new(Target {
                account_id: game.account_id.clone(),
                product_id: game.id.clone(),
                title: game.title.clone(),
            }),
            mods: None,
            loaded: None,
            running: false,
            listed_running,
            busy: None,
            expanded: HashSet::new(),
            confirm_remove: None,
            confirm_move: None,
            confirm_enable_all: None,
            confirm_copy_saves: false,
            highlight: None,
            enable_on_install: None,
            batch: None,
            notice: None,
            verified: HashMap::new(),
            thunderstore: None,
            updates: HashMap::new(),
            modio: None,
            modio_updates: HashMap::new(),
            nexus: None,
            nexus_updates: HashMap::new(),
            packs: None,
            nexus_experimental: false,
            search,
            error: None,
        };
        this.reload(cx);
        this
    }

    fn stop_work(&mut self) {
        if let Some(batch) = self.batch.take() {
            batch.cancel();
        }
        if let Some(browser) = self.thunderstore.take() {
            browser.discard();
        }
        if let Some(browser) = self.modio.take() {
            browser.discard();
        }
        if let Some(browser) = self.nexus.take() {
            browser.discard();
        }
        if let Some(packs) = self.packs.take() {
            packs.discard();
        }
    }

    pub(super) fn reload(&mut self, cx: &Context<Self>) {
        let account_id = self.target.account_id.clone();
        let installed = crate::core::installed_game(&account_id, &self.target.product_id);
        self.mods = installed.as_ref().and_then(crate::mods::for_game);
        self.running = crate::launch::is_running(&account_id, &self.target.product_id);
        let is_running = self.running;
        self.nexus_experimental = crate::nexus::is_experimental();
        if !self.nexus_experimental
            && let Some(browser) = self.nexus.take()
        {
            browser.discard();
        }
        self.follow_nexus_switch();
        let (Some(mods), Some(game)) = (self.mods.clone(), installed) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let saves = crate::mods::save_state(&account_id, &game)
                .await
                .inspect_err(
                    |err| tracing::warn!(game_id = %game.game_id, %err, "the game's saves could not be compared"),
                )
                .unwrap_or_default();
            let read = tokio::task::spawn_blocking(move || {
                let applied = steam::apply(&mods, &account_id, is_running);
                snapshot(&mods, &account_id, &game.build_id, saves, applied)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match read {
                    Ok(Ok(loaded)) => {
                        this.enable_on_install.get_or_insert(loaded.enable_on_install);
                        this.tell_differing_saves(!loaded.saves.differs.is_empty(), cx);
                        this.loaded = Some(loaded);
                    }
                    Ok(Err(err)) => {
                        tracing::error!(error = %err, "could not read the game's mods");
                        this.error = Some(Text::verbatim(err));
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "reading the game's mods stopped");
                        this.error = Some(Text::verbatim(err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Runs `work` off the UI with every action disabled meanwhile, then reads the mods again.
    fn run(
        &mut self,
        busy: Text,
        work: impl FnOnce(&GameMods, &str) -> decanter_mods::Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(mods) = self.mods.clone() else {
            return;
        };
        let account_id = self.target.account_id.clone();
        self.busy = Some(busy);
        self.error = None;
        self.notice = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = tokio::task::spawn_blocking(move || work(&mods, &account_id)).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        tracing::error!(error = %err, "mod change failed");
                        this.error = Some(Text::verbatim(err));
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "mod change stopped");
                        this.error = Some(Text::verbatim(err));
                    }
                }
                this.reload(cx);
            });
        })
        .detach();
    }

    fn toggle(&mut self, id: ModId, enabled: bool, cx: &mut Context<Self>) {
        self.run(
            Text::new("library.detail.mods.applying"),
            move |mods, account| mods.set_enabled(account, &id, enabled),
            cx,
        );
    }

    fn add(cx: &Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(folders) = rfd::AsyncFileDialog::new()
                .set_title(t!("library.detail.mods.pick_title"))
                .pick_folders()
                .await
            else {
                return;
            };
            let sources = folders.iter().map(|folder| folder.path().to_path_buf()).collect();
            let _ = this.update(cx, |this, cx| this.add_paths(sources, cx));
        })
        .detach();
    }

    /// Anything dropped on the tab joins the list of mods being added, opening it if it was not;
    /// folders are loose files, the rest is read as archives.
    fn dropped(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        let is_listing = self.batch.is_some() && !self.running;
        if self.is_locked() && !is_listing {
            tracing::info!("drop on the mods tab ignored, it is busy or the game runs");
            return;
        }
        self.show_installed(cx);
        self.add_paths(paths.paths().to_vec(), cx);
    }

    fn is_locked(&self) -> bool {
        self.running
            || self.busy.is_some()
            || self.confirm_move.is_some()
            || self.confirm_enable_all.is_some()
            || self.confirm_copy_saves
            || self.batch.is_some()
            || self.thunderstore.as_ref().is_some_and(Browser::is_busy)
            || self.modio.as_ref().is_some_and(modio::Browser::is_busy)
            || self.nexus.as_ref().is_some_and(NexusBrowser::is_busy)
            || self.packs.as_ref().is_some_and(packs::Packs::is_busy)
    }

    fn remove(&mut self, id: ModId, cx: &mut Context<Self>) {
        self.confirm_remove = None;
        self.run(
            Text::new("library.detail.mods.removing"),
            move |mods, _| mods.remove(&id),
            cx,
        );
    }

    fn mod_row(&self, index: usize, row: &Row, last: bool, locked: bool, cx: &Context<Self>) -> impl IntoElement {
        let names = self.loaded.as_ref().map(|loaded| &loaded.names);
        let name_of = |id: &ModId| -> String {
            names
                .and_then(|names| names.get(id).cloned())
                .unwrap_or_else(|| id.to_string())
        };
        let id = row.manifest.id.clone();
        let enabled = row.enabled;
        let toggle_id = id.clone();
        let remove_id = id.clone();
        let expand_id = id.clone();
        let expanded = self.expanded.contains(&id);
        let summary = t!(
            "library.detail.mods.summary",
            files = row.manifest.files.len(),
            size = crate::format::bytes(row.manifest.size())
        );

        let conflict_count = row.conflicts.as_ref().map_or(0, |conflicts| {
            conflicts.overrides.len() + usize::from(!conflicts.overrides_game.is_empty())
        });
        let origin_chip = match row.manifest.origin.as_ref().map(|origin| origin.platform.as_str()) {
            Some("nexus") => Some(theme::chip("Nexus", Tone::Warn)),
            Some("thunderstore") => Some(theme::chip("Thunderstore", Tone::Info)),
            Some("modio") => Some(theme::chip("mod.io", Tone::Info)),
            Some(other) => Some(theme::chip(other, Tone::Neutral)),
            None => Some(theme::chip(t!("mods.row.local"), Tone::Neutral)),
        };
        let version_chip = row
            .manifest
            .origin
            .as_ref()
            .map(|origin| theme::chip(format!("v{}", origin.version.trim_start_matches('v')), Tone::Neutral));
        let initials: String = row
            .manifest
            .name
            .split(|character: char| !character.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .filter_map(|word| word.chars().next())
            .take(2)
            .collect::<String>()
            .to_uppercase();
        let target_text = row
            .manifest
            .target
            .as_ref()
            .map_or_else(|| t!("mods.archive.root").into_owned(), ToString::to_string);
        let header = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .id(("mod-toggle", index))
                    .when(!locked, |toggle| {
                        toggle
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle(toggle_id.clone(), !enabled, cx)))
                    })
                    .child(crate::widgets::switch(enabled).when(locked, |b| b.opacity(0.4))),
            )
            .children(self.order_controls(index, row, locked, cx))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(36.))
                    .rounded(px(theme::RADIUS))
                    .bg(gpui::rgb(theme::BG_PANEL))
                    .border_1()
                    .border_color(gpui::rgb(theme::LINE))
                    .font_family(theme::DISPLAY)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(gpui::rgb(theme::ACCENT_BLUE))
                    .child(initials),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(gpui::rgb(theme::TEXT_BRIGHT))
                                    .child(row.manifest.name.clone()),
                            )
                            .children(origin_chip)
                            .children(version_chip)
                            .children(
                                row.attention
                                    .is_some()
                                    .then(|| theme::chip(t!("mods.row.attention"), Tone::Warn)),
                            )
                            .children(
                                (conflict_count > 0)
                                    .then(|| theme::chip(t!("mods.row.conflicts", count = conflict_count), Tone::Warn)),
                            ),
                    )
                    .child(theme::muted(format!("{summary} \u{2192} {target_text}")).text_size(px(12.))),
            )
            .child(
                button(
                    ("mod-remove", index),
                    ButtonKind::Icon,
                    t!("library.detail.mods.remove"),
                    locked,
                )
                .when(!locked, |b| {
                    b.on_click(cx.listener(move |this, _, _, cx| {
                        this.confirm_remove = Some(remove_id.clone());
                        cx.notify();
                    }))
                }),
            );

        let is_active = self.is_active();
        let mut lines = row
            .conflicts
            .as_ref()
            .map(|conflicts| conflict_lines(conflicts, &name_of))
            .unwrap_or_default();
        if !is_active {
            for (label, _) in &mut lines {
                *label = toggles::no_effect(label);
            }
        }
        let has_conflicts = !lines.is_empty();
        let details = has_conflicts.then(|| {
            let toggle_label = if expanded {
                t!("library.detail.mods.hide_files")
            } else {
                t!("library.detail.mods.show_files")
            };
            div()
                .flex()
                .flex_col()
                .gap_1()
                .pl(gpui::px(29.))
                .text_size(gpui::px(12.5))
                .children(lines.into_iter().map(|(label, paths)| {
                    div()
                        .flex()
                        .flex_col()
                        .child(theme::muted(label))
                        .when(expanded, |block| block.children(path_list(paths)))
                }))
                .child(
                    div()
                        .id(("mod-expand", index))
                        .cursor_pointer()
                        .text_color(gpui::rgb(theme::ACCENT_BLUE))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.expanded.remove(&expand_id) {
                                this.expanded.insert(expand_id.clone());
                            }
                            cx.notify();
                        }))
                        .child(toggle_label),
                )
        });

        let item = div()
            .flex()
            .flex_col()
            .gap_2()
            .px(gpui::px(18.))
            .py(gpui::px(12.))
            .when(!enabled || !is_active, |item| item.opacity(0.6))
            .when(row.attention.is_some(), |item| {
                item.bg(theme::alpha(theme::ACCENT_GOLD, 0.05))
                    .border_l_2()
                    .border_color(gpui::rgb(theme::ACCENT_GOLD))
            })
            .when(self.highlight.as_ref() == Some(&id), |item| {
                item.bg(gpui::rgb(theme::BG_PANEL_LIGHT))
            })
            .when(!last, |item| item.border_b_1().border_color(gpui::rgb(theme::LINE)));
        Self::drop_target(item, row, locked, cx)
            .child(header)
            .children(Self::constraint_block(row))
            .children(details)
            .children(self.dll_block(index, row, locked, cx))
            .children(self.attention_block(index, row, locked, cx))
            .child(self.verify_block(index, row, locked, cx))
            .children(Self::credits_block(index, row.manifest.origin.as_ref()))
            .children(self.origin_block(index, &row.manifest.id, row.manifest.origin.as_ref(), locked, cx))
            .children(self.modio_origin_block(index, &row.manifest.id, row.manifest.origin.as_ref(), locked, cx))
            .children(self.nexus_origin_block(index, &row.manifest.id, row.manifest.origin.as_ref(), locked, cx))
    }

    /// Makes `tab` where mods are dropped: files let go over it are mods of this game, never programs
    /// for the library, which the window's highlight says while they are dragged over it.
    fn drop_zone(tab: gpui::Div, cx: &Context<Self>) -> gpui::Div {
        tab.on_drag_move::<ExternalPaths>(|event, _, cx| {
            if event.bounds.contains(&event.event.position) {
                cx.set_global(crate::views::dropped::DropZone::Mods);
            }
        })
        .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| this.dropped(paths, cx)))
        .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(gpui::rgb(theme::BG_PANEL_LIGHT)))
    }

    fn confirmation(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let id = self.confirm_remove.clone()?;
        let row = self.loaded.as_ref()?.rows.iter().find(|row| row.manifest.id == id)?;
        let body = t!(
            "library.detail.mods.remove_body",
            size = crate::format::bytes(row.manifest.size()),
            accounts = row.users
        );
        Some(confirm_panel(
            "mod-remove-confirm",
            t!("library.detail.mods.remove_title", name = row.manifest.name),
            body,
            t!("library.detail.mods.remove"),
            cx.listener(move |this, _, _, cx| this.remove(id.clone(), cx)),
            cx.listener(|this, _, _, cx| {
                this.confirm_remove = None;
                cx.notify();
            }),
        ))
    }
}

/// What the tab shows, read off the UI: every mod of the game with this account's choice, and the
/// conflicts among the enabled ones.
fn snapshot(
    mods: &GameMods,
    account_id: &str,
    build_id: &str,
    saves: SaveState,
    applied: Option<steam::Applied>,
) -> decanter_mods::Result<Loaded> {
    let all = mods.list()?;
    let mut attention = mods.needing_attention(account_id, build_id)?;
    let slots = mods.load_order(account_id)?;
    let mut conflicts = mods.conflicts(account_id)?;
    let dll = mods.dll_overrides(account_id)?;
    let written_by_game = mods.written_by_game(account_id)?;
    let is_active = mods.is_active(account_id)?;
    let enable_on_install = mods.enables_on_install(account_id)?;
    let names: HashMap<ModId, String> = all
        .iter()
        .map(|manifest| (manifest.id.clone(), manifest.name.clone()))
        .collect();
    let order: HashMap<&ModId, (usize, bool)> = slots
        .iter()
        .enumerate()
        .map(|(index, slot)| (&slot.id, (index, slot.enabled)))
        .collect();
    let slot_of = |id: &ModId| order.get(id).map(|&(index, _)| index);
    let constraints = decanter_mods::constraints(&all);
    let mut rows = Vec::with_capacity(all.len());
    for manifest in all {
        let users = mods.users(&manifest.id)?.len();
        let position = slot_of(&manifest.id);
        let unmet = constraints
            .iter()
            .filter(|constraint| {
                constraint.then == manifest.id
                    && slot_of(&constraint.first)
                        .zip(position)
                        .is_some_and(|(first, then)| first > then)
            })
            .filter_map(|constraint| names.get(&constraint.first).cloned())
            .collect();
        rows.push(Row {
            enabled: order.get(&manifest.id).is_some_and(|&(_, enabled)| enabled),
            position,
            attention: attention.remove(&manifest.id),
            users,
            conflicts: conflicts.remove(&manifest.id),
            unmet,
            manifest,
        });
    }
    rows.sort_by_key(|row| row.position.unwrap_or(usize::MAX));
    Ok(Loaded {
        rows,
        names,
        written_by_game,
        saves,
        slot_count: slots.len(),
        dll,
        is_active,
        enable_on_install,
        applied,
    })
}

/// One line per kind of conflict of a mod, each with the paths it is about.
fn conflict_lines<'row>(
    conflicts: &'row ModConflicts,
    name_of: &dyn Fn(&ModId) -> String,
) -> Vec<(SharedString, &'row [ModPath])> {
    let mut lines: Vec<(SharedString, &[ModPath])> = Vec::new();
    if !conflicts.overrides_game.is_empty() {
        lines.push((
            t!(
                "library.detail.mods.overrides_game",
                count = conflicts.overrides_game.len()
            )
            .into_owned()
            .into(),
            conflicts.overrides_game.as_slice(),
        ));
    }
    for (other, paths) in &conflicts.overrides {
        lines.push((
            t!(
                "library.detail.mods.overrides",
                name = name_of(other),
                count = paths.len()
            )
            .into_owned()
            .into(),
            paths.as_slice(),
        ));
    }
    for (other, paths) in &conflicts.overridden_by {
        lines.push((
            t!(
                "library.detail.mods.overridden_by",
                name = name_of(other),
                count = paths.len()
            )
            .into_owned()
            .into(),
            paths.as_slice(),
        ));
    }
    lines
}

fn path_list(paths: &[ModPath]) -> impl Iterator<Item = gpui::Div> + '_ {
    let rest = paths.len().saturating_sub(SHOWN_PATHS);
    paths
        .iter()
        .take(SHOWN_PATHS)
        .map(|path| theme::mono().pl_2().child(path.to_string()))
        .chain((rest > 0).then(|| theme::muted(t!("library.detail.mods.more", count = rest)).pl_2()))
}

impl Render for ModsTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.mods.is_none() {
            return theme::muted(t!("library.properties.not_installed"));
        }
        let locked = self.is_locked();
        if self.search.section() == search::Section::Packs {
            return Self::drop_zone(div(), cx)
                .flex()
                .flex_col()
                .gap_3()
                .child(self.section_nav(cx))
                .children(self.notice.as_ref().map(theme::muted))
                .children(self.error.as_ref().map(theme::error))
                .child(self.packs_section(locked, cx));
        }
        let add_label = self.busy.as_ref().map_or_else(
            || SharedString::from(t!("library.detail.mods.add").into_owned()),
            SharedString::from,
        );
        let actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(10.))
            .child(
                button(
                    "mod-add-archive",
                    ButtonKind::Primary,
                    t!("mods.archive.add_button"),
                    locked,
                )
                .when(!locked, |b| {
                    b.on_click(cx.listener(|_, _, _, cx| Self::pick_archive(cx)))
                }),
            )
            .child(
                button("mod-add", ButtonKind::Secondary, add_label, locked)
                    .when(!locked, |b| b.on_click(cx.listener(|_, _, _, cx| Self::add(cx)))),
            )
            .children((self.nexus_experimental && !self.unidentified().is_empty()).then(|| {
                button(
                    "mod-identify-nexus",
                    ButtonKind::Secondary,
                    t!("mods.nexus.identify"),
                    locked,
                )
                .when(!locked, |b| {
                    b.on_click(cx.listener(|this, _, _, cx| this.identify_with_nexus(cx)))
                })
            }))
            .children(self.running.then(|| theme::muted(t!("library.detail.mods.running"))));

        let list = match &self.loaded {
            None => theme::muted(t!("library.detail.mods.loading")),
            Some(loaded) if loaded.rows.is_empty() => theme::muted(t!("library.detail.mods.none")),
            Some(loaded) => {
                let count = loaded.rows.len();
                theme::card()
                    .child(
                        div()
                            .px(px(18.))
                            .py(px(8.))
                            .border_b_1()
                            .border_color(gpui::rgb(theme::LINE))
                            .bg(gpui::rgb(theme::BG_DEEP))
                            .text_size(px(10.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(gpui::rgb(theme::TEXT_MUTED))
                            .child(t!("mods.order.later_wins").to_uppercase()),
                    )
                    .children(
                        loaded
                            .rows
                            .iter()
                            .enumerate()
                            .map(|(index, row)| self.mod_row(index, row, index + 1 == count, locked, cx)),
                    )
            }
        };

        let written = self
            .loaded
            .as_ref()
            .filter(|loaded| !loaded.written_by_game.is_empty())
            .map(|loaded| {
                let shown = loaded
                    .written_by_game
                    .iter()
                    .take(SHOWN_WRITTEN)
                    .map(ModPath::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                theme::muted(format!(
                    "{} {shown}",
                    t!(
                        "library.detail.mods.written_by_game",
                        count = loaded.written_by_game.len()
                    )
                ))
            });

        let column = || {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .flex_1()
                .flex_basis(px(COLUMN_MIN))
                .min_w_0()
        };
        let mod_list = column()
            .children(self.confirmation(cx))
            .children(self.move_confirmation(cx))
            .children(self.enable_all_confirmation(cx))
            .child(list)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(54.))
                    .px_4()
                    .rounded(px(theme::RADIUS_LG))
                    .border_1()
                    .border_dashed()
                    .border_color(gpui::rgb(theme::ACCENT_BLUE_DIM))
                    .child(theme::muted(t!("mods.archive.note")).text_size(px(12.5))),
            )
            .child(
                theme::muted(if self.copies_into_install() {
                    t!("mods.steam.note")
                } else {
                    t!("library.detail.mods.note")
                })
                .text_size(px(12.)),
            )
            .children(written);

        let is_installed = self.search.section() == search::Section::Installed;
        Self::drop_zone(div(), cx)
            .relative()
            .when(self.batch.is_some(), |tab| tab.min_h(px(BATCH_MIN_HEIGHT)))
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(self.section_nav(cx))
                    .when(is_installed, |bar| bar.child(actions)),
            )
            .children(self.notice.as_ref().map(theme::muted))
            .children(self.error.as_ref().map(theme::error))
            .children(self.provider_section(locked, cx))
            .when(is_installed, |tab| {
                tab.children(self.switch_panel(locked, cx))
                    .children(self.steam_panel(locked, cx))
                    .children(self.saves_panel(locked, cx))
                    .children(self.copy_saves_confirmation(cx))
                    .child(mod_list)
            })
            .children(self.batch_panel(&self.target.title, cx))
    }
}
