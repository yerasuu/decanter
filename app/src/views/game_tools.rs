//! One game's own choice of [`GameTool`]s — follow the library's default,
//! on, or off — shown in a PC game's Compatibilidad and a PS game's Resumen.

use decanter_core::GameTool;
use decanter_core::capabilities::{Feature, Reason, Support};
use gpui::{Context, IntoElement, SharedString, Window, div, prelude::*, px, rgb};
use rust_i18n::t;

use crate::capabilities::Caps;
use crate::i18n::Text;
use crate::theme;
use crate::widgets::Select;

pub struct GameToolsPanel {
    game_key: String,
    mangohud: Choice,
    gamemode: Choice,
    error: Option<Text>,
}

/// What a game has for one tool: its override, and the default it follows
/// without one.
#[derive(Default)]
struct Choice {
    chosen: Option<bool>,
    default: bool,
}

impl Choice {
    fn read(db: &decanter_core::Db, game_key: &str, tool: GameTool) -> decanter_core::Result<Self> {
        Ok(Self {
            chosen: db.game_tool_override(game_key, tool)?,
            default: db.game_tool_default(tool)?,
        })
    }

    /// Whether the game would start with the tool, which isn't installed.
    fn is_on_but_missing(&self, support: &Support) -> bool {
        self.chosen.unwrap_or(self.default) && matches!(support, Support::Unavailable(Reason::NeedsSetup(_)))
    }
}

impl GameToolsPanel {
    pub fn new(game_key: String) -> Self {
        let mut this = Self {
            game_key,
            mangohud: Choice::default(),
            gamemode: Choice::default(),
            error: None,
        };
        this.reload();
        this
    }

    fn reload(&mut self) {
        let read = crate::core::db().map_err(|err| err.localized()).and_then(|db| {
            Choice::read(&db, &self.game_key, GameTool::MangoHud)
                .and_then(|mangohud| {
                    Choice::read(&db, &self.game_key, GameTool::GameMode).map(|gamemode| (mangohud, gamemode))
                })
                .map_err(Text::verbatim)
        });
        match read {
            Ok((mangohud, gamemode)) => {
                self.mangohud = mangohud;
                self.gamemode = gamemode;
                self.error = None;
            }
            Err(err) => {
                tracing::warn!(game_key = %self.game_key, error = %err, "failed to read the game's tool choices");
                self.error = Some(err);
            }
        }
    }

    fn set(&mut self, tool: GameTool, chosen: &str, cx: &mut Context<Self>) {
        let chosen = match chosen {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        };
        let saved = crate::core::db().map_err(|err| err.localized()).and_then(|db| {
            db.set_game_tool_override(&self.game_key, tool, chosen)
                .map_err(Text::verbatim)
        });
        match saved {
            Ok(()) => self.reload(),
            Err(err) => {
                tracing::warn!(game_key = %self.game_key, tool = tool.key(), error = %err, "failed to save the game's tool choice");
                self.error = Some(err);
            }
        }
        cx.notify();
    }

    fn select(id: &'static str, tool: GameTool, choice: &Choice, cx: &Context<Self>) -> Select {
        let default = if choice.default {
            t!("game_tools.default_on")
        } else {
            t!("game_tools.default_off")
        };
        let options = [
            (SharedString::default(), SharedString::from(default)),
            ("1".into(), t!("game_tools.on").into()),
            ("0".into(), t!("game_tools.off").into()),
        ];
        let selected = match choice.chosen {
            Some(true) => "1",
            Some(false) => "0",
            None => "",
        };
        let entity = cx.entity();
        Select::new(id, options, selected).on_change(move |chosen, _, cx| {
            entity.update(cx, |this, cx| this.set(tool, chosen, cx));
        })
    }
}

/// A tool's name on the left, its select or why there is none on the right.
fn line(name: &'static str, control: impl IntoElement) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_4()
        .mb_3()
        .child(div().w(px(110.)).flex_none().child(name))
        .child(control)
}

impl Render for GameToolsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let column = div()
            .flex()
            .flex_col()
            .child(theme::h2(t!("game_tools.title")))
            .child(theme::muted(t!("game_tools.intro")).mb_3());
        let caps = Caps::get(cx);
        let not_here = |feature| matches!(caps.support(feature), Support::Unavailable(Reason::NotOnThisSystem));
        if not_here(Feature::MangoHud) && not_here(Feature::GameMode) {
            return column.child(theme::muted(t!("common.unavailable_here")));
        }
        let mut lines = Vec::with_capacity(2);
        for (feature, tool, name, id, choice, missing, on_missing) in [
            (
                Feature::MangoHud,
                GameTool::MangoHud,
                "MangoHud",
                "tool-mangohud",
                &self.mangohud,
                t!("game_tools.mangohud_missing"),
                t!("game_tools.mangohud_on_missing"),
            ),
            (
                Feature::GameMode,
                GameTool::GameMode,
                "GameMode",
                "tool-gamemode",
                &self.gamemode,
                t!("game_tools.gamemode_missing"),
                t!("game_tools.gamemode_on_missing"),
            ),
        ] {
            let select = Self::select(id, tool, choice, cx);
            // The select stays while the tool is on, so it can be turned off from here.
            if choice.is_on_but_missing(caps.support(feature)) {
                lines.push(line(name, select));
                lines.push(div().mb_3().text_color(rgb(theme::ACCENT_GOLD)).child(on_missing));
            } else {
                lines.push(line(name, caps.gate_or(feature, select, missing)));
            }
        }
        column.children(lines).children(self.error.as_ref().map(theme::error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_tool_that_would_run_and_is_not_installed_is_noted() {
        let missing = Support::Unavailable(Reason::NeedsSetup("MangoHud"));
        let not_here = Support::Unavailable(Reason::NotOnThisSystem);
        let choice = |chosen, default| Choice { chosen, default };
        assert!(choice(Some(true), false).is_on_but_missing(&missing));
        assert!(choice(None, true).is_on_but_missing(&missing));
        assert!(!choice(Some(false), true).is_on_but_missing(&missing));
        assert!(!choice(None, false).is_on_but_missing(&missing));
        assert!(!choice(Some(true), true).is_on_but_missing(&Support::Available));
        assert!(!choice(Some(true), true).is_on_but_missing(&not_here));
    }
}
