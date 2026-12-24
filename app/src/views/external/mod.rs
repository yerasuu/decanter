//! "Juegos externos": the page behind Biblioteca's "+ Agregar un juego",
//! laid out like Ajustes — tabs for adding (or editing) one, the profile's
//! list of them, and where the art search gets its SteamGridDB key. Off the
//! topbar's nav, the same as Ajustes: reached from the sidebar's button or
//! a game's right-click "Editar".

mod form;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use decanter_core::InstalledGame;
use decanter_core::capabilities::Feature;
use gpui::Task;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, ObjectFit, Subscription, Window, div, img, prelude::*, px, rgb,
};
use rust_i18n::t;

use crate::capabilities::Caps;
use crate::external::art;
use crate::external::launchers::Detected;
use crate::external::steam::SteamGame;
use crate::external::unmanaged::{self, Unmanaged};
use crate::i18n::Text;
use crate::state::AppState;
use crate::theme;
use crate::widgets::{ButtonKind, TextInput, button, tooltip};
use form::{FormEvent, GameForm};

/// Asks the shell to show this page, on a fresh form or on `editing`'s id.
pub fn open(editing: Option<String>, cx: &mut App) {
    let session = AppState::get(cx).session.clone();
    session.update(cx, |session, cx| {
        session.external_request = session.external_request.wrapping_add(1);
        session.external_edit = editing;
        cx.notify();
    });
}

/// Asks the shell to show this page on its list of games, where what a Storage scan found is.
pub fn open_games(cx: &mut App) {
    let session = AppState::get(cx).session.clone();
    session.update(cx, |session, cx| {
        session.external_games = true;
        cx.notify();
    });
    open(None, cx);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Form,
    Games,
    Sources,
}

pub struct ExternalView {
    tab: Tab,
    profile_id: Option<String>,
    games: Vec<InstalledGame>,
    form: Option<(Entity<GameForm>, Subscription)>,
    /// Games a launcher installed in one of `games`' prefixes that aren't
    /// in the library yet, by the id of the game owning that prefix.
    found: HashMap<String, Vec<Detected>>,
    /// Steam's own games and shortcuts that aren't in the library yet.
    steam: Vec<SteamGame>,
    /// Why the last Steam entry couldn't be added.
    steam_error: Option<Text>,
    /// Why the last game found in a library folder couldn't be dismissed.
    unmanaged_error: Option<Text>,
    _scan: Option<Task<()>>,
    api_key: Entity<TextInput>,
    key_status: Option<Text>,
}

impl ExternalView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        // Nothing can resume a copy from a previous session's form.
        if crate::launch::in_prefixes()
            && let Some(profile_id) = AppState::get(cx).session.read(cx).active_profile.as_deref()
        {
            crate::external::import::abandon_all(profile_id);
        }
        let state = AppState::get(cx).clone();
        // `running` locks a running game's Eliminar.
        cx.observe(&state.background, |_, _, cx| cx.notify()).detach();
        // Filled by the scans Storage runs.
        cx.observe_global::<unmanaged::Proposals>(|_, cx| cx.notify()).detach();
        cx.observe(&state.session, |this, session, cx| {
            let profile = session.read(cx).active_profile.clone();
            if profile != this.profile_id {
                this.start(None, cx);
            }
        })
        .detach();
        let api_key = cx.new(|cx| TextInput::new(Text::new("external.sources.key_placeholder"), cx).masked());
        // A keyring round trip: off the UI thread. The key itself never goes back into the
        // field; the field only says one is saved, and forgetting it is in Ajustes.
        cx.spawn(async move |this, cx| {
            let saved = tokio::task::spawn_blocking(art::api_key).await.ok().flatten().is_some();
            if saved {
                let _ = this.update(cx, |this, cx| {
                    this.key_status
                        .get_or_insert_with(|| Text::new("external.sources.key_saved"));
                    cx.notify();
                });
            }
        })
        .detach();
        let mut this = Self {
            tab: Tab::Form,
            profile_id: None,
            games: Vec::new(),
            form: None,
            found: HashMap::new(),
            steam: Vec::new(),
            steam_error: None,
            unmanaged_error: None,
            _scan: None,
            api_key,
            key_status: None,
        };
        this.start(None, cx);
        this
    }

    /// Swaps in a fresh form for the active profile — empty, or on the
    /// external game `editing` names — and shows it.
    pub fn start(&mut self, editing: Option<String>, cx: &mut Context<Self>) {
        self.profile_id = AppState::get(cx).session.read(cx).active_profile.clone();
        self.games = self
            .profile_id
            .as_deref()
            .map(crate::external::list)
            .unwrap_or_default();
        self.scan(cx);
        let editing = editing.and_then(|id| self.games.iter().find(|game| game.game_id == id).cloned());
        self.form = self
            .profile_id
            .clone()
            .map(|profile_id| Self::watch(cx.new(|cx| GameForm::new(profile_id, editing, cx)), cx));
        self.tab = Tab::Form;
        cx.notify();
    }

    pub(crate) fn show_games(&mut self, cx: &mut Context<Self>) {
        self.tab = Tab::Games;
        cx.notify();
    }

    /// A fresh form for a game a launcher installed in `host_id`'s prefix.
    fn start_hosted(&mut self, host_id: &str, found: Detected, cx: &mut Context<Self>) {
        let (Some(profile_id), Some(host)) = (
            self.profile_id.clone(),
            self.games.iter().find(|game| game.game_id == host_id).cloned(),
        ) else {
            return;
        };
        self.form = Some(Self::watch(
            cx.new(|cx| GameForm::hosted(profile_id, &host, &found, cx)),
            cx,
        ));
        self.tab = Tab::Form;
        cx.notify();
    }

    /// A fresh form for a game found in one of the library folders.
    fn start_unmanaged(&mut self, found: &Unmanaged, cx: &mut Context<Self>) {
        let Some(profile_id) = self.profile_id.clone() else {
            return;
        };
        self.form = Some(Self::watch(cx.new(|cx| GameForm::unmanaged(profile_id, found, cx)), cx));
        self.tab = Tab::Form;
        cx.notify();
    }

    fn dismiss_unmanaged(&mut self, folder: &std::path::Path, cx: &mut Context<Self>) {
        let Some(profile_id) = self.profile_id.as_deref() else {
            return;
        };
        self.unmanaged_error = unmanaged::dismiss(profile_id, folder, cx)
            .err()
            .map(|err| err.localized());
        cx.notify();
    }

    /// A fresh form for a game found in Steam.
    fn start_steam(&mut self, found: &SteamGame, cx: &mut Context<Self>) {
        let Some(profile_id) = self.profile_id.clone() else {
            return;
        };
        self.form = Some(Self::watch(cx.new(|cx| GameForm::steam(profile_id, found, cx)), cx));
        self.tab = Tab::Form;
        cx.notify();
    }

    fn watch(form: Entity<GameForm>, cx: &mut Context<Self>) -> (Entity<GameForm>, Subscription) {
        let subscription = cx.subscribe(&form, |this, _, event, cx| match event {
            FormEvent::Saved => {
                this.reload(cx);
                this.start(None, cx);
                this.tab = Tab::Games;
            }
        });
        (form, subscription)
    }

    /// Looks through each prefix the profile's external games own for games
    /// a launcher there installed, and through Steam for games it has, off
    /// the UI thread: it reads every prefix's registry and Steam's
    /// manifests. Launchers have no prefixes to look through where games
    /// run without one.
    fn scan(&mut self, cx: &mut Context<Self>) {
        let Some(profile_id) = self.profile_id.clone() else {
            self.found.clear();
            self.steam.clear();
            return;
        };
        let added: HashSet<PathBuf> = self.games.iter().filter_map(crate::core::executable_for).collect();
        let entries = crate::external::steam::entries::added(&profile_id);
        let hosts: Vec<(String, PathBuf)> = self
            .games
            .iter()
            .filter(|game| game.prefix_of.is_none() && crate::launch::in_prefixes())
            .filter_map(|game| {
                let prefix = crate::core::prefix_for(&profile_id, &game.game_id)?;
                Some((game.game_id.clone(), prefix.path().to_path_buf()))
            })
            .collect();
        self._scan = Some(cx.spawn(async move |this, cx| {
            let (found, steam) = tokio::task::spawn_blocking(move || {
                let found = hosts
                    .into_iter()
                    .map(|(host, root)| {
                        let new: Vec<Detected> = crate::external::launchers::detect(&root)
                            .into_iter()
                            .filter(|game| !added.contains(&game.executable))
                            .collect();
                        (host, new)
                    })
                    .filter(|(_, new)| !new.is_empty())
                    .collect::<HashMap<_, _>>();
                (found, crate::external::steam::detect(&added, &entries))
            })
            .await
            .unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.found = found;
                this.steam = steam;
                cx.notify();
            });
        }));
    }

    /// Files `found` as a Steam entry, which Steam launches, and shows it in
    /// the list of games.
    fn add_steam_entry(&mut self, found: &SteamGame, cx: &mut Context<Self>) {
        let Some(profile_id) = self.profile_id.as_deref() else {
            return;
        };
        self.steam_error = crate::external::steam::entries::add(profile_id, found).err();
        self.reload(cx);
    }

    /// Re-reads the list here and the library's copy of it.
    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        self.games = self
            .profile_id
            .as_deref()
            .map(crate::external::list)
            .unwrap_or_default();
        self.scan(cx);
        AppState::get(cx)
            .library
            .clone()
            .update(cx, |library, cx| library.refresh_external(cx));
        cx.notify();
    }

    fn editing(&self, cx: &App) -> bool {
        self.form.as_ref().is_some_and(|(form, _)| {
            let form = form.read(cx);
            self.games.iter().any(|game| form.is_editing(&game.game_id))
        })
    }

    fn remove(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(profile_id) = self.profile_id.as_deref() else {
            return;
        };
        if let Err(err) = crate::external::remove(profile_id, id) {
            tracing::error!(profile_id, id, %err, "could not remove external game");
        }
        if self.form.as_ref().is_some_and(|(form, _)| form.read(cx).is_editing(id)) {
            self.start(None, cx);
            self.tab = Tab::Games;
        }
        self.reload(cx);
    }

    fn save_key(&mut self, cx: &mut Context<Self>) {
        let key = self.api_key.read(cx).text().trim().to_owned();
        if key.is_empty() {
            self.key_status = Some(Text::new("external.sources.empty"));
            cx.notify();
            return;
        }
        self.key_status = Some(Text::new("external.sources.saving"));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = tokio::task::spawn_blocking(move || art::set_api_key(key))
                .await
                .unwrap_or_else(|err| Err(Text::verbatim(err)));
            let _ = this.update(cx, |this, cx| {
                this.key_status = Some(match result {
                    Ok(()) => {
                        this.api_key.update(cx, |input, cx| input.set_text("", cx));
                        Text::new("external.sources.saved")
                    }
                    Err(err) => err,
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn game_list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let unmanaged = self.unmanaged(cx);
        let hidden = self
            .profile_id
            .as_deref()
            .map(crate::views::library::hidden_ids_in_profile)
            .unwrap_or_default();
        let listed: Vec<&InstalledGame> = crate::external::shown(&self.games, &hidden).collect();
        if listed.is_empty() && self.steam.is_empty() && unmanaged.games.is_empty() {
            return theme::empty(t!("external.games.empty")).into_any_element();
        }
        let running = AppState::get(cx).background.read(cx).running.clone();
        let native = !Caps::get(cx).support(Feature::Proton).is_offered();
        let name_of = |id: &str| {
            self.games
                .iter()
                .find(|game| game.game_id == id)
                .map_or_else(String::new, |game| game.name.clone())
        };
        let (edit, remove) = (t!("external.games.edit"), t!("external.games.remove.button"));
        let mut rows: Vec<AnyElement> = Vec::with_capacity(listed.len());
        for (index, game) in listed.into_iter().enumerate() {
            let is_running = running.contains(&game.game_id);
            let hosted = self
                .games
                .iter()
                .filter(|other| other.prefix_of.as_deref() == Some(game.game_id.as_str()))
                .count();
            let remove_hint = match (&game.prefix_of, hosted) {
                (Some(host), _) => t!("external.games.remove.hosted", host = name_of(host)),
                (None, 0) if native => t!("external.games.remove.native"),
                (None, 0) => t!("external.games.remove.alone"),
                (None, 1) => t!("external.games.remove.launcher.one"),
                (None, count) => t!("external.games.remove.launcher.other", count = count),
            };
            let detail = match &game.prefix_of {
                Some(host) => format!(
                    "{} · {}",
                    t!("external.games.in_host", host = name_of(host)),
                    game.launch_executable.clone().unwrap_or_default()
                ),
                None => game.launch_executable.clone().unwrap_or_default(),
            };
            let edit_id = game.game_id.clone();
            let id = game.game_id.clone();
            rows.push(
                theme::list_row(("external-row", index), false)
                    .child(icon(game.art.icon.as_deref()))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(game.name.clone()))
                            .child(theme::muted(detail).text_size(px(12.))),
                    )
                    .child(
                        button(("external-edit", index), ButtonKind::Secondary, edit.clone(), false)
                            .on_click(cx.listener(move |this, _, _, cx| this.start(Some(edit_id.clone()), cx))),
                    )
                    .child(
                        button(("external-remove", index), ButtonKind::Icon, remove.clone(), is_running)
                            .tooltip(tooltip(if is_running {
                                t!("external.games.remove.running")
                            } else {
                                remove_hint
                            }))
                            .when(!is_running, |b| {
                                b.on_click(cx.listener(move |this, _, _, cx| this.remove(&id, cx)))
                            }),
                    )
                    .into_any_element(),
            );
            for (found_index, found) in self.found.get(&game.game_id).into_iter().flatten().enumerate() {
                let (host, found_game) = (game.game_id.clone(), found.clone());
                rows.push(
                    theme::list_row(("external-found", index * 100 + found_index), false)
                        .pl(px(68.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(div().child(t!("external.games.found", host = game.name, game = found.name)))
                                .child(theme::muted(found.executable.display().to_string()).text_size(px(12.))),
                        )
                        .child(
                            button(
                                ("external-add-found", index * 100 + found_index),
                                ButtonKind::Primary,
                                t!("external.games.add_found"),
                                false,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_hosted(&host, found_game.clone(), cx);
                            })),
                        )
                        .into_any_element(),
                );
            }
        }
        let mut column = div().flex().flex_col().gap(px(16.));
        if !rows.is_empty() {
            column = column.child(theme::card().children(rows));
        }
        if !unmanaged.games.is_empty() {
            column = column.child(self.unmanaged_list(&unmanaged, cx));
        }
        if !self.steam.is_empty() {
            column = column.child(self.steam_list(cx));
        }
        column.into_any_element()
    }

    /// What Storage's scans found that isn't an external game yet, and how many they held back.
    fn unmanaged(&self, cx: &App) -> unmanaged::Found {
        let Some(profile_id) = self.profile_id.as_deref() else {
            return unmanaged::Found::default();
        };
        let mut found = unmanaged::proposed(profile_id, cx);
        let added: HashSet<PathBuf> = self.games.iter().filter_map(crate::core::executable_for).collect();
        let concealed = crate::core::concealed_folders(profile_id);
        found.games.retain(|found| {
            !added.iter().any(|executable| executable.starts_with(&found.folder))
                && !concealed.iter().any(|root| found.folder.starts_with(root))
        });
        found
    }

    fn unmanaged_list(&self, found: &unmanaged::Found, cx: &Context<Self>) -> impl IntoElement + use<> {
        let rows: Vec<AnyElement> = found
            .games
            .iter()
            .enumerate()
            .map(|(index, found)| {
                let (add, folder) = (found.clone(), found.folder.clone());
                theme::list_row(("external-unmanaged", index), false)
                    .child(icon(None))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(found.game.name.clone()))
                            .child(theme::muted(found.game.executable.display().to_string()).text_size(px(12.))),
                    )
                    .child(
                        button(
                            ("external-dismiss-unmanaged", index),
                            ButtonKind::Secondary,
                            t!("external.games.unmanaged.dismiss"),
                            false,
                        )
                        .tooltip(tooltip(t!("external.games.unmanaged.dismiss_hint")))
                        .on_click(cx.listener(move |this, _, _, cx| this.dismiss_unmanaged(&folder, cx))),
                    )
                    .child(
                        button(
                            ("external-add-unmanaged", index),
                            ButtonKind::Primary,
                            t!("external.games.add_found"),
                            false,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.start_unmanaged(&add, cx))),
                    )
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t!("external.games.unmanaged.title")),
            )
            .child(theme::muted(t!("external.games.unmanaged.hint")))
            .when_some(self.unmanaged_error.as_ref(), |column, err| {
                column.child(theme::error(err))
            })
            .child(theme::card().children(rows))
            .when(found.more > 0, |column| {
                column.child(theme::muted(t!("external.games.unmanaged.more", count = found.more)))
            })
    }

    fn steam_list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let rows: Vec<AnyElement> = self
            .steam
            .iter()
            .enumerate()
            .map(|(index, game)| {
                let found = game.clone();
                let through_steam = game.app_id.is_some().then(|| {
                    let found = game.clone();
                    button(
                        ("external-add-steam-entry", index),
                        ButtonKind::Primary,
                        t!("external.games.steam.add_entry"),
                        false,
                    )
                    .tooltip(tooltip(t!("external.games.steam.add_entry_hint")))
                    .on_click(cx.listener(move |this, _, _, cx| this.add_steam_entry(&found, cx)))
                });
                // Second beside a Steam entry, since by its executable the
                // game runs without Steam.
                let (by_executable, label) = if through_steam.is_some() {
                    (ButtonKind::Secondary, t!("external.games.steam.add_executable"))
                } else {
                    (ButtonKind::Primary, t!("external.games.add_found"))
                };
                theme::list_row(("external-steam", index), false)
                    .child(icon(game.art.icon.as_deref()))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(game.name.clone()))
                            .child(theme::muted(game.folder.display().to_string()).text_size(px(12.))),
                    )
                    .children(through_steam)
                    .child(
                        button(("external-add-steam", index), by_executable, label, false)
                            .on_click(cx.listener(move |this, _, _, cx| this.start_steam(&found, cx))),
                    )
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t!("external.games.steam.title")),
            )
            .child(theme::muted(t!("external.games.steam.hint")))
            .when_some(self.steam_error.as_ref(), |column, err| column.child(theme::error(err)))
            .child(theme::card().children(rows))
    }

    fn sources(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        div()
            .flex()
            .flex_col()
            .child(theme::muted(t!("external.sources.hint")))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .mt_3()
                    .max_w(px(640.))
                    .child(div().flex_1().min_w_0().child(self.api_key.clone()))
                    .child(
                        button("sgdb-save", ButtonKind::Secondary, t!("external.sources.save"), false)
                            .on_click(cx.listener(|this, _, _, cx| this.save_key(cx))),
                    )
                    .child(
                        button("sgdb-get-key", ButtonKind::Icon, t!("external.sources.get_key"), false).on_click(
                            |_, _, _| {
                                if let Err(err) = crate::desktop::open(art::SGDB_KEY_PAGE) {
                                    tracing::warn!(%err, "could not open the steamgriddb key page");
                                }
                            },
                        ),
                    ),
            )
            .when_some(self.key_status.as_ref(), |column, status| {
                column.child(theme::muted(status).mt_2())
            })
    }
}

impl Render for ExternalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editing = self.editing(cx);
        let form_label = if editing {
            t!("external.tabs.edit")
        } else {
            t!("external.tabs.add")
        };
        let items = [
            (Tab::Form, form_label),
            (Tab::Games, t!("external.tabs.games")),
            (Tab::Sources, t!("external.tabs.sources")),
        ];
        let entity = cx.entity();
        let tabs = crate::widgets::tabs("external-tabs", &items, self.tab, move |tab, _, cx| {
            entity.update(cx, |this, cx| {
                // A launcher may have installed something since the last look.
                if tab == Tab::Games && this.tab != Tab::Games {
                    this.scan(cx);
                }
                this.tab = tab;
                cx.notify();
            });
        })
        .mt_6()
        .mb_6();

        let body = match (self.tab, &self.form) {
            (_, None) => theme::empty(t!("common.pick_profile")).into_any_element(),
            (Tab::Form, Some((form, _))) => div()
                .flex()
                .flex_col()
                .when(editing, |column| {
                    column.child(
                        div().flex().mb_3().child(
                            button("external-new", ButtonKind::Secondary, t!("external.add_another"), false)
                                .on_click(cx.listener(|this, _, _, cx| this.start(None, cx))),
                        ),
                    )
                })
                .child(form.clone())
                .into_any_element(),
            (Tab::Games, Some(_)) => self.game_list(cx).into_any_element(),
            (Tab::Sources, Some(_)) => self.sources(cx).into_any_element(),
        };

        theme::page(
            "external",
            div()
                .flex()
                .flex_col()
                .child(theme::h1(t!("external.title")))
                .child(theme::muted(if Caps::get(cx).support(Feature::Proton).is_offered() {
                    t!("external.intro")
                } else {
                    t!("external.intro_native")
                }))
                .child(tabs)
                .child(body),
        )
    }
}

fn icon(url: Option<&str>) -> impl IntoElement {
    let frame = div()
        .flex_none()
        .size(px(32.))
        .rounded(px(theme::RADIUS_SM))
        .overflow_hidden()
        .bg(rgb(theme::BG_PANEL));
    match url {
        Some(url) => frame.child(
            img(crate::art::source(url, gpui::size(32., 32.)))
                .size_full()
                .object_fit(ObjectFit::Cover),
        ),
        None => frame,
    }
}
