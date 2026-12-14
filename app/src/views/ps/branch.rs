//! The Ports tab's card for psport's branch built on this machine ([`decanter_ps::os::windows::winbuild`]): the
//! branch's newest commit, the confirmation asked before building a commit the first time, the
//! build's progress and last lines, the failed build's log and its retry, and the builds in the
//! library to use or delete.

use decanter_core::runner::{Progress, Runner};
use decanter_ps::os::windows::winbuild::{self, Built, Commit, Head};
use gpui::{AnyElement, App, Div, Entity, SharedString, div, prelude::*, px, rgb};
use rust_i18n::t;

use crate::runners;
use crate::state::Ps;
use crate::theme;
use crate::views::settings::{self, Tab};
use crate::widgets::{ButtonKind, button, confirm_panel, progress_bar};

const TAMPERED: &str = "ps.branch.errors.tampered";
const PATH_TOO_LONG: &str = "ps.branch.errors.path_too_long";

pub fn card(ps: &Entity<Ps>, cx: &App) -> AnyElement {
    let state = ps.read(cx).branch();
    let selected = ps.read(cx).package().selected_build();
    let building = state.building();
    let busy = building.is_some();
    let deleting = state.is_deleting();
    let checking = state.is_checking();
    let toolchain = if winbuild::pins::package().is_none() {
        t!("ps.branch.toolchain.not_pinned")
    } else if state.is_toolchain_installed() {
        t!(
            "ps.branch.toolchain.installed",
            number = winbuild::pins::TOOLCHAIN.number
        )
    } else {
        t!("ps.branch.toolchain.missing", number = winbuild::pins::TOOLCHAIN.number)
    };
    let head = match state.head() {
        Some(Ok(head)) => Some(t!(
            "ps.branch.head",
            branch = head.branch,
            commit = head.commit.short(),
            remote = winbuild::git::REMOTE
        )),
        Some(Err(err)) => Some(t!("ps.branch.check_error", error = err)),
        None => None,
    };
    let checked_at = state
        .checked_at()
        .filter(|_| !checking)
        .map(|at| t!("ps.ports.checked_at", time = at.strftime("%H:%M").to_string()));
    let failed_log = state
        .failed()
        .filter(|_| !busy)
        .map(|failed| winbuild::log_path(&decanter_ps::paths::active(), &failed.commit));
    let retry = state.failed().map(|failed| &failed.commit);
    let tampered = state.error().is_some_and(|err| err.is_or_wraps(TAMPERED))
        || state
            .head()
            .is_some_and(|head| head.as_ref().is_err_and(|err| err.is_or_wraps(TAMPERED)));
    let path_too_long = state.error().is_some_and(|err| err.is_or_wraps(PATH_TOO_LONG));
    let built_head = state
        .head()
        .and_then(|head| head.as_ref().ok())
        .filter(|head| state.built().iter().any(|built| built.commit == head.commit));
    let can_build = state
        .head()
        .and_then(|head| head.as_ref().ok())
        .filter(|_| built_head.is_none() && state.confirming().is_none())
        .cloned();
    let progress = building.map(|head| progress(head, state.stage()));
    let lines = (busy && !state.lines().is_empty()).then(|| {
        theme::mono()
            .text_size(px(11.))
            .children(state.lines().iter().map(|line| div().truncate().child(line.clone())))
    });
    let count = state.built().len();
    let list = state
        .built()
        .iter()
        .enumerate()
        .map(|(index, built)| build_row(ps, index, built, selected, busy || deleting, index + 1 == count));

    theme::card()
        .p_4()
        .gap_2()
        .child(theme::h3(t!("ps.branch.title")))
        .child(theme::muted(t!("ps.branch.description")))
        .child(theme::muted(toolchain))
        .children(head.map(|head| div().child(SharedString::from(head))))
        .children(checked_at.map(theme::muted))
        .children(state.confirming().map(|head| confirmation(ps, head)))
        .children(state.confirming_delete().map(|commit| delete_confirmation(ps, commit)))
        .children(
            state
                .is_confirming_delete_toolchain()
                .then(|| delete_toolchain_confirmation(ps)),
        )
        .children(progress)
        .children(lines)
        .when(deleting, |card| card.child(theme::muted(t!("ps.branch.deleting"))))
        .children(state.error().map(theme::error))
        .children(failed_log.map(|path| super::ports::failed_log_link("ps-branch-failed-log", path)))
        .child(actions(
            ps,
            checking,
            can_build.filter(|_| !busy && !deleting),
            retry,
            busy,
            state.is_toolchain_installed() && !deleting,
        ))
        .when(tampered && !busy && !deleting, |card| {
            let ps = ps.clone();
            card.child(
                div().flex().child(
                    button(
                        "ps-branch-redownload-toolchain",
                        ButtonKind::Primary,
                        t!("ps.branch.redownload_toolchain"),
                        false,
                    )
                    .on_click(move |_, _, cx| ps.update(cx, Ps::branch_redownload_toolchain)),
                ),
            )
        })
        .when(path_too_long && !busy && !deleting, |card| {
            card.child(
                div().flex().child(
                    button(
                        "ps-branch-open-settings",
                        ButtonKind::Primary,
                        t!("ps.branch.open_settings"),
                        false,
                    )
                    .on_click(|_, _, cx| settings::open(Tab::Account, cx)),
                ),
            )
        })
        .when(count > 0, |card| card.child(theme::card().mt_2().children(list)))
        .into_any_element()
}

/// Consultar, Compilar (Reintentar for the commit that failed) or Detener, and Borrar la toolchain.
fn actions(
    ps: &Entity<Ps>,
    checking: bool,
    can_build: Option<Head>,
    failed: Option<&Commit>,
    busy: bool,
    has_toolchain: bool,
) -> Div {
    div()
        .flex()
        .gap_2()
        .mt_2()
        .child(
            button(
                "ps-branch-check",
                ButtonKind::Secondary,
                if checking {
                    t!("ps.ports.checking")
                } else {
                    t!("ps.branch.check")
                },
                checking,
            )
            .when(!checking, |b| {
                let ps = ps.clone();
                b.on_click(move |_, _, cx| ps.update(cx, Ps::branch_check))
            }),
        )
        .children(can_build.map(|head| {
            let ps = ps.clone();
            let label = if failed == Some(&head.commit) {
                t!("ps.branch.retry", commit = head.commit.short())
            } else {
                t!("ps.branch.build", commit = head.commit.short())
            };
            button("ps-branch-build", ButtonKind::Primary, label, false)
                .on_click(move |_, _, cx| ps.update(cx, |ps, cx| ps.branch_build(&head, cx)))
        }))
        .when(busy, |row| {
            let ps = ps.clone();
            row.child(
                button("ps-branch-stop", ButtonKind::Secondary, t!("ps.branch.stop"), false)
                    .on_click(move |_, _, cx| ps.update(cx, Ps::branch_stop)),
            )
        })
        .when(has_toolchain, |row| {
            let ps = ps.clone();
            row.child(
                button(
                    "ps-branch-delete-toolchain",
                    ButtonKind::Secondary,
                    t!("ps.branch.delete_toolchain"),
                    busy,
                )
                .when(!busy, |b| {
                    b.on_click(move |_, _, cx| ps.update(cx, Ps::branch_ask_delete_toolchain))
                }),
            )
        })
}

/// What will be built and what building means, with the owner's yes or no.
fn confirmation(ps: &Entity<Ps>, head: &Head) -> AnyElement {
    let (yes, no) = (ps.clone(), ps.clone());
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .border_1()
        .border_color(rgb(theme::ACCENT_GOLD))
        .rounded_md()
        .child(theme::h3(t!("ps.branch.confirm.title")))
        .child(theme::mono().child(t!("ps.branch.confirm.remote", remote = winbuild::git::REMOTE)))
        .child(theme::mono().child(t!("ps.branch.confirm.branch", branch = head.branch)))
        .child(theme::mono().child(t!("ps.branch.confirm.commit", commit = head.commit)))
        .child(div().child(SharedString::from(t!("ps.branch.confirm.text"))))
        .child(
            div()
                .flex()
                .gap_2()
                .child(
                    button(
                        "ps-branch-confirm",
                        ButtonKind::Primary,
                        t!("ps.branch.confirm.yes", commit = head.commit.short()),
                        false,
                    )
                    .on_click(move |_, _, cx| yes.update(cx, Ps::branch_confirm)),
                )
                .child(
                    button(
                        "ps-branch-cancel",
                        ButtonKind::Secondary,
                        t!("ps.branch.confirm.no"),
                        false,
                    )
                    .on_click(move |_, _, cx| no.update(cx, Ps::branch_cancel_confirm)),
                ),
        )
        .into_any_element()
}

fn delete_confirmation(ps: &Entity<Ps>, commit: &Commit) -> AnyElement {
    let (yes, no, target) = (ps.clone(), ps.clone(), commit.clone());
    confirm_panel(
        "ps-branch-confirm-delete",
        t!("ps.branch.confirm_delete.title"),
        t!("ps.branch.confirm_delete.body", commit = commit.short()),
        t!("ps.branch.confirm_delete.confirm", commit = commit.short()),
        move |_, _, cx| yes.update(cx, |ps, cx| ps.branch_delete(&target, cx)),
        move |_, _, cx| no.update(cx, Ps::branch_cancel_delete),
    )
    .into_any_element()
}

fn delete_toolchain_confirmation(ps: &Entity<Ps>) -> AnyElement {
    let (yes, no) = (ps.clone(), ps.clone());
    confirm_panel(
        "ps-branch-confirm-delete-toolchain",
        t!("ps.branch.confirm_delete_toolchain.title"),
        t!(
            "ps.branch.confirm_delete_toolchain.body",
            number = winbuild::pins::TOOLCHAIN.number
        ),
        t!("ps.branch.confirm_delete_toolchain.confirm"),
        move |_, _, cx| yes.update(cx, Ps::branch_delete_toolchain),
        move |_, _, cx| no.update(cx, Ps::branch_cancel_delete),
    )
    .into_any_element()
}

fn progress(head: &Head, stage: Option<&Progress>) -> AnyElement {
    let (text, fraction) = stage.map_or_else(
        || (t!("ps.branch.stage.starting"), None),
        |stage| runners::progress(Runner::Psport, stage),
    );
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(theme::muted(t!(
            "ps.branch.building",
            commit = head.commit.short(),
            stage = text
        )))
        .child(progress_bar("ps-branch-progress", fraction, 4.))
        .into_any_element()
}

fn build_row(
    ps: &Entity<Ps>,
    index: usize,
    built: &Built,
    selected: Option<&Commit>,
    busy: bool,
    last: bool,
) -> AnyElement {
    let is_selected = selected == Some(&built.commit);
    let date = i64::try_from(built.built_at)
        .ok()
        .and_then(|secs| jiff::Timestamp::from_second(secs).ok())
        .map(|at| {
            at.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default();
    let details = t!(
        "ps.branch.built",
        branch = built.branch,
        date = date,
        number = built.toolchain
    );
    let mut actions = div().flex().gap_2();
    if !is_selected {
        let (for_use, for_delete) = ((ps.clone(), built.commit.clone()), (ps.clone(), built.commit.clone()));
        actions = actions
            .child(
                button(
                    ("ps-branch-use", index),
                    ButtonKind::Secondary,
                    t!("ps.package.use"),
                    false,
                )
                .on_click(move |_, _, cx| {
                    let (ps, commit) = &for_use;
                    ps.update(cx, |ps, cx| ps.branch_use(commit, cx));
                }),
            )
            .child(
                button(
                    ("ps-branch-delete", index),
                    ButtonKind::Secondary,
                    t!("ps.package.delete"),
                    busy,
                )
                .when(!busy, |b| {
                    b.on_click(move |_, _, cx| {
                        let (ps, commit) = &for_delete;
                        ps.update(cx, |ps, cx| ps.branch_ask_delete(commit, cx));
                    })
                }),
            );
    }
    theme::list_row(("ps-branch-row", index), last)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(theme::mono().child(built.commit.short().to_owned()))
                .child(theme::muted(details).text_size(px(11.))),
        )
        .children(is_selected.then(|| theme::badge(t!("ps.package.badge_in_use"), true)))
        .child(actions)
        .into_any_element()
}
