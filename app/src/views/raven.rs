//! The Raven section (decision #1069): the library's Raven channel; Raven's nightly (Release) or
//! its build (Testing), downloaded or built here only after the player confirms what it fetches
//! and takes; and the Windows programs that run with it, added with a file picker or dropped on the
//! section. Experimental, and says so.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use decanter_core::runner::{Commit, Progress, Runner, Stage};
use decanter_core::{FolderGrant, InstalledGame};
use decanter_ps::process::{Job, State};
use decanter_runtime::runner::{self, RavenChannel, RavenHead};
use gpui::{AnyElement, App, Context, Div, Entity, SharedString, Window, div, prelude::*, px, rgb};
use rust_i18n::t;

use crate::i18n::Text;
use crate::raven::installer::Pending;
use crate::runners;
use crate::state::{AppState, Raven, RavenBuilt, RavenTarget};
use crate::theme;
use crate::widgets::{
    ButtonKind, Select, button, checkbox_large, confirm_panel, nav, progress_bar, select::SelectStyle,
};

/// The end of a failed run's output shown under its program; the whole run is in its log.
const SHOWN_RUN_LINES: usize = 8;

const REPOSITORY: &str = "github.com/mirkobrombin/raven";

/// Microsoft's PKI Services Relying Party Agreement, which a build accepts by downloading Microsoft's
/// root certificates (#1687); linked from its repository page, microsoft.com/pkiops/docs/repository.htm.
const RELYING_PARTY_AGREEMENT: &str =
    "https://www.microsoft.com/pkiops/Docs/Content/policy/MSRelyingPartyAgreement2018.pdf";

pub struct RavenView {
    raven: Entity<Raven>,
}

impl RavenView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let raven = Raven::get(cx);
        cx.observe(&raven, |_, _, cx| cx.notify()).detach();
        cx.observe(&AppState::get(cx).background.clone(), |_, _, cx| cx.notify())
            .detach();
        Self { raven }
    }

    fn pick_installer(&self, cx: &mut Context<Self>) {
        let raven = self.raven.clone();
        cx.spawn(async move |_, cx| {
            let Some(file) = rfd::AsyncFileDialog::new()
                .set_title(t!("raven.install.pick_title"))
                .add_filter(t!("raven.install.filter"), &["exe", "EXE"])
                .pick_file()
                .await
            else {
                return;
            };
            let path = file.path().to_path_buf();
            raven.update(cx, |raven, cx| raven.choose_installer(path, cx));
        })
        .detach();
    }

    fn pick(&self, cx: &mut Context<Self>) {
        let raven = self.raven.clone();
        cx.spawn(async move |_, cx| {
            let Some(file) = rfd::AsyncFileDialog::new()
                .set_title(t!("raven.programs.pick_title"))
                .add_filter(t!("raven.programs.filter"), &["exe", "EXE"])
                .pick_file()
                .await
            else {
                return;
            };
            let path = file.path().to_path_buf();
            raven.update(cx, |raven, cx| raven.add(vec![path], cx));
        })
        .detach();
    }
}

impl Render for RavenView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = div()
            .flex()
            .items_center()
            .gap_3()
            .child(theme::h1("Raven"))
            .child(theme::badge(t!("raven.experimental"), false));
        let column = div()
            .flex()
            .flex_col()
            .gap_4()
            .child(header)
            .child(theme::muted(t!("raven.description")))
            .child(theme::muted(t!("raven.license")).text_size(px(11.5)))
            .child(channel_card(&self.raven, cx))
            .child(build_card(&self.raven, cx))
            .child(self.programs_card(cx));
        theme::page("raven-page", column)
    }
}

/// Release and Testing, as the PS section's Ajustes shows psport's; not while a build, a download
/// or a removal runs, since each works on the channel it started on.
fn channel_card(raven: &Entity<Raven>, cx: &App) -> AnyElement {
    let state = raven.read(cx);
    let busy = state.is_building() || state.is_removing();
    theme::card()
        .p_4()
        .gap_2()
        .child(theme::h3(t!("raven.channel.title")))
        .child(
            theme::card()
                .child(channel_row(raven, state, RavenChannel::Release, busy, false))
                .child(channel_row(raven, state, RavenChannel::Testing, busy, true)),
        )
        .into_any_element()
}

fn channel_row(raven: &Entity<Raven>, state: &Raven, channel: RavenChannel, busy: bool, last: bool) -> AnyElement {
    let (id, title, description) = match channel {
        RavenChannel::Release => (
            "raven-channel-release",
            t!("raven.channel.release.title"),
            t!("raven.channel.release.description"),
        ),
        RavenChannel::Testing => (
            "raven-channel-testing",
            t!("raven.channel.testing.title"),
            t!("raven.channel.testing.description"),
        ),
    };
    let raven = raven.clone();
    nav::tab_stop(theme::list_row(id, last))
        .when(!busy, |row| {
            row.cursor_pointer()
                .on_click(move |_, _, cx| raven.update(cx, |raven, cx| raven.set_channel(channel, cx)))
        })
        .child(checkbox_large(state.channel() == Some(channel)))
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .child(SharedString::from(title))
                .child(theme::muted(description)),
        )
        .into_any_element()
}

/// The build or nightly in use with its commit and size, or none; on Testing, the branch's newest
/// commit once checked; building or downloading with its progress and Cancelar, or why the last
/// one failed, with the end of a build's log; and, on Testing, the other builds to run or delete.
fn build_card(raven: &Entity<Raven>, cx: &App) -> AnyElement {
    let state = raven.read(cx);
    let busy = state.is_building() || state.is_removing();
    let is_release = state.channel() == Some(RavenChannel::Release);
    let pinned = Commit::try_new(runner::RAVEN_COMMIT);
    let tail = (!state.log_tail().is_empty()).then(|| {
        theme::mono()
            .text_size(px(11.))
            .children(state.log_tail().iter().map(|line| div().truncate().child(line.clone())))
    });
    // A crash between a nightly's install and the removal of the one it replaced can leave two,
    // which Eliminar removes together, since Release has nothing to choose between.
    let others = state
        .built()
        .iter()
        .filter(|built| !is_release && state.in_use() != Some(&built.commit));
    let count = others.clone().count();
    let rows = others
        .enumerate()
        .map(|(index, built)| build_row(raven, index, built, pinned.as_ref(), busy, index + 1 == count));
    let title = if is_release {
        t!("raven.nightly.title")
    } else {
        t!("raven.build.title")
    };
    theme::card()
        .p_4()
        .gap_2()
        .child(theme::h3(title))
        .child(status(state))
        .children(state.head().filter(|_| !is_release).map(|head| head_line(state, head)))
        .children(state.confirming().map(|target| match target {
            RavenTarget::Build(commit) => confirmation(raven, commit, pinned.as_ref()),
            RavenTarget::Nightly => nightly_confirmation(raven),
        }))
        .children((state.is_confirming_remove() && !state.built().is_empty()).then(|| {
            remove_confirmation(
                raven,
                is_release,
                state.built().iter().filter_map(|built| built.size).sum(),
            )
        }))
        .children(
            state
                .confirming_delete()
                .map(|commit| delete_confirmation(raven, commit)),
        )
        .children(state.error().map(theme::error))
        .children(tail)
        .child(actions(raven, state, pinned.as_ref()))
        .when(count > 0, |card| {
            card.child(theme::muted(t!("raven.builds.title")).mt_2())
                .child(theme::card().children(rows))
        })
        .into_any_element()
}

/// Building or downloading with its progress, removing, or the build or nightly Raven runs with its
/// commit and size.
fn status(state: &Raven) -> Div {
    if let Some(target) = state.building() {
        return progress(target, state.progress());
    }
    if state.is_removing() {
        return theme::muted(t!("raven.build.removing"));
    }
    let is_release = state.channel() == Some(RavenChannel::Release);
    let Some(built) = state.in_use_built() else {
        return div().child(if is_release {
            t!("raven.nightly.absent")
        } else {
            t!("raven.build.absent")
        });
    };
    let commit = built.commit.short().to_owned();
    let text = match (is_release, built.size) {
        (true, Some(size)) => t!(
            "raven.nightly.installed",
            commit = commit,
            size = crate::format::bytes(size)
        ),
        (true, None) => t!("raven.nightly.installed_measuring", commit = commit),
        (false, Some(size)) => t!("raven.build.built", commit = commit, size = crate::format::bytes(size)),
        (false, None) => t!("raven.build.built_measuring", commit = commit),
    };
    div().child(SharedString::from(text))
}

/// What the last check found: Raven already runs the branch's newest commit, a newer one, or why
/// the remote could not be asked.
fn head_line(state: &Raven, head: &Result<RavenHead, Text>) -> Div {
    match head {
        Ok(head) if state.in_use() == Some(&head.commit) && state.in_use_built().is_some() => theme::muted(t!(
            "raven.update.up_to_date",
            branch = head.branch,
            commit = head.commit.short()
        )),
        Ok(head) => div().child(SharedString::from(t!(
            "raven.update.newer",
            branch = head.branch,
            commit = head.commit.short(),
            repo = REPOSITORY
        ))),
        Err(err) => theme::error(err),
    }
}

/// Cancelar while building or downloading; otherwise, on Release, downloading or updating the
/// nightly and Eliminar; on Testing, Buscar actualizaciones, building the branch's newest commit or
/// the pinned one, going back to the pinned one, and Eliminar; and the build log while there is one.
fn actions(raven: &Entity<Raven>, state: &Raven, pinned: Option<&Commit>) -> Div {
    let mut actions = div().flex().flex_wrap().gap_2().mt_2();
    if state.is_building() {
        let raven = raven.clone();
        actions = actions.child(
            button("raven-cancel", ButtonKind::Secondary, t!("raven.build.cancel"), false)
                .on_click(move |_, _, cx| raven.update(cx, Raven::stop_build)),
        );
    } else if state.channel() == Some(RavenChannel::Release) {
        actions = actions.children(nightly_buttons(raven, state));
    } else {
        actions = actions
            .child(check_button(raven, state))
            .children(build_buttons(raven, state, pinned));
    }
    let log = state.log().map(Path::to_path_buf);
    let folder = state.folder().filter(|_| !state.is_building()).map(Path::to_path_buf);
    actions
        .children(folder.map(|folder| open_button("raven-folder", t!("raven.build.open_folder"), folder)))
        .children(log.map(|log| open_button("raven-build-log", t!("raven.build.open_log"), log)))
}

/// Descargar, which asks first, while no nightly is here; Actualizar, which fetches the nightly as
/// it is published now, once one is; and Eliminar.
fn nightly_buttons(raven: &Entity<Raven>, state: &Raven) -> Vec<AnyElement> {
    let asking = state.confirming().is_some() || state.is_confirming_remove();
    let blocked = asking || state.is_removing();
    let mut buttons = Vec::with_capacity(2);
    if state.built().is_empty() {
        let raven = raven.clone();
        buttons.push(
            button(
                "raven-download",
                ButtonKind::Primary,
                t!("raven.nightly.download"),
                blocked,
            )
            .when(!blocked, |b| {
                b.on_click(move |_, _, cx| raven.update(cx, |raven, cx| raven.ask_build(RavenTarget::Nightly, cx)))
            })
            .into_any_element(),
        );
        return buttons;
    }
    let (update, remove) = (raven.clone(), raven.clone());
    buttons.push(
        button(
            "raven-update",
            ButtonKind::Secondary,
            t!("raven.nightly.update"),
            blocked,
        )
        .when(!blocked, |b| {
            b.on_click(move |_, _, cx| update.update(cx, Raven::update_nightly))
        })
        .into_any_element(),
    );
    buttons.push(
        button("raven-remove", ButtonKind::Secondary, t!("raven.build.remove"), blocked)
            .when(!blocked, |b| {
                b.on_click(move |_, _, cx| remove.update(cx, Raven::ask_remove))
            })
            .into_any_element(),
    );
    buttons
}

fn check_button(raven: &Entity<Raven>, state: &Raven) -> gpui::Stateful<Div> {
    let checking = state.is_checking();
    let blocked = checking || state.is_removing();
    let label = if checking {
        t!("raven.update.checking")
    } else {
        t!("raven.update.check")
    };
    let raven = raven.clone();
    button("raven-check", ButtonKind::Secondary, label, blocked)
        .when(!blocked, |b| b.on_click(move |_, _, cx| raven.update(cx, Raven::check)))
}

/// Never while a confirmation is open or Raven is being removed, except the way back to the pinned
/// commit, which builds nothing.
fn build_buttons(raven: &Entity<Raven>, state: &Raven, pinned: Option<&Commit>) -> Vec<AnyElement> {
    let removing = state.is_removing();
    let asking = state.confirming().is_some() || state.is_confirming_remove() || state.confirming_delete().is_some();
    let mut buttons = Vec::with_capacity(3);
    let newest = state
        .head()
        .and_then(|head| head.as_ref().ok())
        .filter(|head| !state.is_built(&head.commit) && pinned != Some(&head.commit));
    if let Some(head) = newest.filter(|_| !asking && !removing) {
        let (raven, commit) = (raven.clone(), head.commit.clone());
        let label = t!("raven.update.build", commit = head.commit.short());
        buttons.push(
            button("raven-build-newest", ButtonKind::Primary, label, false)
                .on_click(move |_, _, cx| {
                    raven.update(cx, |raven, cx| raven.ask_build(RavenTarget::Build(commit.clone()), cx));
                })
                .into_any_element(),
        );
    }
    match pinned {
        Some(pin) if !state.is_built(pin) && !asking && !removing => {
            let label = if state.in_use_built().is_some() {
                t!("raven.build.build_pinned")
            } else {
                t!("raven.build.build")
            };
            let (raven, pin) = (raven.clone(), pin.clone());
            buttons.push(
                button("raven-build", ButtonKind::Primary, label, false)
                    .on_click(move |_, _, cx| {
                        raven.update(cx, |raven, cx| raven.ask_build(RavenTarget::Build(pin.clone()), cx));
                    })
                    .into_any_element(),
            );
        }
        Some(pin) if state.is_built(pin) && state.in_use() != Some(pin) && !removing => {
            let (raven, pin) = (raven.clone(), pin.clone());
            let label = t!("raven.build.use_pinned");
            buttons.push(
                button("raven-use-pinned", ButtonKind::Secondary, label, false)
                    .on_click(move |_, _, cx| raven.update(cx, |raven, cx| raven.use_build(&pin, cx)))
                    .into_any_element(),
            );
        }
        Some(_) => {}
        None => buttons.push(theme::error(t!("raven.errors.not_pinned")).into_any_element()),
    }
    if !state.built().is_empty() {
        let raven = raven.clone();
        let blocked = removing || asking;
        buttons.push(
            button("raven-remove", ButtonKind::Secondary, t!("raven.build.remove"), blocked)
                .when(!blocked, |b| {
                    b.on_click(move |_, _, cx| raven.update(cx, Raven::ask_remove))
                })
                .into_any_element(),
        );
    }
    buttons
}

/// A build Raven does not run now: Usar or Eliminar.
fn build_row(
    raven: &Entity<Raven>,
    index: usize,
    built: &RavenBuilt,
    pinned: Option<&Commit>,
    busy: bool,
    last: bool,
) -> AnyElement {
    let origin = if pinned == Some(&built.commit) {
        t!("raven.builds.pinned")
    } else {
        t!("raven.builds.unpinned")
    };
    let size = built
        .size
        .map(|size| theme::muted(crate::format::bytes(size)).text_size(px(11.)));
    let (for_use, for_delete) = (
        (raven.clone(), built.commit.clone()),
        (raven.clone(), built.commit.clone()),
    );
    let actions = div()
        .flex()
        .gap_2()
        .child(
            button(
                ("raven-use", index),
                ButtonKind::Secondary,
                t!("raven.builds.use"),
                busy,
            )
            .when(!busy, |b| {
                b.on_click(move |_, _, cx| {
                    let (raven, commit) = &for_use;
                    raven.update(cx, |raven, cx| raven.use_build(commit, cx));
                })
            }),
        )
        .child(
            button(
                ("raven-delete", index),
                ButtonKind::Secondary,
                t!("raven.builds.delete"),
                busy,
            )
            .when(!busy, |b| {
                b.on_click(move |_, _, cx| {
                    let (raven, commit) = &for_delete;
                    raven.update(cx, |raven, cx| raven.ask_delete(commit, cx));
                })
            }),
        );
    theme::list_row(("raven-build-row", index), last)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(theme::mono().child(built.commit.short().to_owned()))
                .child(theme::muted(origin).text_size(px(11.)))
                .children(size),
        )
        .child(actions)
        .into_any_element()
}

/// What building `commit` downloads, from where and what it takes, with the player's yes or no;
/// a commit other than the pinned one also says it was not tried with decanter.
fn confirmation(raven: &Entity<Raven>, commit: &Commit, pinned: Option<&Commit>) -> AnyElement {
    let (yes, no) = (raven.clone(), raven.clone());
    let unpinned = (pinned != Some(commit)).then(|| theme::error(t!("raven.confirm.unpinned")));
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .border_1()
        .border_color(rgb(theme::ACCENT_GOLD))
        .rounded_md()
        .child(theme::h3(t!("raven.confirm.title")))
        .child(theme::mono().child(t!("raven.confirm.repo", repo = REPOSITORY)))
        .child(theme::mono().child(t!("raven.confirm.commit", commit = commit)))
        .child(div().child(SharedString::from(t!("raven.confirm.text"))))
        .child(
            div()
                .id("raven-confirm-agreement")
                .cursor_pointer()
                .text_color(rgb(theme::ACCENT_BLUE))
                .child(t!("raven.confirm.agreement"))
                .on_click(|_, _, _| {
                    if let Err(err) = crate::desktop::open(RELYING_PARTY_AGREEMENT) {
                        tracing::warn!(%err, "could not open Microsoft's Relying Party Agreement");
                    }
                }),
        )
        .children(unpinned)
        .child(
            div()
                .flex()
                .gap_2()
                .child(
                    button("raven-confirm", ButtonKind::Primary, t!("raven.confirm.yes"), false)
                        .on_click(move |_, _, cx| yes.update(cx, Raven::confirm_build)),
                )
                .child(
                    button("raven-confirm-no", ButtonKind::Secondary, t!("raven.confirm.no"), false)
                        .on_click(move |_, _, cx| no.update(cx, Raven::cancel_confirm)),
                ),
        )
        .into_any_element()
}

/// What downloading the nightly fetches, from where, what it takes, and that it changes every
/// night, with the player's yes or no.
fn nightly_confirmation(raven: &Entity<Raven>) -> AnyElement {
    let (yes, no) = (raven.clone(), raven.clone());
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .border_1()
        .border_color(rgb(theme::ACCENT_GOLD))
        .rounded_md()
        .child(theme::h3(t!("raven.nightly.confirm.title")))
        .child(theme::mono().child(t!("raven.confirm.repo", repo = REPOSITORY)))
        .child(div().child(SharedString::from(t!("raven.nightly.confirm.text"))))
        .child(theme::error(t!("raven.nightly.confirm.unstable")))
        .child(
            div()
                .flex()
                .gap_2()
                .child(
                    button(
                        "raven-confirm",
                        ButtonKind::Primary,
                        t!("raven.nightly.confirm.yes"),
                        false,
                    )
                    .on_click(move |_, _, cx| yes.update(cx, Raven::confirm_build)),
                )
                .child(
                    button("raven-confirm-no", ButtonKind::Secondary, t!("raven.confirm.no"), false)
                        .on_click(move |_, _, cx| no.update(cx, Raven::cancel_confirm)),
                ),
        )
        .into_any_element()
}

/// What removing takes away, with the size when it is measured.
fn remove_confirmation(raven: &Entity<Raven>, is_release: bool, size: u64) -> AnyElement {
    let (yes, no) = (raven.clone(), raven.clone());
    let body = match (is_release, size > 0) {
        (true, true) => t!(
            "raven.confirm_remove.nightly_body_size",
            size = crate::format::bytes(size)
        ),
        (true, false) => t!("raven.confirm_remove.nightly_body"),
        (false, true) => t!("raven.confirm_remove.body_size", size = crate::format::bytes(size)),
        (false, false) => t!("raven.confirm_remove.body"),
    };
    confirm_panel(
        "raven-confirm-remove",
        t!("raven.confirm_remove.title"),
        body,
        t!("raven.confirm_remove.confirm"),
        move |_, _, cx| yes.update(cx, Raven::remove_build),
        move |_, _, cx| no.update(cx, Raven::cancel_remove),
    )
    .into_any_element()
}

fn delete_confirmation(raven: &Entity<Raven>, commit: &Commit) -> AnyElement {
    let (yes, no) = (raven.clone(), raven.clone());
    confirm_panel(
        "raven-confirm-delete",
        t!("raven.confirm_delete.title"),
        t!("raven.confirm_delete.body", commit = commit.short()),
        t!("raven.confirm_delete.confirm", commit = commit.short()),
        move |_, _, cx| yes.update(cx, Raven::delete_build),
        move |_, _, cx| no.update(cx, Raven::cancel_delete),
    )
    .into_any_element()
}

fn progress(target: &RavenTarget, progress: Option<&Progress>) -> Div {
    let (line, fraction) = match target {
        RavenTarget::Build(commit) => {
            let (text, fraction) = progress.map_or_else(
                || (t!("raven.build.stage.starting"), None),
                |progress| runners::progress(Runner::Raven, progress),
            );
            (
                t!("raven.build.building", commit = commit.short(), stage = text),
                fraction,
            )
        }
        RavenTarget::Nightly => {
            let (text, fraction) = progress.map_or_else(|| (t!("raven.build.stage.starting"), None), nightly_progress);
            (t!("raven.nightly.downloading", stage = text), fraction)
        }
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(theme::muted(line))
        .child(progress_bar("raven-progress", fraction, 4.))
}

/// The nightly's download is one tarball, then its unpacking; nothing in it is built. The bar is
/// the build's, whose download stage counts the same bytes.
fn nightly_progress(progress: &Progress) -> (Cow<'static, str>, Option<f64>) {
    let (_, fraction) = runners::progress(Runner::Raven, progress);
    let text = match (&progress.stage, progress.total) {
        (Stage::Downloading, Some(total)) => t!(
            "raven.nightly.stage.downloading_total",
            received = crate::format::bytes(progress.received),
            total = crate::format::bytes(total)
        ),
        (Stage::Downloading, None) => t!(
            "raven.nightly.stage.downloading",
            received = crate::format::bytes(progress.received)
        ),
        (
            Stage::Unpacking
            | Stage::Verifying
            | Stage::Sources
            | Stage::Configuring
            | Stage::Compiling
            | Stage::Assembling,
            _,
        ) => t!("raven.build.stage.unpacking"),
    };
    (text, fraction)
}

impl RavenView {
    fn programs_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.raven.read(cx);
        let is_built = state.in_use_built().is_some() && !state.is_building() && !state.is_removing();
        let needs = if state.channel() == Some(RavenChannel::Release) {
            t!("raven.programs.needs_download")
        } else {
            t!("raven.programs.needs_build")
        };
        let profile_id = state.profile_id().cloned();
        let background = AppState::get(cx).background.read(cx);
        let count = state.programs().len();
        let rows: Vec<AnyElement> = state
            .programs()
            .iter()
            .enumerate()
            .map(|(index, program)| {
                let job = background.runs.get(&program.game_id).map(|job| job.read(cx));
                program_row(
                    &self.raven,
                    index,
                    program,
                    background.is_running(&program.game_id),
                    is_built,
                    &needs,
                    job,
                    profile_id.as_deref(),
                    state.is_installed(&program.game_id),
                    index + 1 == count,
                )
            })
            .collect();
        let notice = state.notice().map(|(lines, is_error)| {
            let lines = lines.iter().map(|line| div().child(SharedString::from(line)));
            if *is_error {
                theme::error("").children(lines)
            } else {
                theme::muted("").children(lines)
            }
        });
        let add = button("raven-add", ButtonKind::Secondary, t!("raven.programs.add"), false)
            .on_click(cx.listener(|this, _, _, cx| this.pick(cx)));
        let is_ready = state.installer().is_none() && is_built;
        let install = button(
            "raven-install",
            ButtonKind::Secondary,
            t!("raven.install.button"),
            !is_ready,
        )
        .when(is_ready, |b| {
            b.on_click(cx.listener(|this, _, _, cx| this.pick_installer(cx)))
        });
        let installer = state
            .installer()
            .map(|(path, grant)| installer_confirmation(&self.raven, path, grant, is_built));
        let installs: Vec<AnyElement> = state
            .installs()
            .iter()
            .enumerate()
            .map(|(index, pending)| {
                install_row(
                    &self.raven,
                    index,
                    pending,
                    background.is_running(&pending.id),
                    background.runs.get(&pending.id).map(|job| job.read(cx)),
                    profile_id.as_deref(),
                    index + 1 == state.installs().len(),
                )
            })
            .collect();
        let confirm_discard = state
            .confirming_discard()
            .and_then(|id| state.installs().iter().find(|pending| pending.id == id))
            .map(|pending| discard_confirmation(&self.raven, pending));
        let confirm_forget = state
            .confirming_forget()
            .and_then(|id| state.programs().iter().find(|program| program.game_id == id))
            .map(|program| forget_confirmation(&self.raven, program));
        theme::card()
            .p_4()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(theme::h3(t!("raven.programs.title")))
                    .child(div().flex().gap_2().child(install).child(add)),
            )
            .child(theme::muted(t!("raven.programs.drop_hint")))
            .children(notice)
            .children(installer)
            .children(confirm_discard)
            .children(confirm_forget)
            .when(!installs.is_empty(), |card| {
                card.child(theme::muted(t!("raven.install.title")))
                    .child(theme::card().children(installs))
            })
            .when(count == 0, |card| card.child(theme::empty(t!("raven.programs.empty"))))
            .when(count > 0, |card| card.child(theme::card().children(rows)))
            .into_any_element()
    }
}

/// The installer picked, what it may do with its folder, and the player's yes or no.
fn installer_confirmation(raven: &Entity<Raven>, path: &Path, grant: FolderGrant, is_built: bool) -> AnyElement {
    let (yes, no, chosen) = (raven.clone(), raven.clone(), raven.clone());
    let options = [FolderGrant::Read, FolderGrant::Write].map(|grant| {
        (
            SharedString::from(grant_value(Some(grant))),
            SharedString::from(grant_label(Some(grant))),
        )
    });
    let access = Select::new("raven-installer-grant", options, grant_value(Some(grant)))
        .style(SelectStyle::Small)
        .on_change(move |value, _, cx| {
            let grant = if value.as_ref() == "write" {
                FolderGrant::Write
            } else {
                FolderGrant::Read
            };
            chosen.update(cx, |raven, cx| raven.set_installer_grant(grant, cx));
        });
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .border_1()
        .border_color(rgb(theme::ACCENT_GOLD))
        .rounded_md()
        .child(theme::h3(t!("raven.install.confirm_title")))
        .child(theme::mono().child(path.display().to_string()))
        .child(div().child(t!("raven.install.confirm_text")))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(theme::muted(t!("raven.programs.folder_grant.label")))
                .child(access),
        )
        .child(theme::muted(t!("raven.install.access_hint")).text_size(px(11.)))
        .child(
            div()
                .flex()
                .gap_2()
                .child(
                    button(
                        "raven-installer-run",
                        ButtonKind::Primary,
                        t!("raven.install.run"),
                        !is_built,
                    )
                    .when(is_built, |b| {
                        b.on_click(move |_, _, cx| yes.update(cx, Raven::run_installer))
                    }),
                )
                .child(
                    button("raven-installer-no", ButtonKind::Secondary, t!("common.cancel"), false)
                        .on_click(move |_, _, cx| no.update(cx, Raven::cancel_installer)),
                ),
        )
        .into_any_element()
}

/// One installation: Detener while it runs; then each program found in its prefix to add, or that
/// there is none, its log, and deleting it.
fn install_row(
    raven: &Entity<Raven>,
    index: usize,
    pending: &Pending,
    is_running: bool,
    job: Option<&Job>,
    profile_id: Option<&str>,
    last: bool,
) -> AnyElement {
    let file = pending
        .installer
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut actions = div().flex().gap_2();
    if let Some(log) = job.and_then(|job| job.log_file.clone()) {
        actions = actions.child(open_button(
            ("raven-install-log", index),
            t!("raven.programs.open_log"),
            log,
        ));
    }
    if is_running {
        if let Some(profile) = profile_id {
            let (profile, id) = (profile.to_owned(), pending.id.clone());
            actions = actions.child(
                button(
                    ("raven-install-stop", index),
                    ButtonKind::Secondary,
                    t!("raven.programs.stop"),
                    false,
                )
                .on_click(move |_, _, cx| {
                    let background = AppState::get(cx).background.clone();
                    let (profile, id) = (profile.clone(), id.clone());
                    cx.spawn(async move |cx| crate::launch::stop(profile, id, background, cx).await)
                        .detach();
                }),
            );
        }
    } else {
        let (raven, id) = (raven.clone(), pending.id.clone());
        actions = actions.child(
            button(
                ("raven-install-delete", index),
                ButtonKind::Secondary,
                t!("raven.install.delete"),
                false,
            )
            .on_click(move |_, _, cx| raven.update(cx, |raven, cx| raven.ask_discard(&id, cx))),
        );
    }
    let state = if is_running {
        t!("raven.install.running")
    } else if pending.found.is_empty() {
        t!("raven.install.none")
    } else {
        t!("raven.install.choose")
    };
    let found = pending
        .found
        .iter()
        .filter(|_| !is_running)
        .enumerate()
        .map(|(choice, executable)| {
            let shown: PathBuf = executable
                .iter()
                .skip_while(|part| *part != "drive_c")
                .skip(1)
                .collect();
            let (raven, id, executable) = (raven.clone(), pending.id.clone(), executable.clone());
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    theme::mono()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.))
                        .child(shown.display().to_string()),
                )
                .child(
                    button(
                        SharedString::from(format!("raven-install-add-{index}-{choice}")),
                        ButtonKind::Secondary,
                        t!("raven.install.add"),
                        false,
                    )
                    .on_click(move |_, _, cx| {
                        raven.update(cx, |raven, cx| raven.adopt(&id, executable.clone(), cx));
                    }),
                )
        });
    theme::list_row(("raven-install", index), last)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().truncate().child(file))
                .child(theme::muted(state).text_size(px(11.)))
                .children(found),
        )
        .child(actions)
        .into_any_element()
}

fn discard_confirmation(raven: &Entity<Raven>, pending: &Pending) -> AnyElement {
    let (yes, no) = (raven.clone(), raven.clone());
    let file = pending.installer.file_name().unwrap_or_default().to_string_lossy();
    confirm_panel(
        "raven-confirm-discard",
        t!("raven.install.delete_title"),
        t!("raven.install.delete_body", file = file),
        t!("raven.install.delete"),
        move |_, _, cx| yes.update(cx, Raven::discard),
        move |_, _, cx| no.update(cx, Raven::cancel_discard),
    )
    .into_any_element()
}

fn forget_confirmation(raven: &Entity<Raven>, program: &InstalledGame) -> AnyElement {
    let (yes, no, id) = (raven.clone(), raven.clone(), program.game_id.clone());
    confirm_panel(
        "raven-confirm-forget",
        t!("raven.programs.forget_title"),
        t!("raven.programs.forget_body", name = program.name),
        t!("raven.programs.remove"),
        move |_, _, cx| yes.update(cx, |raven, cx| raven.remove_program(&id, cx)),
        move |_, _, cx| no.update(cx, Raven::cancel_forget),
    )
    .into_any_element()
}

/// One program: Ejecutar or Detener, Quitar, its run log, how much of its folder it may reach, and
/// the end of a run that failed.
#[expect(
    clippy::too_many_arguments,
    reason = "a row reads what the card already holds, rather than reading it again per row"
)]
fn program_row(
    raven: &Entity<Raven>,
    index: usize,
    program: &InstalledGame,
    is_running: bool,
    is_built: bool,
    needs: &str,
    job: Option<&Job>,
    profile_id: Option<&str>,
    is_installed: bool,
    last: bool,
) -> AnyElement {
    let path = program.launch_executable.clone().unwrap_or_default();
    let mut actions = div().flex().gap_2();
    match (profile_id, is_running) {
        (Some(profile), true) => {
            let (profile, id) = (profile.to_owned(), program.game_id.clone());
            actions = actions.child(
                button(
                    ("raven-stop", index),
                    ButtonKind::Secondary,
                    t!("raven.programs.stop"),
                    false,
                )
                .on_click(move |_, _, cx| {
                    let background = AppState::get(cx).background.clone();
                    let (profile, id) = (profile.clone(), id.clone());
                    cx.spawn(async move |cx| crate::launch::stop(profile, id, background, cx).await)
                        .detach();
                }),
            );
        }
        (Some(profile), false) => {
            let (profile, program) = (profile.to_owned(), program.clone());
            actions = actions.child(
                button(
                    ("raven-run", index),
                    ButtonKind::Primary,
                    t!("raven.programs.run"),
                    !is_built,
                )
                .when(is_built, |b| {
                    b.on_click(move |_, _, cx| {
                        let background = AppState::get(cx).background.clone();
                        let (profile, program) = (profile.clone(), program.clone());
                        tracing::info!(id = %program.game_id, "running a program with Raven");
                        cx.spawn(async move |cx| crate::launch::start(profile, program, background, cx).await)
                            .detach();
                    })
                }),
            );
        }
        (None, _) => {}
    }
    if let Some(log) = job.and_then(|job| job.log_file.clone()) {
        actions = actions.child(open_button(
            ("raven-run-log", index),
            t!("raven.programs.open_log"),
            log,
        ));
    }
    let id = program.game_id.clone();
    let remove = raven.clone();
    actions = actions.child(
        button(
            ("raven-forget", index),
            ButtonKind::Icon,
            t!("raven.programs.remove"),
            is_running,
        )
        .when(!is_running, |b| {
            b.on_click(move |_, _, cx| {
                remove.update(cx, |raven, cx| {
                    if is_installed {
                        raven.ask_forget(&id, cx);
                    } else {
                        raven.remove_program(&id, cx);
                    }
                });
            })
        }),
    );
    let failed =
        job.filter(|job| !job.stop_requested && !matches!(job.state, State::Running(_) | State::Exited(Some(0))));
    let output = failed.map(|job| {
        let skipped = job.lines.len().saturating_sub(SHOWN_RUN_LINES);
        theme::error("")
            .children(stop_reason(&job.lines).map(|reason| div().child(reason)))
            .child(div().child(t!("raven.programs.failed")))
            .child(
                theme::mono().text_size(px(11.)).children(
                    job.lines
                        .iter()
                        .skip(skipped)
                        .map(|line| div().truncate().child(line.clone())),
                ),
            )
    });
    div()
        .flex()
        .flex_col()
        .child(
            theme::list_row(("raven-program", index), last && output.is_none())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().child(program.name.clone()))
                        .child(theme::muted(path).text_size(px(11.)).truncate())
                        .child(if is_installed {
                            theme::muted(t!("raven.programs.installed")).text_size(px(11.))
                        } else {
                            folder_grant(raven, index, program, is_running)
                        }),
                )
                .when(!is_built && !is_running, |row| {
                    row.child(theme::muted(needs.to_owned()).text_size(px(11.)))
                })
                .child(actions),
        )
        .children(output.map(|output| div().px(px(18.)).pb_3().child(output)))
        .into_any_element()
}

/// Raven's sandbox keeps a program out of its executable's folder unless the player grants it here;
/// not changed while it runs, since the grant is given at its start.
fn folder_grant(raven: &Entity<Raven>, index: usize, program: &InstalledGame, is_running: bool) -> Div {
    let control = if is_running {
        theme::muted(grant_label(program.folder_grant))
            .text_size(px(11.))
            .into_any_element()
    } else {
        let options = [None, Some(FolderGrant::Read), Some(FolderGrant::Write)].map(|grant| {
            (
                SharedString::from(grant_value(grant)),
                SharedString::from(grant_label(grant)),
            )
        });
        let (raven, id) = (raven.clone(), program.game_id.clone());
        Select::new(
            ("raven-folder-grant", index),
            options,
            grant_value(program.folder_grant),
        )
        .style(SelectStyle::Small)
        .on_change(move |value, _, cx| {
            let grant = match value.as_ref() {
                "read" => Some(FolderGrant::Read),
                "write" => Some(FolderGrant::Write),
                _ => None,
            };
            raven.update(cx, |raven, cx| raven.set_folder_grant(&id, grant, cx));
        })
        .into_any_element()
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .mt_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(theme::muted(t!("raven.programs.folder_grant.label")).text_size(px(11.)))
                .child(control),
        )
        .child(theme::muted(t!("raven.programs.folder_grant.hint")).text_size(px(11.)))
}

const fn grant_value(grant: Option<FolderGrant>) -> &'static str {
    match grant {
        None => "none",
        Some(FolderGrant::Read) => "read",
        Some(FolderGrant::Write) => "write",
    }
}

fn grant_label(grant: Option<FolderGrant>) -> Cow<'static, str> {
    match grant {
        None => t!("raven.programs.folder_grant.none"),
        Some(FolderGrant::Read) => t!("raven.programs.folder_grant.read"),
        Some(FolderGrant::Write) => t!("raven.programs.folder_grant.write"),
    }
}

/// Raven's own last word on why a program stopped, put plainly, for the two ways it stops a program
/// it cannot serve: a Windows library it has no component for, or a function it does not answer.
/// A 32-bit program's function is named on its own line, before the `unimplemented native process
/// API` that ends the run and names none.
fn stop_reason(lines: &VecDeque<String>) -> Option<Cow<'static, str>> {
    lines.iter().rev().find_map(|line| {
        if let Some((_, module)) = line.split_once("raven: missing PE module: ") {
            return Some(t!("raven.programs.missing_module", module = module.trim()));
        }
        line.split_once("raven: unimplemented native API ")
            .or_else(|| line.split_once("raven: unimplemented native x86 API "))
            .map(|(_, api)| t!("raven.programs.missing_api", api = api.trim()))
    })
}

/// Hands a log file or a folder to the desktop's own opener.
fn open_button(id: impl Into<gpui::ElementId>, label: Cow<'static, str>, path: PathBuf) -> gpui::Stateful<Div> {
    button(id, ButtonKind::Secondary, label, false).on_click(move |_, _, _| {
        if let Err(err) = crate::desktop::open(&path) {
            tracing::warn!(path = %path.display(), %err, "could not open a Raven log or folder");
        }
    })
}
