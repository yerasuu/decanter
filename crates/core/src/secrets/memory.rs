//! Secrets in this process's memory, so that a test never reads or writes the user's own keyring.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Once, PoisonError};

use super::Secret;
use super::store::{Backend, BackendKind, Failure};

#[derive(Default)]
struct Memory(Mutex<HashMap<String, Secret>>);

/// Makes the store of this process an empty one in memory; what is in it stays on a later call,
/// since the tests of one binary share it.
#[inline]
pub fn use_memory() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| super::store().install(Arc::new(Memory::default())));
}

impl Backend for Memory {
    fn kind(&self) -> BackendKind {
        BackendKind::Native
    }

    fn get(&self, entry: &str) -> Result<Option<Secret>, Failure> {
        let entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(entries.get(entry).map(|found| Secret::from(found.expose().to_owned())))
    }

    fn put(&self, entry: &str, secret: &Secret) -> Result<(), Failure> {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        entries.insert(entry.to_owned(), Secret::from(secret.expose().to_owned()));
        Ok(())
    }

    fn delete(&self, entry: &str) -> Result<(), Failure> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).remove(entry);
        Ok(())
    }
}
