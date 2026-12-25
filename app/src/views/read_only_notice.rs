//! The notice over any screen of the main window that a folder decanter keeps
//! things in can't be written ([`crate::writability`]).

use gpui::{App, Div, div, prelude::*, px, rgb};
use rust_i18n::t;

use crate::theme;
use crate::widgets::{ButtonKind, button};
use crate::writability::{Folder, ReadOnly};

pub fn render(cx: &App) -> Option<Div> {
    let folders = &cx.try_global::<ReadOnly>()?.0;
    if folders.is_empty() {
        return None;
    }
    let lines = folders.iter().map(|(folder, path)| {
        let path = path.display().to_string();
        theme::error(match folder {
            Folder::Config => t!("chrome.read_only.config", path = path),
            Folder::Data => t!("chrome.read_only.data", path = path),
            Folder::Library => t!("chrome.read_only.library", path = path),
        })
    });
    let close = button(
        "read-only-close",
        ButtonKind::Icon,
        t!("chrome.update_notice.close"),
        false,
    )
    .on_click(|_, _, cx| {
        cx.set_global(ReadOnly::default());
        cx.refresh_windows();
    });
    Some(
        div()
            .absolute()
            .left(px(18.))
            .bottom(px(18.))
            .max_w(px(460.))
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::BG_PANEL))
            .border_1()
            .border_color(rgb(theme::LINE))
            .shadow(theme::popup_shadow())
            .text_size(px(12.5))
            .occlude()
            .children(lines)
            .child(div().flex().justify_end().child(close)),
    )
}
