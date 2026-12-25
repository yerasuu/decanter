//! What a provider downloaded, on its way to the import.

use core::mem;

/// A download's staging folder, which deletes itself when dropped: gigabytes, so never on the
/// thread that drops it, which is the UI's when the tab closes just as the download ends.
pub(super) struct Staged<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> Staged<T> {
    pub(super) const fn new(staging: T) -> Self {
        Self(Some(staging))
    }
}

impl<T: Send + 'static> Drop for Staged<T> {
    fn drop(&mut self) {
        let staging = self.0.take();
        // Without a runtime decanter is exiting, and the folder goes here and now.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => mem::drop(runtime.spawn_blocking(move || drop(staging))),
            Err(_) => drop(staging),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread::{self, ThreadId};
    use std::time::Duration;

    use super::*;

    struct Folder(mpsc::Sender<ThreadId>);

    impl Drop for Folder {
        fn drop(&mut self) {
            // Nobody listens once its test has failed.
            let _ = self.0.send(thread::current().id());
        }
    }

    #[tokio::test]
    async fn a_folder_is_deleted_off_the_thread_that_drops_it() -> Result<(), mpsc::RecvTimeoutError> {
        let (sender, deleted) = mpsc::channel();
        drop(Staged::new(Folder(sender)));
        assert_ne!(deleted.recv_timeout(Duration::from_secs(10))?, thread::current().id());
        Ok(())
    }

    #[test]
    fn a_folder_is_deleted_without_a_runtime_too() -> Result<(), mpsc::RecvTimeoutError> {
        let (sender, deleted) = mpsc::channel();
        drop(Staged::new(Folder(sender)));
        deleted.recv_timeout(Duration::from_secs(10)).map(drop)
    }
}
