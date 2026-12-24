//! The right-hand pane: hero art with stat pills (achievements, completion,
//! playtime — Steam's playtime pill, adapted, but self-tracked: nothing
//! upstream has a notion of a play session), a favorite toggle, a real
//! Play/Stop action wired to whichever prefix this game was installed
//! into, and its tabs — Resumen (catalog metadata already on `Game` but
//! never shown before), Logros, Mods and Registro.

mod achievements;
mod action_bar;
mod epic_dlc;
mod hero;
mod import;
mod mods;
mod summary;

use std::collections::BTreeSet;

use decanter_core::{Game, InstallState, InstalledGame, Playtime, Storefront};
use decanter_gog::LibraryEntry;
use gpui::{Context, Div, Entity, FocusHandle, Pixels, Window, div, prelude::*, px, rgb};
use rust_i18n::t;

use super::install_dialog::{InstallDialog, InstallHost};
use super::{LibraryModel, actions, data};
use crate::state::{AppState, Background, Download, DownloadKey};
use crate::theme;
use crate::views::ps::log::LogView;
use crate::widgets::reveal::reveal;
use crate::widgets::tabs;
use crate::widgets::{ButtonKind, button};
use hero::hero;
use mods::ModsTab;
use summary::summary_tab;

#[derive(Clone, Copy, PartialEq, Default)]
enum DetailTab {
    #[default]
    Summary,
    Achievements,
    Mods,
    Log,
}

/// The sqlite and manifest reads behind the pane, cached because `render`
/// runs on every image arrival and install progress tick. Each part is
/// re-read only when the counter or field it depends on moves.
struct Loaded {
    product_id: String,
    account_id: String,
    profile_id: Option<String>,
    organisation: u32,
    playtime_generation: u32,
    install_state: Option<InstallState>,
    is_favorite: bool,
    playtime: Playtime,
    /// Names of the profile's collections this game sits on.
    collections: Vec<String>,
    launch: Option<InstalledGame>,
    /// The Epic catalog said the game needs the online session, which its offline launch lacks.
    needs_epic_online: bool,
    /// The DLC recorded on the installed Epic game.
    epic_dlcs: BTreeSet<String>,
    /// The account switched the game's mods off, which the Mods tab's label says until the tab
    /// itself is open and knows.
    mods_off: bool,
}

impl Loaded {
    fn load(game: &Game, profile_id: Option<&str>, background: &Background) -> Self {
        let launch = launch_target(game);
        Self {
            product_id: game.id.clone(),
            account_id: game.account_id.clone(),
            profile_id: profile_id.map(str::to_owned),
            organisation: background.organisation,
            playtime_generation: background.playtime_generation,
            install_state: game.install_state.clone(),
            is_favorite: is_favorite(profile_id, &game.id),
            playtime: data::load_playtime(&game.account_id, game.storefront, &game.id),
            collections: member_of(profile_id, &game.id),
            mods_off: mods_switched_off(game, launch.as_ref()),
            launch,
            needs_epic_online: needs_epic_online(game),
            epic_dlcs: epic_dlc::installed_dlcs(game),
        }
    }

    fn is_for(&self, game: &Game) -> bool {
        (self.product_id.as_str(), self.account_id.as_str()) == (game.id.as_str(), game.account_id.as_str())
    }

    /// Says whether the install changed, which the mods tab has to read again.
    fn refresh(&mut self, game: &Game, profile_id: Option<&str>, background: &Background) -> bool {
        if self.organisation != background.organisation || self.profile_id.as_deref() != profile_id {
            self.organisation = background.organisation;
            self.profile_id = profile_id.map(str::to_owned);
            self.is_favorite = is_favorite(profile_id, &game.id);
            self.collections = member_of(profile_id, &game.id);
        }
        if self.playtime_generation != background.playtime_generation {
            self.playtime_generation = background.playtime_generation;
            self.playtime = data::load_playtime(&game.account_id, game.storefront, &game.id);
        }
        if self.install_state == game.install_state {
            return false;
        }
        self.install_state.clone_from(&game.install_state);
        self.launch = launch_target(game);
        self.needs_epic_online = needs_epic_online(game);
        self.epic_dlcs = epic_dlc::installed_dlcs(game);
        self.mods_off = mods_switched_off(game, self.launch.as_ref());
        true
    }
}

fn is_favorite(profile_id: Option<&str>, product_id: &str) -> bool {
    profile_id.is_some_and(|profile_id| data::favorite_ids_in_profile(profile_id).contains(product_id))
}

fn needs_epic_online(game: &Game) -> bool {
    game.storefront == Storefront::EpicGames
        && crate::views::library::epic_install::needs_online(&game.account_id, &game.id)
}

/// The stores whose installs `crate::mods::for_game` gives a mods folder.
const fn has_mods(game: &Game) -> bool {
    matches!(
        game.storefront,
        Storefront::Gog | Storefront::AmazonGames | Storefront::EpicGames | Storefront::Steam
    )
}

fn mods_switched_off(game: &Game, launch: Option<&InstalledGame>) -> bool {
    has_mods(game) && launch.is_some_and(crate::mods::is_switched_off)
}

fn launch_target(game: &Game) -> Option<InstalledGame> {
    let installed = game.install_state.as_ref().is_some_and(|state| state.installed);
    if installed {
        actions::resolve_launch_target(&game.account_id, game)
    } else {
        None
    }
}

/// Collections are scoped to the profile, unlike everything else here
/// (favorites, playtime, install, launch), which uses `game.account_id`,
/// the specific account this copy of the game belongs to.
fn member_of(profile_id: Option<&str>, product_id: &str) -> Vec<String> {
    let Some(profile_id) = profile_id else {
        return Vec::new();
    };
    let collections = data::load_collections(profile_id);
    collections
        .list
        .iter()
        .filter(|collection| collections.contains(&collection.id, product_id))
        .map(|collection| collection.name.clone())
        .collect()
}

/// What the action bar shows, read from the library and background state
/// once per render.
struct BarState {
    launch: Option<InstalledGame>,
    running: bool,
    /// A Steam entry Steam was asked to start, whose game hasn't shown up.
    starting: bool,
    /// Not on `Game`: it's a fact about the product, and it lives on the
    /// library entry alongside `kind` and `parent_id`.
    installable: bool,
    download: Option<(DownloadKey, Download)>,
    /// That download's Cancelar is waiting for the user's confirmation.
    confirming_cancel: bool,
    dlcs: Vec<(String, String)>,
    needs_epic_online: bool,
}

#[derive(Default)]
struct Uninstall {
    confirming: bool,
    busy: bool,
    error: Option<crate::i18n::Text>,
    /// What the uninstall removes of the game's mods, read once the confirmation opens.
    mods: Option<crate::mods::UninstallMods>,
    /// The confirmation's *also remove the mods* box, off by default.
    remove_mods: bool,
}

/// UI state that belongs to one game and starts over when the selection
/// moves to another, the way the webview's per-game components did.
#[derive(Default)]
struct Local {
    tab: DetailTab,
    uninstall: Uninstall,
    import: import::Import,
    epic_dlc: epic_dlc::DlcActions,
    dialog: Option<InstallDialog>,
    /// Follows the game's latest run, which a new one replaces.
    log: Option<Entity<LogView>>,
    /// Made when the tab is first opened and kept while the game stays selected, so an import
    /// or a browser survives a look at another tab.
    mods: Option<Entity<ModsTab>>,
    took_focus: bool,
}

pub struct DetailView {
    model: Entity<LibraryModel>,
    loaded: Option<Loaded>,
    local: Local,
    /// Width the achievement grid last laid out at, so the column count
    /// can follow `auto-fill`; zero until the first measurement lands.
    grid_width: Pixels,
    /// Jugar, Detener or Instalar, whichever the bar leads with.
    primary: FocusHandle,
}

impl InstallHost for DetailView {
    fn install_dialog_mut(&mut self) -> &mut Option<InstallDialog> {
        &mut self.local.dialog
    }
}

impl DetailView {
    pub fn new(model: Entity<LibraryModel>, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::get(cx).clone();
        cx.observe(&model, |_, _, cx| cx.notify()).detach();
        cx.observe(&state.library, |_, _, cx| cx.notify()).detach();
        cx.observe(&state.background, |_, _, cx| cx.notify()).detach();
        cx.observe(&state.moves, |_, _, cx| cx.notify()).detach();
        cx.observe(&state.session, |_, _, cx| cx.notify()).detach();
        Self {
            model,
            loaded: None,
            local: Local::default(),
            grid_width: px(0.),
            primary: cx.focus_handle().tab_stop(true),
        }
    }

    /// Says whether the same game's install changed.
    fn sync(&mut self, game: &Game, profile_id: Option<&str>, background: &Background) -> bool {
        match &mut self.loaded {
            Some(loaded) if loaded.is_for(game) => loaded.refresh(game, profile_id, background),
            _ => {
                self.loaded = Some(Loaded::load(game, profile_id, background));
                self.local = Local::default();
                false
            }
        }
    }

    /// The tab follows the install: an update or a repair reads the mods again, and an
    /// uninstall drops the tab with whatever it still had running.
    fn sync_mods(&mut self, game: &Game, is_shown: bool, install_changed: bool, cx: &mut Context<Self>) {
        if !is_shown {
            self.local.mods = None;
            return;
        }
        match &self.local.mods {
            Some(tab) => {
                if install_changed {
                    tab.update(cx, |tab, cx| tab.reload(cx));
                }
            }
            None => {
                if self.local.tab == DetailTab::Mods {
                    let tab = cx.new(|cx| ModsTab::new(game, cx));
                    // Observed so that the tab's label follows the switch.
                    cx.observe(&tab, |_, _, cx| cx.notify()).detach();
                    self.local.mods = Some(tab);
                }
            }
        }
    }

    fn sync_log(&mut self, game: &Game, cx: &mut Context<Self>) {
        let run = AppState::get(cx).background.read(cx).runs.get(&game.id).cloned();
        match (run, &self.local.log) {
            (Some(job), Some(log)) if log.read(cx).job() == &job => {}
            (Some(job), _) => self.local.log = Some(cx.new(|cx| LogView::new(job, cx))),
            (None, _) => self.local.log = None,
        }
    }

    /// JUGAR shows the run as it starts, the way the PS section does.
    pub(super) fn show_log(&mut self, cx: &mut Context<Self>) {
        self.local.tab = DetailTab::Log;
        cx.notify();
    }
}

impl Render for DetailView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = AppState::get(cx).clone();
        let Some(selected) = self.model.read(cx).selected.clone() else {
            return div().into_any_element();
        };
        let games = &state.library.read(cx).games;
        let Some(entry) = games.iter().find(|entry| entry.game.id == selected) else {
            return div().into_any_element();
        };
        let game = entry.game.clone();
        let installable = entry.installable;
        let is_mod = entry.is_mod;
        let achievement_source = data::achievement_source(entry);
        let dlcs: Vec<(String, String)> = dlcs_of(games, &game.account_id, &game.id).collect();
        let epic_dlcs: Vec<epic_dlc::Dlc> = if game.storefront == Storefront::EpicGames {
            games
                .iter()
                .filter(|entry| is_dlc_of(entry, &game.account_id, &game.id))
                .map(|entry| epic_dlc::Dlc {
                    id: entry.game.id.clone(),
                    title: entry.game.title.clone(),
                    is_installable: entry.installable,
                })
                .collect()
        } else {
            Vec::new()
        };
        let profile_id = state.session.read(cx).active_profile.clone();
        let background = state.background.read(cx);
        let install_changed = self.sync(&game, profile_id.as_deref(), background);
        let background = state.background.read(cx);
        let running = background.running.contains(&game.id);
        let starting = background.starting.contains(&game.id);
        let download = background
            .installing
            .iter()
            .find(|(key, _)| key.is(&game.account_id, &game.id))
            .map(|(key, download)| (key.clone(), download.clone()));
        let confirming_cancel = download
            .as_ref()
            .is_some_and(|(key, _)| background.cancel_confirm.as_ref() == Some(key));
        let has_differing_saves = background
            .differing_saves
            .iter()
            .any(|key| key.is(&game.account_id, &game.id));
        let is_installed = game.install_state.as_ref().is_some_and(|install| install.installed);
        let mods_shown = is_installed && has_mods(&game);
        self.sync_log(&game, cx);
        self.sync_mods(&game, mods_shown, install_changed, cx);

        let (achievements, poll_status) = {
            let model = self.model.read(cx);
            (model.achievements.clone(), model.poll_status.clone())
        };
        let (unlocked, total) = match &achievements {
            Some(Ok(list)) => (list.iter().filter(|a| a.cached.unlocked).count(), list.len()),
            _ => (0, 0),
        };

        let Some(loaded) = &self.loaded else {
            return div().into_any_element();
        };
        let is_fav = loaded.is_favorite;
        let playtime = loaded.playtime;
        let collections = loaded.collections.clone();
        let launch = loaded.launch.clone();
        let needs_epic_online = loaded.needs_epic_online;

        let hero = hero(
            &game,
            loaded.profile_id.clone(),
            (unlocked, total),
            playtime,
            is_fav,
            is_mod,
            cx,
        );
        let bar = BarState {
            launch,
            running,
            starting,
            installable,
            download,
            confirming_cancel,
            dlcs,
            needs_epic_online,
        };
        let action_bar = self.action_bar(&game, bar, window, cx);
        let epic_dlc_list = self.epic_dlc_list(&game, epic_dlcs, cx);
        if !self.local.took_focus && self.model.read(cx).opened_from.is_some() {
            self.local.took_focus = true;
            window.focus(&self.primary, cx);
        }

        let hidden = (achievement_source.is_none() && self.local.tab == DetailTab::Achievements)
            || (!mods_shown && self.local.tab == DetailTab::Mods)
            || (!is_installed && self.local.tab == DetailTab::Log);
        let active = if hidden { DetailTab::Summary } else { self.local.tab };
        let mut detail_tabs = vec![(DetailTab::Summary, t!("library.detail.tabs.summary"))];
        if achievement_source.is_some() {
            detail_tabs.push((DetailTab::Achievements, t!("library.detail.tabs.achievements")));
        }
        if mods_shown {
            let is_off = self
                .local
                .mods
                .as_ref()
                .and_then(|tab| tab.read(cx).is_switched_off())
                .unwrap_or(loaded.mods_off);
            let label = if is_off {
                t!("mods.toggles.tab_off", tab = t!("library.detail.tabs.mods"))
                    .into_owned()
                    .into()
            } else {
                t!("library.detail.tabs.mods")
            };
            detail_tabs.push((DetailTab::Mods, label));
        }
        if is_installed {
            detail_tabs.push((DetailTab::Log, t!("library.detail.tabs.log")));
        }
        let saves_line = (has_differing_saves && mods_shown && active != DetailTab::Mods).then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_3()
                .mx(px(32.))
                .mt(px(16.))
                .child(theme::error(t!("mods.saves.attention")).flex_1().min_w_0())
                .child(
                    button("saves-choose", ButtonKind::Secondary, t!("mods.saves.open"), false).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.local.tab = DetailTab::Mods;
                            cx.notify();
                        },
                    )),
                )
        });
        let tab_row = tabs("detail-tabs", &detail_tabs, active, {
            let this = cx.entity().downgrade();
            move |tab, _, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.local.tab = tab;
                    cx.notify();
                });
            }
        });
        let body = match active {
            DetailTab::Summary => summary_tab(&game, playtime).into_any_element(),
            DetailTab::Achievements => {
                self.achievements_tab(achievements.as_ref(), &poll_status, achievement_source, cx)
            }
            DetailTab::Mods => {
                let pane = div().mt(px(20.)).mx(px(32.)).pb(px(32.));
                match &self.local.mods {
                    Some(view) => pane.child(view.clone()).into_any_element(),
                    None => pane.into_any_element(),
                }
            }
            DetailTab::Log => {
                let log = div().mt(px(20.)).mx(px(32.));
                match &self.local.log {
                    Some(view) => log.h(px(460.)).child(view.clone()).into_any_element(),
                    None => log.child(theme::muted(t!("library.detail.no_runs"))).into_any_element(),
                }
            }
        };

        div()
            .flex()
            .flex_col()
            .child(reveal(hero.id("detail-hero")))
            .child(reveal(action_bar.id("detail-actions")))
            .children(epic_dlc_list)
            .children(collection_chips(collections))
            .children(saves_line)
            .child(reveal(
                div().id("detail-tabs-row").mx(px(32.)).mt(px(24.)).child(tab_row),
            ))
            .child(body)
            .into_any_element()
    }
}

/// Another account's DLC is left out, since `account_id` can't download what it doesn't own.
fn is_dlc_of(entry: &LibraryEntry, account_id: &str, product_id: &str) -> bool {
    entry.parent_id.as_deref() == Some(product_id) && entry.game.account_id == account_id
}

/// Every DLC of `product_id` that `account_id` owns, as `(product id, title)`. All of them ride
/// along with the game, the way Steam installs them.
pub(super) fn dlcs_of<'games>(
    games: &'games [LibraryEntry],
    account_id: &'games str,
    product_id: &'games str,
) -> impl Iterator<Item = (String, String)> + 'games {
    games
        .iter()
        .filter(move |entry| is_dlc_of(entry, account_id, product_id))
        .map(|entry| (entry.game.id.clone(), entry.game.title.clone()))
}

/// Which shelves this game sits on. Read-only here — membership is edited
/// from the right-click menu in the list, where you can see the shelf you
/// are putting it on.
fn collection_chips(names: Vec<String>) -> Option<Div> {
    // Favourite isn't a shelf: the star on the hero says it, and a chip
    // here would only repeat it. An empty row renders nothing.
    if names.is_empty() {
        return None;
    }
    Some(
        div()
            .flex()
            .flex_wrap()
            .gap(px(6.))
            .pb_4()
            .children(names.into_iter().map(|name| {
                div()
                    .bg(rgb(theme::BG_PANEL))
                    .border_1()
                    .border_color(rgb(theme::LINE))
                    .text_color(rgb(theme::TEXT_MUTED))
                    .rounded_full()
                    .px(px(9.))
                    .py(px(3.))
                    .text_size(px(11.))
                    .child(name)
            })),
    )
}
