//! What the main window shows when `libraries.toml` can't be used: the first-run screen there would
//! read as every library being gone. A damaged file is written again from the libraries on disk
//! once the user agrees; one that can't be read is only tried again.

use std::path::PathBuf;

use decanter_core::bootstrap::{self, ConfigError};
use gpui::{Context, Window, div, prelude::*, px, relative};
use rust_i18n::t;

use super::unavailable::pick_moved;
use crate::i18n::Text;
use crate::state::AppState;
use crate::theme;
use crate::widgets::{ButtonKind, button, confirm_panel};

pub struct LibrariesFile {
    problem: ConfigError,
    /// The libraries to list, the first one active; `None` while the disks are searched.
    found: Option<Vec<PathBuf>>,
    confirming: bool,
    error: Option<Text>,
}

impl LibrariesFile {
    pub fn new(problem: ConfigError, cx: &mut Context<Self>) -> Self {
        if matches!(problem, ConfigError::Damaged { .. }) {
            let search = cx.background_spawn(async { bootstrap::find_libraries() });
            cx.spawn(async move |this, cx| {
                let found = search.await;
                let _ = this.update(cx, |this, cx| {
                    this.found = Some(found);
                    cx.notify();
                });
            })
            .detach();
        }
        Self {
            problem,
            found: None,
            confirming: false,
            error: None,
        }
    }

    pub const fn problem(&self) -> &ConfigError {
        &self.problem
    }

    fn retry(cx: &mut Context<Self>) {
        bootstrap::recheck();
        Self::reload(cx);
    }

    fn reload(cx: &mut Context<Self>) {
        let session = AppState::get(cx).session.clone();
        session.update(cx, |session, cx| {
            session.reload();
            cx.notify();
        });
    }

    /// One more library to list, for the one no search finds. It goes first: the user just named it.
    fn add(cx: &Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(picked) = pick_moved().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                match (bootstrap::library_in(&picked), &mut this.found) {
                    (Some(root), Some(found)) => {
                        found.retain(|known| *known != root);
                        found.insert(0, root);
                        this.error = None;
                    }
                    (Some(_), None) => {}
                    (None, _) => this.error = Some(crate::core::not_a_library(&picked)),
                }
                // Agreed to another list than the one now shown.
                this.confirming = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let Some(found) = &self.found else {
            return;
        };
        self.confirming = false;
        match bootstrap::rebuild(found) {
            Ok(_) => Self::reload(cx),
            Err(err) => {
                tracing::error!(%err, "cannot rebuild libraries.toml");
                self.error = Some(Text::new("chrome.libraries_file.failed").arg("error", err));
            }
        }
        cx.notify();
    }

    fn damaged(&self, path: &std::path::Path, cx: &Context<Self>) -> gpui::Div {
        let body = div().flex().flex_col().items_center().gap_3();
        let Some(found) = &self.found else {
            return body.child(theme::muted(t!("chrome.libraries_file.searching")));
        };
        let body = match found.first() {
            Some(_) => body
                .child(t!("chrome.libraries_file.found"))
                .children(found.iter().map(|root| theme::mono().child(root.display().to_string()))),
            None => body.child(theme::muted(t!("chrome.libraries_file.none"))),
        };
        if self.confirming {
            let question = found.first().map_or_else(
                || t!("chrome.libraries_file.confirm_empty", path = path.display()),
                |active| {
                    t!(
                        "chrome.libraries_file.confirm_body",
                        path = path.display(),
                        active = active.display()
                    )
                },
            );
            return body.child(confirm_panel(
                "libraries-file-confirm",
                t!("chrome.libraries_file.confirm_title"),
                question,
                t!("chrome.libraries_file.rebuild"),
                cx.listener(|this, _, _, cx| this.rebuild(cx)),
                cx.listener(|this, _, _, cx| {
                    this.confirming = false;
                    cx.notify();
                }),
            ));
        }
        body.child(
            div()
                .flex()
                .gap(px(10.))
                .child(
                    button(
                        "libraries-file-rebuild",
                        ButtonKind::Primary,
                        if found.is_empty() {
                            t!("chrome.libraries_file.start_over")
                        } else {
                            t!("chrome.libraries_file.rebuild")
                        },
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirming = true;
                        cx.notify();
                    })),
                )
                .child(
                    button(
                        "libraries-file-add",
                        ButtonKind::Secondary,
                        t!("chrome.libraries_file.add"),
                        false,
                    )
                    .on_click(cx.listener(|_, _, _, cx| Self::add(cx))),
                ),
        )
    }
}

impl Render for LibrariesFile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let actions = match &self.problem {
            ConfigError::Damaged { path, .. } => self.damaged(path, cx),
            ConfigError::Unreadable { .. } => div().child(
                button(
                    "libraries-file-retry",
                    ButtonKind::Primary,
                    t!("chrome.libraries_file.retry"),
                    false,
                )
                .on_click(cx.listener(|_, _, _, cx| Self::retry(cx))),
            ),
        };
        div().size_full().flex().items_center().justify_center().child(
            div()
                .w(px(560.))
                .max_w(relative(0.8))
                .flex()
                .flex_col()
                .items_center()
                .text_center()
                .gap_3()
                .child(theme::h1(t!("chrome.libraries_file.title")))
                .child(theme::muted(crate::core::config_problem(&self.problem)))
                .child(actions)
                .children(self.error.as_ref().map(theme::error)),
        )
    }
}
