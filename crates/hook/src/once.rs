//! Kept apart from the Win32 calls so that its test runs on any host
//! (`rustc --test crates/hook/src/once.rs`).

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

/// Runs `write` for `key` unless an earlier call for it returned true.
pub(crate) fn once(done: &Mutex<BTreeSet<String>>, key: &str, write: impl FnOnce() -> bool) {
    let mut done = done.lock().unwrap_or_else(PoisonError::into_inner);
    if !done.contains(key) && write() {
        done.insert(key.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_written_once_unless_the_write_fails() {
        let done = Mutex::new(BTreeSet::new());
        let mut writes = 0;
        for succeeds in [false, true, true] {
            once(&done, "first", || {
                writes += 1;
                succeeds
            });
        }
        assert_eq!(writes, 2);
    }
}
