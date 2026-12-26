//! Steam puts every shelf-level operation behind a right-click, and
//! collection creation behind its own small popup rather than an inline
//! form sitting in the list — nothing lives on the row itself but the
//! name and count. This is the sidebar's equivalent of `context_menu`,
//! scoped to a shelf (or to no shelf at all, for "new collection").

use std::rc::Rc;

use decanter_core::Collection;
use gpui::{
    AnyElement, App, Context, Div, Entity, Focusable as _, Pixels, Point, SharedString, Stateful, Window, div,
    prelude::*,
};
use rust_i18n::t;

use super::actions::bump_organisation;
use super::collection_runner;
use super::context_menu::PopupState;
use super::data;
use super::install_dialog::dialog_frame;
use super::{LibraryModel, LibraryView};
use crate::widgets::{confirm_panel, menu};

#[derive(Clone)]
pub struct ShelfMenuTarget {
    pub collection_id: String,
    pub title: String,
    pub position: Point<Pixels>,
}

/// Rename, reorder, choose the Proton of and delete for one collection shelf. Reordering here is
/// the click-reachable fallback; dragging the shelf header is the fast path.
pub fn shelf_menu(
    target: ShelfMenuTarget,
    profile_id: &str,
    model: &Entity<LibraryModel>,
    close: &menu::Dismiss,
) -> AnyElement {
    let all = data::load_collections(profile_id).list;
    let index = all.iter().position(|collection| collection.id == target.collection_id);
    let up_delta = if index.is_some_and(|index| index > 0) { -1 } else { 0 };
    let down_delta = if index.is_some_and(|index| index + 1 < all.len()) {
        1
    } else {
        0
    };
    let can_move_up = up_delta != 0;
    let can_move_down = down_delta != 0;
    let move_item = |id: &'static str, label: SharedString, delta: i64, enabled: bool| {
        let profile_id = profile_id.to_owned();
        let collection_id = target.collection_id.clone();
        let close = Rc::clone(close);
        menu::item(id, !enabled)
            .when(enabled, |item| {
                item.on_click(move |_, window, cx| {
                    data::move_collection(&profile_id, &collection_id, delta);
                    bump_organisation(cx);
                    close(window, cx);
                })
            })
            .child(label)
    };

    let rename_model = model.clone();
    let rename_target = (target.collection_id.clone(), target.title.clone());
    let rename_close = Rc::clone(close);
    let runner = crate::launch::in_prefixes()
        .then(|| index.and_then(|index| all.get(index)))
        .flatten()
        .map(|collection| runner_item(collection.clone(), model, close));
    let delete_model = model.clone();
    let delete_target = (target.collection_id.clone(), target.title.clone());
    let delete_close = Rc::clone(close);
    menu::panel()
        .child(menu::title(target.title.clone()))
        .child(
            menu::item("shelf-rename", false)
                .on_click(move |_, window, cx| {
                    rename_close(window, cx);
                    let rename_target = rename_target.clone();
                    rename_model.update(cx, |model, cx| {
                        model.renaming = Some(rename_target);
                        cx.notify();
                    });
                })
                .child(t!("library.collections.rename")),
        )
        .child(move_item(
            "shelf-up",
            t!("library.collections.move_up").into(),
            up_delta,
            can_move_up,
        ))
        .child(move_item(
            "shelf-down",
            t!("library.collections.move_down").into(),
            down_delta,
            can_move_down,
        ))
        .children(runner)
        .child(menu::separator())
        .child(
            menu::danger_item("shelf-delete")
                .on_click(move |_, window, cx| {
                    delete_close(window, cx);
                    let delete_target = delete_target.clone();
                    delete_model.update(cx, |model, cx| {
                        model.deleting = Some(delete_target);
                        cx.notify();
                    });
                })
                .child(t!("library.collections.delete")),
        )
        .into_any_element()
}

/// Opens the choice of the collection's Proton, which only means something where games run under it.
fn runner_item(collection: Collection, model: &Entity<LibraryModel>, close: &menu::Dismiss) -> Stateful<Div> {
    let (model, close) = (model.clone(), Rc::clone(close));
    menu::item("shelf-runner", false)
        .on_click(move |_, window, cx| {
            close(window, cx);
            let dialog = collection_runner::Dialog::new(&collection);
            model.update(cx, |model, cx| {
                model.choosing_runner = Some(dialog);
                cx.notify();
            });
        })
        .child(t!("library.collections.runner.menu"))
}

/// The question before a collection goes, over the library since the menu it came from has closed.
pub fn delete_modal(
    model: &Entity<LibraryModel>,
    window: &Window,
    cx: &mut Context<LibraryView>,
) -> Option<AnyElement> {
    let (collection_id, name) = model.read(cx).deleting.clone()?;
    let close: menu::Dismiss = {
        let model = model.clone();
        Rc::new(move |_, cx| {
            model.update(cx, |model, cx| {
                model.deleting = None;
                cx.notify();
            });
        })
    };
    let (delete_close, keep_close) = (Rc::clone(&close), Rc::clone(&close));
    let question = confirm_panel(
        "collection-delete",
        t!("library.collections.delete_title", name = name),
        t!("library.collections.delete_note"),
        t!("library.collections.delete"),
        move |_, window, cx| {
            data::delete_collection(&collection_id);
            bump_organisation(cx);
            delete_close(window, cx);
        },
        move |_, window, cx| keep_close(window, cx),
    );
    Some(menu::modal(dialog_frame(window).child(question), window, close))
}

/// An empty collection by name — the other way to make one, next to "save
/// this filter" (the filter panel) and "make one from this game" (the game
/// menu). Opened from its own "+", since neither of those implies you're
/// starting from nothing.
pub fn new_collection(
    profile_id: &str,
    state: &Entity<PopupState>,
    close: &menu::Dismiss,
    window: &mut Window,
    cx: &mut Context<LibraryView>,
) -> AnyElement {
    let create = {
        let profile_id = profile_id.to_owned();
        let close = Rc::clone(close);
        let window_handle = window.window_handle();
        Rc::new(move |name: &str, cx: &mut App| {
            data::create_collection(&profile_id, name);
            bump_organisation(cx);
            let close = Rc::clone(&close);
            let _ = window_handle.update(cx, |_, window, cx| close(window, cx));
        })
    };
    let name = state.read(cx).name.clone();
    if !state.read(cx).naming {
        // The field is the whole popup, so it takes focus straight away.
        window.focus(&name.focus_handle(cx), cx);
        state.update(cx, |state, _| state.naming = true);
    }
    let submit = Rc::clone(&create);
    state.update(cx, |state, _| state.on_submit = Some(submit));
    let click_name = name.clone();
    menu::panel()
        .child(menu::title(t!("library.collections.new")))
        .child(div().pb_1().child(name))
        .child(
            menu::item("new-collection-create", false)
                .on_click(move |_, _, cx| {
                    let text = click_name.read(cx).text().trim().to_owned();
                    if !text.is_empty() {
                        create(&text, cx);
                    }
                })
                .child(t!("library.collections.create")),
        )
        .into_any_element()
}
