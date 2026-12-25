//! What the main window shows when the active library can't be used. Its disk
//! isn't there: decanter never creates a library folder it was pointed at,
//! since an unplugged drive's mount point would end up holding an empty
//! library. Or a newer decanter wrote its database: this one leaves it alone,
//! and can be updated from here, since Ajustes needs that database.

use std::path::{Path, PathBuf};

use gpui::{Context, Entity, Window, div, prelude::*, px, relative};
use rust_i18n::t;

use crate::i18n::Text;
use crate::state::AppState;
use crate::theme;
use crate::views::settings::UpdatesPanel;
use crate::widgets::{ButtonKind, button};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Missing,
    NewerDatabase,
}

pub struct Unavailable {
    root: PathBuf,
    cause: Cause,
    /// Only for [`Cause::NewerDatabase`], which an update puts right.
    updates: Option<Entity<UpdatesPanel>>,
    /// Known libraries whose disk is there, to switch to.
    others: Vec<PathBuf>,
    error: Option<Text>,
}

/// Where the user says a library that went missing is now, or `None` when they gave up.
pub async fn pick_moved() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .set_title(t!("chrome.unavailable.find_title"))
        .pick_folder()
        .await
        .map(|folder| folder.path().to_path_buf())
}

impl Unavailable {
    pub fn new(root: PathBuf, cause: Cause, cx: &mut Context<Self>) -> Self {
        let others = decanter_core::bootstrap::known_roots()
            .into_iter()
            .filter(|known| *known != root && known.is_dir())
            .collect();
        Self {
            root,
            cause,
            updates: (cause == Cause::NewerDatabase).then(|| cx.new(UpdatesPanel::new)),
            others,
            error: None,
        }
    }

    /// Whether this is the screen for `root` and `cause`.
    pub fn is_for(&self, root: &Path, cause: Cause) -> bool {
        self.root == root && self.cause == cause
    }

    fn switch(&mut self, root: &Path, cx: &mut Context<Self>) {
        if let Err(err) = decanter_core::bootstrap::activate(root) {
            tracing::error!(root = %root.display(), %err, "cannot switch library");
            self.error = Some(Text::new("messages.errors.save_libraries").arg("error", err));
            cx.notify();
            return;
        }
        Self::reload(cx);
    }

    fn reload(cx: &mut Context<Self>) {
        let session = AppState::get(cx).session.clone();
        session.update(cx, |session, cx| {
            session.reload();
            cx.notify();
        });
    }

    fn find(&self, cx: &mut Context<Self>) {
        let missing = self.root.clone();
        cx.spawn(async move |this, cx| {
            let Some(picked) = pick_moved().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                match crate::core::find_active_library(&missing, &picked) {
                    Ok(()) => Self::reload(cx),
                    Err(err) => this.error = Some(err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn pick(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let Some(folder) = rfd::AsyncFileDialog::new()
                .set_title(t!("chrome.unavailable.pick_title"))
                .pick_folder()
                .await
            else {
                return;
            };
            let picked = folder.path();
            // A library root itself, or a folder to make one under.
            let root = if decanter_core::bootstrap::db_path(picked).is_file() {
                picked.to_path_buf()
            } else {
                decanter_core::Library::root_under(picked)
            };
            let created = std::fs::create_dir_all(&root);
            let _ = this.update(cx, |this, cx| match created {
                Ok(()) => this.switch(&root, cx),
                Err(err) => {
                    this.error = Some(
                        Text::new("messages.errors.create_dir")
                            .arg("path", root.display())
                            .arg("error", err),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl Render for Unavailable {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_missing = self.cause == Cause::Missing;
        let (title, body) = match self.cause {
            Cause::Missing => (
                t!("chrome.unavailable.title"),
                t!("chrome.unavailable.body", path = self.root.display()),
            ),
            Cause::NewerDatabase => (
                t!("chrome.newer_database.title"),
                t!("chrome.newer_database.body", path = self.root.display()),
            ),
        };
        div().size_full().flex().items_center().justify_center().child(
            div()
                .w(px(480.))
                .max_w(relative(0.8))
                .flex()
                .flex_col()
                .items_center()
                .text_center()
                .gap_3()
                .child(theme::h1(title))
                .child(theme::muted(body))
                .children(self.updates.clone())
                .when(is_missing, |screen| {
                    screen.child(theme::muted(t!("chrome.unavailable.moved"))).child(
                        button(
                            "library-find",
                            ButtonKind::Primary,
                            t!("chrome.unavailable.find"),
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.find(cx))),
                    )
                })
                .children(self.others.iter().enumerate().map(|(index, root)| {
                    let root = root.clone();
                    button(
                        ("library-switch", index),
                        ButtonKind::Secondary,
                        t!("chrome.unavailable.use", path = root.display()),
                        false,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.switch(&root, cx)))
                }))
                .child(
                    button(
                        "library-pick",
                        ButtonKind::Secondary,
                        t!("chrome.unavailable.pick"),
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.pick(cx))),
                )
                .children(self.error.as_ref().map(theme::error)),
        )
    }
}
