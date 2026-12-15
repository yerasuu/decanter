//! The notice in the main window's corner that the background check ([`crate::update_check`])
//! found a newer decanter, or installed it: the first leads to Ajustes, where it is installed; the
//! second restarts into it, never while a game runs, since the restart would stop it.

use gpui::{App, Div, SharedString, Stateful, div, prelude::*, px, rgb};
use rust_i18n::t;

use super::settings::{self, Tab};
use crate::state::AppState;
use crate::theme;
use crate::widgets::{ButtonKind, button, tooltip};

pub fn render(cx: &App) -> Option<Stateful<Div>> {
    let updates = AppState::get(cx).updates.read(cx);
    if !updates.is_noticed {
        return None;
    }
    let (text, action) = if let Some(ready) = &updates.ready {
        let is_running = !AppState::get(cx).background.read(cx).running.is_empty();
        let restart = ready.restart.clone();
        (
            t!("chrome.update_notice.ready", tag = ready.tag),
            button(
                "update-notice-restart",
                ButtonKind::Primary,
                t!("settings.general.updates.restart_now"),
                is_running,
            )
            .when(is_running, |b| {
                b.tooltip(tooltip(t!("chrome.update_notice.game_running")))
            })
            .when(!is_running, |b| {
                b.on_click(move |_, _, cx| {
                    crate::self_update::restart_after_quit(restart.clone());
                    crate::views::library::unfinished::quit(cx);
                })
            }),
        )
    } else {
        let Some(release) = &updates.available else {
            return None;
        };
        (
            t!("chrome.update_notice.available", tag = release.tag),
            button(
                "update-notice-open",
                ButtonKind::Secondary,
                t!("chrome.update_notice.open_settings"),
                false,
            )
            .on_click(|_, _, cx| {
                dismiss(cx);
                settings::open(Tab::Downloads, cx);
            }),
        )
    };
    let actions = div().flex().justify_end().gap_2().mt_1().child(action).child(
        button(
            "update-notice-close",
            ButtonKind::Icon,
            t!("chrome.update_notice.close"),
            false,
        )
        .on_click(|_, _, cx| dismiss(cx)),
    );
    Some(
        div()
            .id("update-notice")
            .absolute()
            .right(px(18.))
            .bottom(px(18.))
            .max_w(px(460.))
            .flex()
            .flex_col()
            .gap_1()
            .p_4()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::BG_PANEL))
            .border_1()
            .border_color(rgb(theme::LINE))
            .shadow(theme::popup_shadow())
            .text_size(px(12.5))
            .text_color(rgb(theme::TEXT_PRIMARY))
            .occlude()
            .child(div().child(SharedString::from(text)))
            .child(actions),
    )
}

fn dismiss(cx: &mut App) {
    let updates = AppState::get(cx).updates.clone();
    updates.update(cx, |updates, cx| {
        updates.is_noticed = false;
        cx.notify();
    });
}
