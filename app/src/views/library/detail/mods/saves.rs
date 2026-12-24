//! The game's saves as its play tree finds them: which of two versions to go on with, when playing with
//! and without mods left different ones (never decided for the player), and the mods' files that stay
//! out of the save folder, since it is the install's.

use decanter_mods::KeepSaves;
use gpui::{Context, Div, div, prelude::*, px};
use rust_i18n::t;

use super::{ModsTab, SHOWN_PATHS, path_list};
use crate::i18n::Text;
use crate::state::AppState;
use crate::theme;
use crate::widgets::{ButtonKind, button};

impl ModsTab {
    /// For the line the game's page shows over its tabs.
    pub(super) fn tell_differing_saves(&self, differ: bool, cx: &mut Context<Self>) {
        let background = AppState::get(cx).background.clone();
        background.update(cx, |background, cx| {
            background.set_differing_saves(&self.target.account_id, &self.target.product_id, differ, cx);
        });
    }

    pub(super) fn saves_panel(&self, locked: bool, cx: &Context<Self>) -> Option<Div> {
        let saves = &self.loaded.as_ref()?.saves;
        let panel = || {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .px(px(16.))
                .py(px(10.))
                .rounded(px(theme::RADIUS_LG))
                .bg(theme::alpha(theme::ACCENT_GOLD, 0.08))
                .border_1()
                .border_color(theme::alpha(theme::ACCENT_GOLD, 0.35))
                .text_size(px(12.5))
        };
        if saves.differs.is_empty() {
            return (!saves.left_out.is_empty()).then(|| {
                panel()
                    .child(theme::muted(t!("mods.saves.left_out", count = saves.left_out.len())))
                    .children(path_list(&saves.left_out))
            });
        }
        let rest = saves.differs.len().saturating_sub(SHOWN_PATHS);
        let choice = |id: &'static str, label, keep| {
            button(id, ButtonKind::Secondary, label, locked).when(!locked, |b| {
                b.on_click(cx.listener(move |this, _, _, cx| this.choose_saves(keep, cx)))
            })
        };
        Some(
            panel()
                .child(theme::error(t!("mods.saves.differ", count = saves.differs.len())))
                .children(
                    saves
                        .differs
                        .iter()
                        .take(SHOWN_PATHS)
                        .map(|path| theme::mono().pl_2().child(path.clone())),
                )
                .children((rest > 0).then(|| theme::muted(t!("library.detail.mods.more", count = rest)).pl_2()))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(10.))
                        .child(choice(
                            "saves-keep-played",
                            t!("mods.saves.keep_played"),
                            KeepSaves::Played,
                        ))
                        .child(choice(
                            "saves-keep-install",
                            t!("mods.saves.keep_install"),
                            KeepSaves::Install,
                        )),
                ),
        )
    }

    fn choose_saves(&mut self, keep: KeepSaves, cx: &mut Context<Self>) {
        let account_id = self.target.account_id.clone();
        let Some(game) = crate::core::installed_game(&account_id, &self.target.product_id) else {
            return;
        };
        self.busy = Some(Text::new("mods.saves.choosing"));
        self.error = None;
        self.notice = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let chosen = crate::mods::choose_saves(&account_id, &game, keep).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                match chosen {
                    Ok(Some(kept)) => {
                        this.notice = Some(Text::new("mods.saves.kept").arg("path", kept.display()));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::error!(game_id = %game.game_id, error = %err, "the saves could not be chosen");
                        this.error = Some(err);
                    }
                }
                this.reload(cx);
            });
        })
        .detach();
    }
}
