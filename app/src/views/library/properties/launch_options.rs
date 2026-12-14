//! The environment variables and arguments one game starts with, on one line each.

use decanter_core::StoredLaunchOptions;
use decanter_core::launch_options::{self, LaunchOptionsError};
use gpui::{Context, Entity, IntoElement, Window, div, prelude::*, px};
use rust_i18n::t;

use crate::i18n::Text;
use crate::theme;
use crate::widgets::{ButtonKind, InputEvent, TextInput, button};

pub(super) struct LaunchOptionsPanel {
    game_key: String,
    env: Entity<TextInput>,
    args: Entity<TextInput>,
    error: Option<Text>,
    saved: bool,
}

impl LaunchOptionsPanel {
    pub(super) fn new(game_key: String, cx: &mut Context<Self>) -> Self {
        let env = cx.new(|cx| TextInput::new(Text::new("library.properties.launch_options.env_placeholder"), cx));
        let args = cx.new(|cx| TextInput::new(Text::new("library.properties.launch_options.args_placeholder"), cx));
        for input in [&env, &args] {
            cx.subscribe(input, |this, _, event, cx| match event {
                InputEvent::Submit => this.save(cx),
                InputEvent::Changed => {
                    this.saved = false;
                    cx.notify();
                }
                InputEvent::Cancel => {}
            })
            .detach();
        }
        let mut this = Self {
            game_key,
            env,
            args,
            error: None,
            saved: false,
        };
        this.load(cx);
        this
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        match crate::core::db()
            .map_err(|err| err.localized())
            .and_then(|db| db.launch_options(&self.game_key).map_err(Text::verbatim))
        {
            Ok(stored) => {
                self.env.update(cx, |input, cx| input.set_text(stored.env, cx));
                self.args.update(cx, |input, cx| input.set_text(stored.args, cx));
            }
            Err(err) => {
                tracing::warn!(game_key = %self.game_key, error = %err, "failed to read the game's launch options");
                self.error = Some(err);
            }
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let stored = StoredLaunchOptions {
            env: self.env.read(cx).text().to_owned(),
            args: self.args.read(cx).text().to_owned(),
        };
        let checked = launch_options::parse_env(&stored.env)
            .map_err(|err| invalid(&err))
            .and_then(|_| launch_options::split(&stored.args).map_err(|err| invalid(&err)));
        let saved = checked.and_then(|_| {
            crate::core::db()
                .map_err(|err| err.localized())
                .and_then(|db| db.set_launch_options(&self.game_key, &stored).map_err(Text::verbatim))
        });
        self.saved = saved.is_ok();
        self.error = saved.err();
        if let Some(err) = &self.error {
            tracing::warn!(game_key = %self.game_key, error = %err, "launch options not saved");
        }
        cx.notify();
    }
}

fn invalid(err: &LaunchOptionsError) -> Text {
    let key = match err {
        LaunchOptionsError::UnclosedQuote(_) => "library.properties.launch_options.errors.unclosed_quote",
        LaunchOptionsError::TrailingBackslash => "library.properties.launch_options.errors.trailing_backslash",
        LaunchOptionsError::NotAssignment(_) => "library.properties.launch_options.errors.not_assignment",
        LaunchOptionsError::InvalidName(_) => "library.properties.launch_options.errors.invalid_name",
        LaunchOptionsError::Reserved(_) => "library.properties.launch_options.errors.reserved",
        _ => "library.properties.launch_options.errors.other",
    };
    let detail = match err {
        LaunchOptionsError::NotAssignment(word) => word.as_str(),
        LaunchOptionsError::InvalidName(name) | LaunchOptionsError::Reserved(name) => name.as_str(),
        _ => "",
    };
    Text::new(key).arg("detail", detail)
}

fn line(label: String, input: Entity<TextInput>) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_4()
        .mb_3()
        .max_w(px(620.))
        .child(div().w(px(160.)).flex_none().child(label))
        .child(div().flex_1().child(input))
}

impl Render for LaunchOptionsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .mt_4()
            .child(theme::h2(t!("library.properties.launch_options.title")))
            .child(theme::muted(t!("library.properties.launch_options.intro")).mb_3())
            .child(line(
                t!("library.properties.launch_options.env").into_owned(),
                self.env.clone(),
            ))
            .child(line(
                t!("library.properties.launch_options.args").into_owned(),
                self.args.clone(),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        button(
                            "save-launch-options",
                            ButtonKind::Secondary,
                            t!("library.properties.launch_options.save"),
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    )
                    .children(
                        self.saved
                            .then(|| theme::muted(t!("library.properties.launch_options.saved"))),
                    ),
            )
            .children(self.error.as_ref().map(theme::error))
    }
}
