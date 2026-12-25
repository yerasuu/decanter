//! GOG's browser login step, shared by adding an account in Ajustes and by
//! renewing a closed session.
//!
//! GOG's `OAuth` has no loopback or device flow: the only way through is a
//! browser login that lands on a page whose URL carries a one-shot code. So
//! the user opens the page, logs in, and pastes the URL they end up on back
//! here. Which account that becomes is only known once GOG answers, so what
//! to do with it is the embedder's call, on [`LoggedIn`].

use gpui::{Context, Entity, EventEmitter, IntoElement, Window, div, prelude::*, px};
use rust_i18n::t;

use super::keyring_check::{Answer, KeyringCheck};
use crate::i18n::Text;
use crate::theme;
use crate::widgets::{ButtonKind, InputEvent, TextInput, button};

#[derive(Clone, PartialEq)]
enum Status {
    Idle,
    Working,
    Failed(Text),
}

/// GOG accepted the pasted code and the session is stored under the
/// account's id. The step stays busy until the embedder calls
/// [`GogLogin::reset`] or [`GogLogin::fail`].
pub struct LoggedIn(pub decanter_gog::Account);

/// The user gave up before pasting a code; the embedder takes the step away.
pub struct Cancelled;

/// The step waiting for the keyring check.
#[derive(Clone, Copy)]
enum Next {
    OpenPage,
    /// Checked again, since GOG's code works once and is lost when its session can't be kept.
    Connect,
}

pub struct GogLogin {
    pasted: Entity<TextInput>,
    keyring: Entity<KeyringCheck>,
    next: Next,
    status: Status,
}

impl EventEmitter<LoggedIn> for GogLogin {}
impl EventEmitter<Cancelled> for GogLogin {}

impl GogLogin {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let pasted = cx.new(|cx| TextInput::new("https://embed.gog.com/on_login_success?…&code=…", cx).masked());
        cx.subscribe(&pasted, |_, _, event, cx| {
            if matches!(event, InputEvent::Changed) {
                cx.notify();
            }
        })
        .detach();
        let keyring = cx.new(|_| KeyringCheck::new());
        cx.subscribe(&keyring, |this, _, answer, cx| match (answer, this.next) {
            (Answer::GoOn, Next::OpenPage) => this.open_gog(cx),
            (Answer::GoOn, Next::Connect) => this.connect(cx),
            (Answer::Cancelled, _) => cx.notify(),
        })
        .detach();
        cx.observe(&keyring, |_, _, cx| cx.notify()).detach();
        Self {
            pasted,
            keyring,
            next: Next::OpenPage,
            status: Status::Idle,
        }
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.pasted.update(cx, |input, cx| input.set_text("", cx));
        self.status = Status::Idle;
        cx.notify();
    }

    pub fn fail(&mut self, message: Text, cx: &mut Context<Self>) {
        self.status = Status::Failed(message);
        cx.notify();
    }

    fn check(&mut self, next: Next, cx: &mut Context<Self>) {
        self.next = next;
        self.keyring.update(cx, KeyringCheck::ask);
    }

    fn open_gog(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = crate::desktop::open(decanter_gog::auth_url()) {
            tracing::error!(error = %err, "failed to open browser for gog login");
            self.fail(Text::new("settings.account.errors.browser").arg("error", err), cx);
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let code = self.pasted.read(cx).text().to_owned();
        if self.status == Status::Working || code.trim().is_empty() {
            return;
        }
        self.status = Status::Working;
        cx.notify();
        tracing::info!("logging in to gog");
        cx.spawn(async move |this, cx| {
            let outcome = decanter_gog::log_in(&code).await;
            let _ = this.update(cx, |this, cx| match outcome {
                Ok(account) => cx.emit(LoggedIn(account)),
                Err(err) => {
                    tracing::error!(error = %err, "gog login failed");
                    this.fail(Text::verbatim(err), cx);
                }
            });
        })
        .detach();
    }
}

impl Render for GogLogin {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.keyring.read(cx).is_blocking() {
            return self.keyring.clone().into_any_element();
        }
        let disabled = self.status == Status::Working || self.pasted.read(cx).text().trim().is_empty();
        // `.card` has no padding of its own; children keep their natural
        // width instead of stretching, as inline buttons did in a block.
        theme::card()
            .items_start()
            .p_4()
            .gap_3()
            .child(theme::muted(t!("settings.account.add.hint")).w_full())
            .child(
                button("open-gog", ButtonKind::Primary, t!("settings.account.add.open"), false)
                    .on_click(cx.listener(|this, _, _, cx| this.check(Next::OpenPage, cx))),
            )
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .mb(px(12.))
                    .max_w(px(520.))
                    .w_full()
                    .child(div().flex_1().min_w_0().child(self.pasted.clone()))
                    .child(
                        button(
                            "connect-gog",
                            ButtonKind::Primary,
                            t!("settings.account.add.connect"),
                            disabled,
                        )
                        .when(!disabled, |b| {
                            b.on_click(cx.listener(|this, _, _, cx| this.check(Next::Connect, cx)))
                        }),
                    )
                    .child(
                        button(
                            "cancel-gog",
                            ButtonKind::Secondary,
                            t!("common.cancel"),
                            self.status == Status::Working,
                        )
                        .when(self.status != Status::Working, |b| {
                            b.on_click(cx.listener(|this, _, _, cx| {
                                this.reset(cx);
                                cx.emit(Cancelled);
                            }))
                        }),
                    ),
            )
            .children(match &self.status {
                Status::Failed(message) => Some(theme::error(message.clone()).w_full()),
                Status::Idle | Status::Working => None,
            })
            .child(self.keyring.clone())
            .into_any_element()
    }
}
