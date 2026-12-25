//! The main window's frame: topbar (logo, sections, profile switcher,
//! window controls), the current section, and the download strip along
//! the bottom. Files dropped anywhere on it are added as external games
//! ([`super::dropped`]), a PS dump's folder goes to the PS section's add, and
//! anything dropped while the Raven section is shown goes to Raven's programs.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use decanter_core::Profile;
use decanter_core::capabilities::Feature;
use decanter_core::secrets::{self, FileOffer};
use gpui::{
    AnyElement, App, Context, Entity, ExternalPaths, FontWeight, SharedString, StyleRefinement, Window, div,
    prelude::*, px, rgb,
};
use rust_i18n::t;

use super::chrome;
use super::downloads::DownloadsView;
use super::dropped::{self, DropNotice};
use super::external::ExternalView;
use super::library::LibraryView;
use super::passphrase::{Closed, PassphrasePrompt};
use super::ps::PsView;
use super::raven::RavenView;
use super::settings::SettingsView;
use super::storage::StorageView;
use super::update_notice;
use crate::capabilities::Caps;
use crate::i18n::Text;
use crate::state::{AppState, GogLibrary, InstallStatus, Ps, Raven};
use crate::theme;
use crate::widgets::{ButtonKind, Select, button, menu, progress_bar, select::SelectStyle};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Library,
    Storage,
    Downloads,
    Ps,
    Settings,
    External,
    Raven,
}

/// Sentinel select value for a library whose disk isn't there: not a real
/// profile id (those are uuids), so it can never collide with one.
const UNAVAILABLE_OPTION: &str = "__unavailable__";

pub struct Shell {
    page: Page,
    library: Entity<LibraryView>,
    /// Built on first visit and kept, so coming back to a section finds it
    /// as it was left.
    storage: Option<Entity<StorageView>>,
    downloads: Option<Entity<DownloadsView>>,
    ps: Option<Entity<PsView>>,
    settings: Option<Entity<SettingsView>>,
    external: Option<Entity<ExternalView>>,
    raven: Option<Entity<RavenView>>,
    profiles: Vec<(PathBuf, Option<Vec<Profile>>)>,
    on_close: Rc<dyn Fn(&mut Window, &mut App)>,
    /// Files are being dragged over the window.
    drop_hover: bool,
    drop_notice: Option<DropNotice>,
    /// Why the profile picked in the switcher, in another library, wasn't switched to.
    switch_error: Option<Text>,
    /// Asked once per run, when the keyring cannot keep secrets and the passphrase file can.
    passphrase: Option<Entity<PassphrasePrompt>>,
}

impl Shell {
    pub fn new(on_close: Rc<dyn Fn(&mut Window, &mut App)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::get(cx).clone();
        crate::core::load_hiding_enabled(cx);
        // The hidden-mode shortcut is the shell's, not the library's, since it works wherever the
        // focus is inside the library page, which has no focus handle of its own.
        cx.observe_keystrokes(|this, event, _, cx| {
            let keystroke = &event.keystroke;
            let is_hidden_mode = keystroke.key == "h" && keystroke.modifiers.control && keystroke.modifiers.shift;
            if is_hidden_mode && this.page == Page::Library && crate::core::hiding_enabled(cx) {
                this.library.update(cx, LibraryView::toggle_hidden_mode);
            }
        })
        .detach();
        let mut external_request = state.session.read(cx).external_request;
        let mut downloads_request = state.session.read(cx).downloads_request;
        let mut ps_request = state.session.read(cx).ps_request;
        let mut library_request = state.session.read(cx).library_request;
        cx.observe_in(&state.session, window, move |this, session, window, cx| {
            this.reload_profiles();
            if this.page == Page::Raven && !raven_shown(cx) {
                this.navigate(Page::Library, window, cx);
            }
            let (request, editing, games) = {
                let session = session.read(cx);
                (
                    session.external_request,
                    session.external_edit.clone(),
                    session.external_games,
                )
            };
            if request != external_request {
                external_request = request;
                this.navigate(Page::External, window, cx);
                if let Some(view) = &this.external {
                    view.update(cx, |view, cx| {
                        view.start(editing, cx);
                        if games {
                            view.show_games(cx);
                        }
                    });
                }
                if games {
                    session.update(cx, |session, _| session.external_games = false);
                }
            }
            let asked = session.read(cx).downloads_request;
            if asked != downloads_request {
                downloads_request = asked;
                this.navigate(Page::Downloads, window, cx);
            }
            let asked = session.read(cx).library_request;
            if asked != library_request {
                library_request = asked;
                this.navigate(Page::Library, window, cx);
            }
            let asked = session.read(cx).ps_request;
            if asked != ps_request {
                ps_request = asked;
                this.navigate(Page::Ps, window, cx);
            }
            if session.read(cx).settings_request.is_some() {
                this.navigate(Page::Settings, window, cx);
                if let Some(view) = &this.settings {
                    view.update(cx, SettingsView::open_requested);
                }
            }
            cx.notify();
        })
        .detach();
        cx.observe(&state.background, |_, _, cx| cx.notify()).detach();
        cx.observe(&state.updates, |_, _, cx| cx.notify()).detach();
        cx.observe(&state.library, |_, _, cx| cx.notify()).detach();
        let mut this = Self {
            page: Page::Library,
            library: cx.new(|cx| LibraryView::new(window, cx)),
            storage: None,
            downloads: None,
            ps: None,
            settings: None,
            external: None,
            raven: None,
            profiles: Vec::new(),
            on_close,
            drop_hover: false,
            drop_notice: None,
            switch_error: None,
            passphrase: None,
        };
        this.reload_profiles();
        cx.spawn(async move |this, cx| {
            let Some(offer) = cx.background_spawn(async { secrets::store().file_offer() }).await else {
                return;
            };
            let _ = this.update(cx, |this, cx| this.offer_passphrase(offer, cx));
        })
        .detach();
        this
    }

    fn offer_passphrase(&mut self, offer: FileOffer, cx: &mut Context<Self>) {
        let prompt = cx.new(|cx| PassphrasePrompt::new(offer, cx));
        cx.subscribe(&prompt, |this, _, closed: &Closed, cx| {
            this.passphrase = None;
            if closed.is_unlocked {
                // Sessions that failed to read while there was no store are read again.
                AppState::get(cx).library.clone().update(cx, GogLibrary::refresh);
            }
            cx.notify();
        })
        .detach();
        self.passphrase = Some(prompt);
        cx.notify();
    }

    fn reload_profiles(&mut self) {
        self.profiles = crate::core::profiles_by_library();
    }

    fn library_of(&self, profile_id: &str) -> Option<&Path> {
        self.profiles.iter().find_map(|(root, profiles)| {
            profiles
                .iter()
                .flatten()
                .any(|profile| profile.id == profile_id)
                .then_some(root.as_path())
        })
    }

    /// A click on a section of the topbar. Unlike `back`, it also closes a shelf opened as a page.
    fn navigate(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if page == Page::Library {
            let session = AppState::get(cx).session.clone();
            session.update(cx, |session, _| {
                session.library_shelves = session.library_shelves.wrapping_add(1)
            });
        }
        self.show(page, window, cx);
    }

    fn show(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if page == Page::Library {
            // Even while already there: the click is how you get back from
            // a game's detail to the shelf browser.
            let session = AppState::get(cx).session.clone();
            session.update(cx, |session, cx| {
                session.library_home = session.library_home.wrapping_add(1);
                cx.notify();
            });
        }
        match page {
            Page::Library => {}
            Page::Storage => match &self.storage {
                Some(storage) => storage.update(cx, StorageView::rescan),
                None => self.storage = Some(cx.new(StorageView::new)),
            },
            Page::Downloads => {
                self.downloads.get_or_insert_with(|| cx.new(DownloadsView::new));
            }
            // Where psport doesn't run the page says so, and nothing PS is loaded behind it.
            Page::Ps if !Caps::get(cx).is_offered(Feature::PsSection) => {}
            Page::Ps => {
                self.ps.get_or_insert_with(|| cx.new(PsView::new));
                let session = AppState::get(cx).session.clone();
                session.update(cx, |session, cx| {
                    session.ps_home = session.ps_home.wrapping_add(1);
                    cx.notify();
                });
            }
            Page::Settings => {
                if self.settings.is_none() {
                    self.settings = Some(cx.new(|cx| SettingsView::new(window, cx)));
                }
            }
            Page::External => {
                self.external.get_or_insert_with(|| cx.new(ExternalView::new));
            }
            Page::Raven if !raven_shown(cx) => return,
            Page::Raven => {
                self.raven.get_or_insert_with(|| cx.new(RavenView::new));
                Raven::get(cx).update(cx, Raven::reload);
            }
        }
        self.page = page;
        cx.notify();
    }

    /// Escape, or B on a pad mapped to keys: a game's page or the mods list goes back to the
    /// shelves (and a PS game's page to the PS covers), any other section back to Biblioteca.
    pub fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == Page::Ps
            && let Some(ps) = self.ps.clone()
            && ps.update(cx, |ps, cx| ps.back(window, cx))
        {
            return;
        }
        self.show(Page::Library, window, cx);
    }

    /// Registers every program among `paths` as an external game of the
    /// active profile, and offers the first PS dump folder among them to the
    /// PS section. Each file is read, never run.
    fn drop_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.drop_hover = false;
        let Some(profile_id) = AppState::get(cx).session.read(cx).active_profile.clone() else {
            self.drop_notice = Some(DropNotice::no_profile());
            cx.notify();
            return;
        };
        if self.page == Page::Raven {
            tracing::info!(profile_id, count = paths.len(), "files dropped on the Raven section");
            Raven::get(cx).update(cx, |raven, cx| raven.add(paths, cx));
            cx.notify();
            return;
        }
        tracing::info!(profile_id, count = paths.len(), "files dropped on the window");
        let ps_offered = Caps::get(cx).is_offered(Feature::PsSection);
        // Detached rather than kept: a second drop must not cancel the
        // first one's notice while its games are already being written.
        cx.spawn(async move |this, cx| {
            let profile = profile_id.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let (mut dumps, mut programs) = (Vec::new(), Vec::with_capacity(paths.len()));
                for path in paths {
                    // Checked here, once: what the PS section is handed has
                    // already passed as a dump.
                    match ps_offered.then(|| decanter_ps::library::inspect(&path)) {
                        Some(Ok(game)) => dumps.push((path, game)),
                        Some(Err(_)) | None => programs.push(path),
                    }
                }
                let mut outcome = if programs.is_empty() {
                    crate::external::dropped::Outcome::default()
                } else {
                    crate::external::dropped::register(&profile, &programs)
                };
                let mut dumps = dumps.into_iter();
                let first = dumps.next();
                outcome
                    .refused
                    .extend(dumps.map(|(path, _)| crate::external::dropped::Refused {
                        file: path.file_name().map_or_else(
                            || path.display().to_string(),
                            |name| name.to_string_lossy().into_owned(),
                        ),
                        reason: Text::new("external.drop.refused.one_dump"),
                    }));
                (first, outcome)
            })
            .await;
            let (dump, outcome) = match outcome {
                Ok(outcome) => outcome,
                Err(err) => {
                    tracing::error!(%err, "registering dropped files did not finish");
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| {
                let shown = outcome
                    .added
                    .first()
                    .or_else(|| outcome.existing.first())
                    .map(|game| game.id.clone());
                if !outcome.added.is_empty() {
                    this.reload_external(cx);
                }
                if let Some(id) = shown {
                    // Straight to the page rather than through `navigate`,
                    // whose "back to the shelves" would clear the selection.
                    this.page = Page::Library;
                    this.library.update(cx, |library, cx| library.select(id, cx));
                }
                if let Some((path, game)) = dump {
                    tracing::info!(path = %path.display(), title_id = game.title_id, "PS dump dropped on the window");
                    this.ps.get_or_insert_with(|| cx.new(PsView::new));
                    this.page = Page::Ps;
                    Ps::get(cx).update(cx, |ps, cx| ps.offer_dump(path, Some(game), cx));
                }
                let outcome_empty =
                    outcome.added.is_empty() && outcome.existing.is_empty() && outcome.refused.is_empty();
                if !outcome_empty {
                    this.drop_notice = Some(DropNotice {
                        profile_id: Some(profile_id),
                        outcome,
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reload_external(&self, cx: &mut Context<Self>) {
        AppState::get(cx)
            .library
            .clone()
            .update(cx, |library, cx| library.refresh_external(cx));
        if let Some(external) = &self.external {
            external.update(cx, ExternalView::reload);
        }
    }

    /// Removes what the notice's drop added, off the UI thread: a prefix
    /// can be large once the game ran.
    fn undo_drop(&mut self, cx: &mut Context<Self>) {
        let Some(notice) = self.drop_notice.take() else {
            return;
        };
        let (Some(profile_id), ids) = (notice.profile_id.clone(), notice.added()) else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            if let Err(err) =
                tokio::task::spawn_blocking(move || crate::external::dropped::undo(&profile_id, &ids)).await
            {
                tracing::error!(%err, "undoing dropped games did not finish");
            }
            let _ = this.update(cx, |this, cx| this.reload_external(cx));
        })
        .detach();
    }

    fn edit_dropped(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self
            .drop_notice
            .take()
            .and_then(|notice| notice.editable().map(str::to_owned))
        else {
            return;
        };
        super::external::open(Some(id), cx);
        cx.notify();
    }

    fn switch_profile(&mut self, chosen: &str, cx: &mut Context<Self>) {
        if chosen == UNAVAILABLE_OPTION {
            return;
        }
        self.switch_error = None;
        if let Some(root) = self
            .library_of(chosen)
            .filter(|root| decanter_core::bootstrap::active_root().as_deref() != Some(*root))
        {
            // While games run or install, the switcher's own labels already say why.
            let is_busy = busy(cx);
            let refused = switch_library(root, chosen, cx).err();
            if refused.is_none() {
                crate::writability::check(cx);
            }
            self.switch_error = refused.filter(|_| !is_busy);
            cx.notify();
            return;
        }
        match crate::core::db().and_then(|db| db.set_active_profile(chosen).map_err(crate::core::StoreError::Query)) {
            Ok(()) => {
                tracing::info!(profile_id = chosen, "active profile switched");
                decanter_core::bootstrap::remember_profile(chosen);
                let session = AppState::get(cx).session.clone();
                let chosen = chosen.to_owned();
                session.update(cx, |session, cx| {
                    session.active_profile = Some(chosen);
                    cx.notify();
                });
                crate::writability::check(cx);
            }
            Err(err) => tracing::warn!(profile_id = chosen, error = %err, "failed to switch active profile"),
        }
    }

    fn nav_link(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        page: Page,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let active = self.page == page;
        crate::widgets::nav::tab_stop(div().id(id))
            .flex()
            .items_center()
            .gap(px(6.))
            .px_3()
            .py(px(6.))
            .rounded(px(theme::RADIUS_SM))
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .cursor_pointer()
            .when(active, |link| {
                link.text_color(rgb(theme::TEXT_BRIGHT)).bg(rgb(theme::BG_PANEL))
            })
            .when(!active, |link| {
                link.text_color(rgb(theme::TEXT_MUTED))
                    .hover(|link| link.text_color(rgb(theme::TEXT_PRIMARY)).bg(rgb(theme::BG_PANEL_2)))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.navigate(page, window, cx)))
            .child(label.into())
    }

    fn profile_switcher(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let active = AppState::get(cx).session.read(cx).active_profile.clone();
        let active_root = decanter_core::bootstrap::active_root();
        let busy = busy(cx);
        // The active profile's initial, so which account is in play reads
        // at a glance instead of only from the select's current text.
        let initial = active
            .as_deref()
            .and_then(|id| {
                self.profiles
                    .iter()
                    .flat_map(|(_, profiles)| profiles.iter().flatten())
                    .find(|profile| profile.id == id)
            })
            .and_then(|profile| profile.name.chars().next())
            .map_or_else(|| "?".to_owned(), |first| first.to_uppercase().to_string());
        let options = self.profiles.iter().flat_map(|(root, profiles)| {
            let elsewhere = active_root.as_ref() != Some(root);
            let unavailable = profiles.is_none().then(|| {
                (
                    SharedString::from(UNAVAILABLE_OPTION),
                    SharedString::from(t!("chrome.profiles.unavailable", path = root.display())),
                )
            });
            profiles
                .iter()
                .flatten()
                .map(move |profile| {
                    let label = if elsewhere && busy {
                        t!("chrome.profiles.busy", name = profile.name, path = root.display()).into_owned()
                    } else if elsewhere {
                        t!("chrome.profiles.elsewhere", name = profile.name, path = root.display()).into_owned()
                    } else {
                        profile.name.clone()
                    };
                    (SharedString::from(profile.id.clone()), SharedString::from(label))
                })
                .chain(unavailable)
        });
        let entity = cx.entity();
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .size(px(24.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(theme::RADIUS_SM))
                    .bg(gpui::linear_gradient(
                        135.,
                        gpui::linear_color_stop(rgb(theme::ACCENT_BLUE_DIM), 0.),
                        gpui::linear_color_stop(rgb(theme::BG_PANEL_LIGHT), 1.),
                    ))
                    .text_size(px(12.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child(initial),
            )
            .child(
                Select::new("profile-switcher", options, active.unwrap_or_default())
                    .style(SelectStyle::Compact)
                    .on_change(move |chosen, _, cx| {
                        entity.update(cx, |this, cx| this.switch_profile(chosen, cx));
                    }),
            )
    }

    fn download_bar(cx: &App) -> Option<impl IntoElement + use<>> {
        let state = AppState::get(cx);
        let installing = &state.background.read(cx).installing;
        // Only live entries: a failure already has its own resolution step
        // (Descartar) in the detail pane and Descargas.
        let mut active: Vec<_> = installing
            .iter()
            .filter(|(_, download)| download.status.is_live())
            .collect();
        if active.is_empty() {
            return None;
        }
        active.sort_by(|a, b| (&a.1.title, a.0).cmp(&(&b.1.title, b.0)));
        let items = active.into_iter().map(|(key, download)| {
            let label = div()
                .text_color(rgb(theme::TEXT_PRIMARY))
                .font_weight(FontWeight::SEMIBOLD)
                .whitespace_nowrap()
                .child(t!("chrome.downbar.downloading", title = download.title));
            let item = div().flex().flex_none().items_center().gap_2().child(label);
            let status = &download.status;
            match status {
                InstallStatus::Installing { bytes_per_second, .. } => {
                    let fraction = status.fraction();
                    item.child(div().w(px(110.)).child(progress_bar(
                        SharedString::from(format!("dl-{}", key.id())),
                        Some(fraction.unwrap_or(1.)),
                        4.,
                    )))
                    .child(match fraction {
                        Some(fraction) => format!(
                            "{}% · {}",
                            (fraction * 100.0) as u32,
                            crate::format::rate(*bytes_per_second)
                        ),
                        None => crate::format::rate(*bytes_per_second),
                    })
                }
                InstallStatus::Cancelling { .. } => item.child(t!("downloads.cancelling")),
                InstallStatus::Queued
                | InstallStatus::Paused { .. }
                | InstallStatus::Elsewhere { .. }
                | InstallStatus::Failed(_) => item.child(t!("common.queued")),
            }
        });
        Some(
            div()
                .id("downbar")
                .flex()
                .flex_none()
                .items_center()
                .gap(px(18.))
                .px_4()
                .py(px(6.))
                .text_size(px(11.))
                .text_color(rgb(theme::TEXT_MUTED))
                .bg(rgb(theme::BG_PANEL_2))
                .border_t_1()
                .border_color(rgb(theme::LINE))
                .overflow_x_scroll()
                .children(items),
        )
    }

    fn page_body(&self, cx: &App) -> AnyElement {
        // Cached: a page re-renders when it notifies, not every time a
        // hover or a tick elsewhere in the window redraws the shell.
        let page = || StyleRefinement::default().size_full();
        match self.page {
            Page::Library => self.library.clone().cached(page()).into_any_element(),
            Page::Storage => self.storage.clone().map_or_else(
                || div().into_any_element(),
                |view| view.cached(page()).into_any_element(),
            ),
            Page::Downloads => self.downloads.clone().map_or_else(
                || div().into_any_element(),
                |view| view.cached(page()).into_any_element(),
            ),
            Page::Ps => self.ps.clone().map_or_else(
                || super::ps::unsupported(cx),
                |view| view.cached(page()).into_any_element(),
            ),
            Page::Settings => self.settings.clone().map_or_else(
                || div().into_any_element(),
                |view| view.cached(page()).into_any_element(),
            ),
            Page::External => self.external.clone().map_or_else(
                || div().into_any_element(),
                |view| view.cached(page()).into_any_element(),
            ),
            Page::Raven => self.raven.clone().map_or_else(
                || div().into_any_element(),
                |view| view.cached(page()).into_any_element(),
            ),
        }
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // With a single profile there is nothing to switch to, so the bar
        // carries no profile at all until a second one is added in Ajustes.
        let several_profiles = self
            .profiles
            .iter()
            .flat_map(|(_, profiles)| profiles.iter().flatten())
            .nth(1)
            .is_some();
        let installing = AppState::get(cx).background.read(cx).installing.len();
        let ps_link = self.nav_link("nav-ps", "PS", Page::Ps, cx);
        // Every system shows the section, marked while it is being tested there.
        let ps_link = Caps::get(cx).mark_within(Feature::PsSection, ps_link);
        let raven_link = raven_shown(cx).then(|| {
            let link = self.nav_link("nav-raven", "Raven", Page::Raven, cx);
            Caps::get(cx).mark_within(Feature::Raven, link)
        });
        let downloads_link = self
            .nav_link("nav-downloads", t!("chrome.nav.downloads"), Page::Downloads, cx)
            .when(installing > 0, |link| {
                link.child(
                    theme::mono()
                        .flex_none()
                        .px(px(5.))
                        .rounded(px(8.))
                        .bg(rgb(theme::ACCENT_BLUE))
                        .text_color(rgb(theme::TEXT_ON_BLUE))
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(installing.to_string()),
                )
            });
        let topbar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_6()
            .h(px(52.))
            .px(px(18.))
            .bg(rgb(theme::BG_PANEL_3))
            .border_b_1()
            .border_color(rgb(theme::LINE))
            .child(chrome::logo("DECANTER"))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap_1()
                    .child(self.nav_link("nav-library", t!("chrome.nav.library"), Page::Library, cx))
                    .child(ps_link)
                    .children(raven_link)
                    .child(downloads_link),
            )
            // Empty on purpose: the window's only plain move surface, never
            // covered by a link, the profile switcher or the window buttons.
            .child(chrome::drag_handle(div().flex_1().h_full()))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .pr_4()
                            .border_r_1()
                            .border_color(rgb(theme::LINE))
                            .child(self.nav_link("nav-storage", t!("chrome.nav.storage"), Page::Storage, cx))
                            .child(self.nav_link("nav-settings", t!("settings.title"), Page::Settings, cx)),
                    )
                    .when(several_profiles, |bar| bar.child(self.profile_switcher(cx)))
                    .child(chrome::window_controls(Rc::clone(&self.on_close))),
            );

        let body = self.page_body(cx);
        let entity = cx.entity();
        let notice = self.drop_notice.as_ref().map(|notice| {
            let (edit, undo, close) = (entity.clone(), entity.clone(), entity);
            dropped::render(
                notice,
                move |cx| edit.update(cx, Shell::edit_dropped),
                move |cx| undo.update(cx, Shell::undo_drop),
                move |cx| {
                    close.update(cx, |this, cx| {
                        this.drop_notice = None;
                        cx.notify();
                    });
                },
                cx,
            )
        });

        div()
            .id("shell")
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .on_drag_move::<ExternalPaths>(cx.listener(|this, _, _, cx| {
                cx.set_global(dropped::DropZone::Library);
                if !this.drop_hover {
                    this.drop_hover = true;
                    cx.notify();
                }
            }))
            .on_file_drop_exit(cx.listener(|this, _, _, cx| {
                this.drop_hover = false;
                cx.notify();
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.drop_files(paths.paths().to_vec(), cx);
            }))
            .child(topbar)
            .children(self.switch_error.as_ref().map(|err| {
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .px(px(18.))
                    .py_2()
                    .child(theme::error(err).flex_1().min_w_0())
                    .child(
                        button(
                            "switch-error-close",
                            ButtonKind::Icon,
                            t!("chrome.update_notice.close"),
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.switch_error = None;
                            cx.notify();
                        })),
                    )
            }))
            .child(div().flex_1().min_h_0().overflow_hidden().child(body))
            .children(Self::download_bar(cx))
            .children(notice)
            // Hidden while a drop's notice is up, since that one answers what the user just did.
            .children(self.drop_notice.is_none().then(|| update_notice::render(cx)).flatten())
            // Not dismissed by a click beside it, so a stray tap does not lose what was typed.
            .children(
                self.passphrase
                    .clone()
                    .map(|prompt| menu::modal(prompt, window, Rc::new(|_, _| {}))),
            )
            // Also gated on the drag itself: one dropped where the shell's
            // handler doesn't see it (on a popup) ends without resetting the
            // flag.
            .when(self.drop_hover && cx.has_active_drag(), |shell| {
                shell.child(dropped::highlight(if self.page == Page::Raven {
                    t!("raven.programs.drop_hover")
                } else if dropped::DropZone::current(cx) == dropped::DropZone::Mods {
                    t!("mods.drop.hint")
                } else {
                    t!("external.drop.hint")
                }))
            })
            .children(chrome::resize_edges())
    }
}

/// The Raven section is offered here and the player switched it on in Ajustes.
fn raven_shown(cx: &App) -> bool {
    AppState::get(cx).session.read(cx).raven && Caps::get(cx).is_offered(Feature::Raven)
}

/// A game started from the active library writes its playtime and
/// achievements to the active database when it exits, and an install its
/// records when it ends: switching library first sends them to another one.
pub(crate) fn busy(cx: &App) -> bool {
    let background = AppState::get(cx).background.read(cx);
    background.is_any_running() || background.installing.values().any(|download| download.status.is_live())
}

/// Makes `profile_id`, which lives in the library at `root`, active along
/// with that library.
///
/// # Errors
/// Refused while [`busy`], and fails when either library's records can't be
/// written; the message is ready to show.
pub(crate) fn switch_library(root: &Path, profile_id: &str, cx: &mut App) -> Result<(), Text> {
    if busy(cx) {
        tracing::info!(profile_id, "not switching library while a game runs or installs");
        return Err(Text::new("settings.account.library.busy"));
    }
    crate::achv_try!(
        crate::core::switch_library(root, profile_id)
            .inspect_err(|err| tracing::warn!(profile_id, error = %err, "failed to switch library"))
    );
    tracing::info!(profile_id, root = %root.display(), "switched to a profile in another library");
    let session = AppState::get(cx).session.clone();
    session.update(cx, |session, cx| {
        session.reload();
        cx.notify();
    });
    Ok(())
}
