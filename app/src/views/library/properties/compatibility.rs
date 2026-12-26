//! Which Proton this game runs on, and the escape hatch when its prefix
//! goes bad — Steam's own Properties → Compatibilidad, moved out of a
//! library-wide screen since both are already scoped to one game.

use std::rc::Rc;

use decanter_core::capabilities::Feature;
use decanter_core::runner::Runner;
use decanter_core::{Collection, GameCopy, InstalledGame};
use gpui::{Context, Entity, SharedString, Window, prelude::*};
use rust_i18n::t;

use super::launch_options::LaunchOptionsPanel;
use super::{Target, error_line, field_row, not_installed, pane, row, rows};
use crate::capabilities::Caps;
use crate::i18n::Text;
use crate::theme;
use crate::views::game_tools::GameToolsPanel;
use crate::views::library::collection_runner;
use crate::widgets::{ButtonKind, Select, button, tooltip};

pub(super) struct CompatibilityTab {
    target: Rc<Target>,
    installed: Option<InstalledGame>,
    /// A Linux program added as an external game, which runs without Proton.
    native: bool,
    runners: Vec<String>,
    /// The collections with a Proton that hold this game, and the one of them it inherits from.
    offered: Vec<Collection>,
    inherited: Option<Collection>,
    created: bool,
    busy: bool,
    error: Option<Text>,
    tools: Entity<GameToolsPanel>,
    launch_options: Entity<LaunchOptionsPanel>,
    /// The DLL overrides the enabled mods add, read-only here: they are changed in Mods.
    mod_overrides: Option<String>,
}

impl CompatibilityTab {
    pub(super) fn new(target: Rc<Target>, cx: &mut Context<Self>) -> Self {
        let key = crate::taskbar::key(target.storefront, &target.product_id);
        let mut this = Self {
            launch_options: cx.new(|cx| LaunchOptionsPanel::new(key.clone(), cx)),
            tools: cx.new(|_| GameToolsPanel::new(key)),
            target,
            installed: None,
            native: false,
            runners: Vec::new(),
            offered: Vec::new(),
            inherited: None,
            created: false,
            busy: false,
            error: None,
            mod_overrides: None,
        };
        this.reload();
        if let Some(game) = this.installed.clone() {
            let account_id = this.target.account_id.clone();
            cx.spawn(async move |this, cx| {
                let summary = crate::mods::override_summary(&account_id, &game).await;
                let _ = this.update(cx, |this, cx| {
                    this.mod_overrides = summary;
                    cx.notify();
                });
            })
            .detach();
        }
        this
    }

    fn reload(&mut self) {
        let account_id = self.target.account_id.as_str();
        let product_id = self.target.product_id.as_str();
        self.installed = crate::core::installed_game(account_id, product_id);
        self.native = self.installed.as_ref().is_some_and(|game| {
            game.storefront == decanter_core::Storefront::Unspecified
                && crate::core::executable_for(game).is_some_and(|path| crate::external::probe::is_native_linux(&path))
        });
        self.runners = decanter_runtime::runner::status(Runner::Proton)
            .installed()
            .iter()
            .map(|installed| installed.pin.to_string())
            .collect();
        self.offered = collection_runner::offered(self.copy());
        self.inherited = collection_runner::inherited(self.copy());
        // A prefix that was never launched into doesn't exist yet, which is
        // the normal state for a game you installed but haven't opened.
        self.created = crate::core::prefix_for(account_id, product_id).is_some_and(|prefix| prefix.path().is_dir());
    }

    fn copy(&self) -> GameCopy<'_> {
        GameCopy {
            account_id: &self.target.account_id,
            storefront: self.target.storefront,
            product_id: &self.target.product_id,
        }
    }

    fn choose(&mut self, chosen: &str, cx: &mut Context<Self>) {
        let collection = self
            .offered
            .iter()
            .find(|collection| inherit_value(collection) == chosen)
            .map(|collection| collection.id.as_str());
        let pin = (collection.is_none() && !chosen.is_empty()).then_some(chosen);
        let stored = collection_runner::inherit(self.copy(), collection)
            .and_then(|()| set_proton(&self.target.account_id, &self.target.product_id, pin));
        match stored {
            Ok(()) => {
                self.error = None;
                self.reload();
            }
            Err(err) => self.error = Some(err),
        }
        cx.notify();
    }

    fn open_registry_editor(&mut self, cx: &mut Context<Self>) {
        let account_id = self.target.account_id.clone();
        let game_id = self.target.product_id.clone();
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = crate::launch::open_registry_editor(account_id, game_id).await;
            let _ = this.update(cx, |this, cx| {
                this.error = outcome.err();
                this.busy = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn reset_prefix(&mut self, cx: &mut Context<Self>) {
        let account_id = self.target.account_id.clone();
        let game_id = self.target.product_id.clone();
        self.busy = true;
        tracing::info!(account_id, product_id = %game_id, "resetting proton prefix");
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = crate::launch::reset_prefix(account_id.clone(), game_id.clone()).await;
            let _ = this.update(cx, |this, cx| {
                match outcome {
                    Ok(()) => {
                        tracing::info!(account_id, product_id = %game_id, "proton prefix reset");
                        this.error = None;
                        this.reload();
                    }
                    Err(err) => {
                        tracing::error!(account_id, product_id = %game_id, error = %err, "failed to reset proton prefix");
                        this.error = Some(err);
                    }
                }
                this.busy = false;
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for CompatibilityTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(installed) = &self.installed else {
            return not_installed();
        };
        if let Some(reason) = Caps::get(cx).reason(Feature::Proton) {
            return pane().child(theme::muted(reason));
        }
        if self.native {
            return pane()
                .child(theme::muted(t!("library.properties.compatibility.native")))
                .child(self.tools.clone())
                .child(self.launch_options.clone());
        }

        let options = std::iter::once((
            SharedString::default(),
            SharedString::from(t!("library.properties.compatibility.default_proton")),
        ))
        .chain(self.offered.iter().map(|collection| {
            let label = t!(
                "library.properties.compatibility.inherit",
                name = collection.name,
                proton = collection.proton.as_deref().unwrap_or_default()
            );
            (inherit_value(collection), SharedString::from(label))
        }))
        .chain(self.runners.iter().map(|runner| {
            let runner = SharedString::from(runner.clone());
            (runner.clone(), runner)
        }));
        let entity = cx.entity();
        // A pin to a Proton that's no longer installed shows as the default,
        // the way a native select falls back to its first option.
        let selected = self.inherited.as_ref().map_or_else(
            || {
                installed
                    .proton
                    .clone()
                    .filter(|pinned| self.runners.contains(pinned))
                    .unwrap_or_default()
                    .into()
            },
            inherit_value,
        );
        let proton = Select::new("proton", options, selected).on_change(move |chosen, _, cx| {
            entity.update(cx, |this, cx| this.choose(chosen, cx));
        });

        let reset_disabled = !self.created || self.busy;
        let reset = button(
            "reset-prefix",
            ButtonKind::Secondary,
            if self.busy {
                t!("library.properties.compatibility.resetting")
            } else {
                t!("library.properties.compatibility.reset")
            },
            reset_disabled,
        )
        .tooltip(tooltip(t!("library.properties.compatibility.reset_tooltip")))
        .when(!reset_disabled, |b| {
            b.on_click(cx.listener(|this, _, _, cx| this.reset_prefix(cx)))
        });

        let open_prefix = crate::core::prefix_for(&self.target.account_id, &self.target.product_id)
            .map(|prefix| prefix.path().to_path_buf())
            .filter(|path| path.is_dir());
        let open_disabled = open_prefix.is_none();
        let open = button(
            "open-prefix",
            ButtonKind::Secondary,
            t!("library.properties.compatibility.open_prefix"),
            open_disabled,
        )
        .when_some(open_prefix, |b, path| {
            b.on_click(move |_, _, _| {
                if let Err(err) = crate::desktop::open(&path) {
                    tracing::error!(path = %path.display(), %err, "could not open the prefix folder");
                }
            })
        });

        let regedit_disabled = !self.created || self.busy;
        let regedit = button(
            "open-regedit",
            ButtonKind::Secondary,
            t!("library.properties.compatibility.open_regedit"),
            regedit_disabled,
        )
        .when(!regedit_disabled, |b| {
            b.on_click(cx.listener(|this, _, _, cx| this.open_registry_editor(cx)))
        });

        pane()
            .child(
                rows()
                    .child(row(
                        t!("library.properties.compatibility.prefix"),
                        if self.created {
                            t!("library.properties.compatibility.prefix_created")
                        } else {
                            t!("library.properties.compatibility.prefix_missing")
                        },
                    ))
                    .children(
                        self.mod_overrides
                            .clone()
                            .map(|summary| row(t!("mods.dll.compat_label"), summary)),
                    ),
            )
            .child(field_row().child(proton).child(open).child(regedit).child(reset))
            .children(error_line(self.error.as_ref()))
            .child(self.tools.clone())
            .child(self.launch_options.clone())
    }
}

/// The Proton list's value for inheriting from `collection`, prefixed so that it can't be the name
/// of a Proton build.
fn inherit_value(collection: &Collection) -> SharedString {
    format!("collection:{}", collection.id).into()
}

/// Pins (or unpins) a game's Proton by rewriting its manifest — the
/// manifests are the record, so there's nowhere else to put it.
fn set_proton(account_id: &str, product_id: &str, proton: Option<&str>) -> Result<(), Text> {
    let library = crate::achv_try!(crate::core::library_for_account(account_id).inspect_err(
        |err| tracing::error!(account_id, product_id, error = %err, "failed to resolve library, proton pin not changed")
    ));
    // Re-read rather than editing the copy this tab rendered from, so a
    // change made elsewhere since isn't clobbered.
    let mut current = crate::achv_try!(
        crate::core::installed_game(account_id, product_id).ok_or_else(|| Text::new("messages.errors.not_installed"))
    );
    current.proton = proton.map(str::to_string);
    match library.write_manifest(&current) {
        Ok(()) => {
            tracing::info!(account_id, product_id, proton, "proton pin changed");
            Ok(())
        }
        Err(err) => {
            tracing::error!(account_id, product_id, proton, error = %err, "failed to save proton pin");
            Err(Text::new("messages.errors.save_manifest").arg("error", err))
        }
    }
}
