//! The retention safety net: unresolved reports past `retention_days` and resolved ones past
//! `resolved_retention_days` go, with their attachments, and so do blobs and index entries nothing refers to any
//! more, and audit records past `audit_retention_days`. Stale transactions are recovered more often, since a lock
//! they hold blocks every upload.

use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan as _};

use crate::app::AppState;

const EVERY: Duration = Duration::from_hours(24);
const RECOVER_EVERY: Duration = Duration::from_mins(1);

fn cutoff_day(days: u32) -> Option<String> {
    Timestamp::now()
        .to_zoned_datetime(TimeZone::UTC)
        .date()
        .checked_sub(i64::from(days).days())
        .ok()
        .map(|day| day.strftime("%Y-%m-%d").to_string())
}

pub async fn run_once(state: &AppState) {
    let Some(unresolved_cutoff) = cutoff_day(state.config.retention_days) else {
        return;
    };
    let resolved_cutoff = match state.config.resolved_retention_days {
        0 => None,
        days => cutoff_day(days),
    };
    let today = crate::app::today();
    for (product, store) in state.stores.iter() {
        let product = product.name();
        match store
            .sweep(&today, &unresolved_cutoff, resolved_cutoff.as_deref())
            .await
        {
            Ok(swept) => {
                if swept.unresolved + swept.resolved > 0 {
                    state.index_cache.clear();
                }
                tracing::info!(
                    product,
                    unresolved = swept.unresolved,
                    resolved = swept.resolved,
                    attachments = swept.attachments,
                    orphans = swept.orphans,
                    repaired = swept.repaired,
                    "retention sweep"
                );
            }
            Err(error) => tracing::error!(product, %error, "retention sweep failed"),
        }
    }
    sweep_audit(state).await;
}

/// Also reports the logins and logouts left unrecorded since the last sweep, so a flood of them shows in the log.
async fn sweep_audit(state: &AppState) {
    let session_records_skipped = state.session_records.take_skipped();
    let days = u64::from(state.config.audit_retention_days);
    if days == 0 {
        tracing::info!(
            store = "accounts",
            session_records_skipped,
            "audit retention sweep: retention off"
        );
        return;
    }
    let cutoff = crate::store::current_minute().saturating_sub(days * 24 * 60);
    match state.accounts.store().sweep_audit(cutoff).await {
        Ok(deleted) => tracing::info!(
            store = "accounts",
            deleted,
            session_records_skipped,
            "audit retention sweep"
        ),
        Err(error) => tracing::error!(
            store = "accounts",
            %error,
            session_records_skipped,
            "audit retention sweep failed"
        ),
    }
}

pub async fn daily(state: AppState) {
    loop {
        run_once(&state).await;
        tokio::time::sleep(EVERY).await;
    }
}

pub async fn recover(state: AppState) {
    loop {
        tokio::time::sleep(RECOVER_EVERY).await;
        for (product, store) in state.stores.iter() {
            let product = product.name();
            match store.recover().await {
                Ok(0) => {}
                Ok(recovered) => tracing::warn!(product, recovered, "stale transactions recovered"),
                Err(error) => tracing::error!(product, %error, "transaction recovery failed"),
            }
        }
        // A `user` command that died mid-transaction leaves its locks in the accounts store too.
        match state.accounts.store().recover().await {
            Ok(0) => {}
            Ok(recovered) => tracing::warn!(store = "accounts", recovered, "stale transactions recovered"),
            Err(error) => tracing::error!(store = "accounts", %error, "transaction recovery failed"),
        }
    }
}
