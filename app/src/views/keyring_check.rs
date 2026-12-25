//! The check before a store's login that its session can be kept. Without a keyring (gamescope, a
//! bare window manager) the user would log in on the store's page only to have the session refused
//! at the end, its one-shot code spent: this says what is missing first, and offers the passphrase
//! file that stands in for the keyring.

use decanter_core::secrets::{self, FileOffer, NoKeyring};
use gpui::{Context, Entity, EventEmitter, IntoElement, Subscription, Window, div, prelude::*, px};
use rust_i18n::t;

use super::passphrase::{Closed, PassphrasePrompt};
use crate::state::{AppState, GogLibrary};
use crate::theme;
use crate::widgets::{ButtonKind, button};

/// What the login waiting on [`KeyringCheck::ask`] does next.
pub enum Answer {
    /// The session can be kept.
    GoOn,
    Cancelled,
}

enum State {
    Idle,
    Asking,
    Missing(NoKeyring),
    Passphrase {
        prompt: Entity<PassphrasePrompt>,
        _closed: Subscription,
    },
}

pub struct KeyringCheck {
    state: State,
}

impl EventEmitter<Answer> for KeyringCheck {}

impl KeyringCheck {
    pub const fn new() -> Self {
        Self { state: State::Idle }
    }

    /// The login has to wait for the user's choice here, so its own steps are out of place.
    pub const fn is_blocking(&self) -> bool {
        matches!(self.state, State::Missing(_) | State::Passphrase { .. })
    }

    /// Answers with an [`Answer`]; the check under way when there is one already.
    pub fn ask(&mut self, cx: &mut Context<Self>) {
        if matches!(self.state, State::Asking) {
            return;
        }
        self.state = State::Asking;
        cx.notify();
        let asked = cx.background_spawn(async { secrets::store().missing_keyring() });
        cx.spawn(async move |this, cx| {
            let missing = asked.await;
            let _ = this.update(cx, |this, cx| {
                match missing {
                    Some(missing) => {
                        tracing::info!(?missing, "no keyring to keep a login in, told before it");
                        this.state = State::Missing(missing);
                    }
                    None => this.answer(Answer::GoOn, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn answer(&mut self, answer: Answer, cx: &mut Context<Self>) {
        self.state = State::Idle;
        cx.emit(answer);
        cx.notify();
    }

    fn use_passphrase(&mut self, missing: NoKeyring, offer: FileOffer, cx: &mut Context<Self>) {
        let prompt = cx.new(|cx| PassphrasePrompt::new(offer, cx));
        let closed = cx.subscribe(&prompt, move |this, _, closed: &Closed, cx| {
            if closed.is_unlocked {
                // Sessions that failed to read while there was no store are read again.
                AppState::get(cx).library.clone().update(cx, GogLibrary::refresh);
                this.answer(Answer::GoOn, cx);
            } else {
                this.state = State::Missing(missing);
                cx.notify();
            }
        });
        self.state = State::Passphrase {
            prompt,
            _closed: closed,
        };
        cx.notify();
    }

    fn explain(missing: NoKeyring, cx: &Context<Self>) -> gpui::Div {
        let reason = if missing.is_locked {
            t!("chrome.no_keyring.locked")
        } else {
            t!("chrome.no_keyring.missing")
        };
        let alternative = missing.offer.map(|offer| match offer {
            FileOffer::Unlock => (
                offer,
                t!("chrome.no_keyring.unlock_hint"),
                t!("chrome.passphrase.unlock"),
            ),
            _ => (
                offer,
                t!("chrome.no_keyring.create_hint"),
                t!("chrome.no_keyring.create"),
            ),
        });
        let (hint, choose) = alternative
            .map(|(offer, hint, label)| {
                let choose = button("keyring-passphrase", ButtonKind::Primary, label, false)
                    .on_click(cx.listener(move |this, _, _, cx| this.use_passphrase(missing, offer, cx)));
                (hint, choose)
            })
            .unzip();
        theme::card()
            .items_start()
            .p_4()
            .gap_3()
            .child(theme::h3(t!("chrome.no_keyring.title")))
            .child(div().w_full().child(reason))
            .children(hint.map(|hint| theme::muted(hint).w_full()))
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .children(choose)
                    .child(
                        button(
                            "keyring-retry",
                            ButtonKind::Secondary,
                            t!("chrome.no_keyring.retry"),
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.ask(cx))),
                    )
                    .child(
                        button("keyring-cancel", ButtonKind::Secondary, t!("common.cancel"), false)
                            .on_click(cx.listener(|this, _, _, cx| this.answer(Answer::Cancelled, cx))),
                    ),
            )
    }
}

impl Render for KeyringCheck {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.state {
            State::Idle => div(),
            // Seen only while a locked keyring has its own prompt up.
            State::Asking => theme::muted(t!("settings.credentials.loading")),
            State::Missing(missing) => Self::explain(*missing, cx),
            State::Passphrase { prompt, .. } => div().child(prompt.clone()),
        }
    }
}
