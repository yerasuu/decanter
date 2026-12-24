//! The game's saves as its play tree finds them: which of two versions to go on with, when playing with
//! and without mods left different ones (never decided for the player), and the mods' files that stay
//! out of the save folder, since it is the install's, until the player asks to copy them there.

use decanter_mods::{CopiedSaves, KeepSaves, ModPath};
use gpui::{Context, Div, div, prelude::*, px};
use rust_i18n::t;

use super::{ModsTab, SHOWN_PATHS, path_list};
use crate::i18n::Text;
use crate::state::AppState;
use crate::theme;
use crate::widgets::{ButtonKind, button, confirm_panel};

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
                    .child(div().flex().child(
                        button("saves-copy", ButtonKind::Secondary, t!("mods.saves.copy"), locked).when(!locked, |b| {
                            b.on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_copy_saves = true;
                                cx.notify();
                            }))
                        }),
                    ))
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

    pub(super) fn copy_saves_confirmation(&self, cx: &Context<Self>) -> Option<Div> {
        self.confirm_copy_saves.then(|| {
            confirm_panel(
                "saves-copy-confirm",
                t!("mods.saves.copy_title"),
                t!("mods.saves.copy_body"),
                t!("mods.saves.copy"),
                cx.listener(|this, _, _, cx| this.copy_saves(cx)),
                cx.listener(|this, _, _, cx| {
                    this.confirm_copy_saves = false;
                    cx.notify();
                }),
            )
        })
    }

    fn copy_saves(&mut self, cx: &mut Context<Self>) {
        self.confirm_copy_saves = false;
        let account_id = self.target.account_id.clone();
        let Some(game) = crate::core::installed_game(&account_id, &self.target.product_id) else {
            cx.notify();
            return;
        };
        self.busy = Some(Text::new("mods.saves.copying"));
        self.error = None;
        self.notice = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let copied = crate::mods::copy_saves(&account_id, &game).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                match copied {
                    Ok(Some(copied)) => this.tell_copied(&copied),
                    Ok(None) => {}
                    Err(err) => {
                        tracing::error!(game_id = %game.game_id, error = %err, "the mods' saves could not be copied");
                        this.error = Some(err);
                    }
                }
                this.reload(cx);
            });
        })
        .detach();
    }

    fn tell_copied(&mut self, copied: &CopiedSaves) {
        self.notice = match &copied.kept {
            Some(kept) => Some(
                Text::new("mods.saves.copied_kept")
                    .arg("count", copied.copied)
                    .arg("path", kept.display()),
            ),
            None if copied.copied > 0 => Some(Text::new("mods.saves.copied").arg("count", copied.copied)),
            None if copied.blocked.is_empty() => Some(Text::new("mods.saves.copy_none")),
            None => None,
        };
        if !copied.blocked.is_empty() {
            let shown = copied
                .blocked
                .iter()
                .take(SHOWN_PATHS)
                .map(ModPath::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            self.error = Some(
                Text::new("mods.saves.copy_blocked")
                    .arg("count", copied.blocked.len())
                    .arg("paths", shown),
            );
        }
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
