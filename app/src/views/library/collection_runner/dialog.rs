use std::rc::Rc;

use decanter_core::Collection;
use decanter_core::runner::Runner;
use gpui::{AnyElement, App, Context, Entity, SharedString, Window, div, prelude::*, px};
use rust_i18n::t;

use super::{Chosen, Reach, save};
use crate::i18n::Text;
use crate::state::AppState;
use crate::theme;
use crate::views::library::actions::bump_organisation;
use crate::views::library::install_dialog::{dialog_frame, dialog_header};
use crate::views::library::{LibraryModel, LibraryView};
use crate::widgets::{ButtonKind, Select, SettingRow, button, menu};

/// A collection's Proton while it is being chosen; nothing is stored until it is saved.
#[derive(Clone)]
pub(in crate::views::library) struct Dialog {
    collection: Collection,
    runners: Vec<String>,
    chosen: Option<String>,
    is_for_everyone: bool,
    is_for_new: bool,
    is_saving: bool,
    error: Option<Text>,
}

impl Dialog {
    pub(in crate::views::library) fn new(collection: &Collection) -> Self {
        let mut runners: Vec<String> = decanter_runtime::runner::status(Runner::Proton)
            .installed()
            .iter()
            .map(|installed| installed.pin.to_string())
            .collect();
        // Listed though it is no longer installed, since saving would otherwise keep a Proton the
        // dialog doesn't show.
        if let Some(stored) = &collection.proton
            && !runners.contains(stored)
        {
            runners.insert(0, stored.clone());
        }
        Self {
            chosen: collection.proton.clone(),
            is_for_new: collection.is_proton_for_new,
            collection: collection.clone(),
            runners,
            is_for_everyone: false,
            is_saving: false,
            error: None,
        }
    }
}

fn change(model: &Entity<LibraryModel>, cx: &mut App, change: impl FnOnce(&mut Dialog)) {
    model.update(cx, |model, cx| {
        if let Some(dialog) = &mut model.choosing_runner {
            change(dialog);
            cx.notify();
        }
    });
}

/// Saved off the UI thread, since reaching every game reads and writes their manifests.
fn confirm(model: &Entity<LibraryModel>, cx: &mut Context<LibraryView>) {
    let (Some(dialog), Some(profile_id)) = (
        model.read(cx).choosing_runner.clone(),
        AppState::get(cx).session.read(cx).active_profile.clone(),
    ) else {
        return;
    };
    change(model, cx, |dialog| dialog.is_saving = true);
    let reach = if dialog.is_for_everyone {
        Reach::Everyone
    } else {
        Reach::Inheriting
    };
    let saved = cx.background_spawn(async move {
        let chosen = Chosen {
            proton: dialog.chosen.as_deref(),
            is_for_new: dialog.is_for_new,
        };
        save(&profile_id, &dialog.collection, chosen, reach)
    });
    let model = model.clone();
    cx.spawn(async move |_, cx| {
        let saved = saved.await;
        model.update(cx, |model, cx| {
            match (saved, &mut model.choosing_runner) {
                (Err(err), Some(dialog)) => {
                    dialog.is_saving = false;
                    dialog.error = Some(err);
                }
                _ => model.choosing_runner = None,
            }
            cx.notify();
        });
        cx.update(bump_organisation);
    })
    .detach();
}

pub(in crate::views::library) fn modal(
    model: &Entity<LibraryModel>,
    window: &Window,
    cx: &mut Context<LibraryView>,
) -> Option<AnyElement> {
    let dialog = model.read(cx).choosing_runner.clone()?;
    let close: menu::Dismiss = {
        let model = model.clone();
        Rc::new(move |_, cx| {
            model.update(cx, |model, cx| {
                // A save under way still has its outcome to show.
                if model.choosing_runner.as_ref().is_some_and(|dialog| !dialog.is_saving) {
                    model.choosing_runner = None;
                    cx.notify();
                }
            });
        })
    };
    let options = std::iter::once((
        SharedString::default(),
        SharedString::from(t!("library.collections.runner.none")),
    ))
    .chain(dialog.runners.iter().map(|runner| {
        let runner = SharedString::from(runner.clone());
        (runner.clone(), runner)
    }));
    let has_runner = dialog.chosen.is_some();
    let select = {
        let model = model.clone();
        Select::new("collection-runner", options, dialog.chosen.clone().unwrap_or_default()).on_change(
            move |chosen, _, cx| {
                change(&model, cx, |dialog| {
                    dialog.chosen = (!chosen.is_empty()).then(|| chosen.to_string());
                });
            },
        )
    };
    let everyone = {
        let model = model.clone();
        SettingRow::new(
            "collection-runner-everyone",
            has_runner && dialog.is_for_everyone,
            t!("library.collections.runner.everyone"),
        )
        .help(t!("library.collections.runner.everyone_help"))
        .nested(has_runner)
        .on_click(move |_, _, cx| change(&model, cx, |dialog| dialog.is_for_everyone = !dialog.is_for_everyone))
    };
    // No game is ever added to a dynamic collection: its filter lets them in.
    let new_games = dialog.collection.filter.is_none().then(|| {
        let model = model.clone();
        SettingRow::new(
            "collection-runner-new-games",
            dialog.is_for_new,
            t!("library.collections.runner.new_games"),
        )
        .help(t!("library.collections.runner.new_games_help"))
        .nested(has_runner)
        .on_click(move |_, _, cx| change(&model, cx, |dialog| dialog.is_for_new = !dialog.is_for_new))
    });
    let title = t!("library.collections.runner.title", name = dialog.collection.name);
    let (dismiss, cancel) = (Rc::clone(&close), Rc::clone(&close));
    let confirm_model = model.clone();
    let panel = dialog_frame(window).child(dialog_header(&title, close)).child(
        div()
            .id("collection-runner-body")
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .pt(px(20.))
            .px_6()
            .pb_6()
            .child(theme::muted(t!("library.collections.runner.intro")).mb_3())
            .child(div().mb_3().child(select))
            .child(everyone)
            .children(new_games)
            .children(dialog.error.as_ref().map(|error| theme::error(error).mb_3()))
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .child(
                        button(
                            "collection-runner-save",
                            ButtonKind::Primary,
                            t!("library.collections.runner.save"),
                            dialog.is_saving,
                        )
                        .when(!dialog.is_saving, |b| {
                            b.on_click(cx.listener(move |_, _, _, cx| confirm(&confirm_model, cx)))
                        }),
                    )
                    .child(
                        button(
                            "collection-runner-cancel",
                            ButtonKind::Secondary,
                            t!("common.cancel"),
                            dialog.is_saving,
                        )
                        .when(!dialog.is_saving, |b| {
                            b.on_click(move |_, window, cx| cancel(window, cx))
                        }),
                    ),
            ),
    );
    Some(menu::modal(panel, window, dismiss))
}
