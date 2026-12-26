//! Serialize fetch preparation per local file. The provider and digest reads
//! must not hold the mutex used to admit or cancel unrelated requests.
use std::collections::HashSet;
use std::sync::{
    Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

// The CFAPI adapter admits up to 32 callbacks. Bound simultaneous whole-file
// downloads separately and recheck its atomic cancellation flag while queued.
const MAX_OPENING: usize = 4;
const CANCEL_POLL: Duration = Duration::from_millis(25);

#[derive(Default)]
pub(crate) struct Downloads {
    opening: Mutex<HashSet<String>>,
    ready: Condvar,
}

pub(crate) struct Permit<'a> {
    downloads: &'a Downloads,
    id: &'a str,
}

impl Downloads {
    pub(crate) fn acquire<'a>(
        &'a self,
        id: &'a str,
        cancelled: &AtomicBool,
    ) -> Result<Permit<'a>, &'static str> {
        let mut active = self
            .opening
            .lock()
            .map_err(|_| "native download gate poisoned")?;
        loop {
            if cancelled.load(Ordering::SeqCst) {
                return Err("native read cancelled");
            }
            if active.len() < MAX_OPENING && !active.contains(id) {
                active.insert(id.to_owned());
                return Ok(Permit {
                    downloads: self,
                    id,
                });
            }
            (active, _) = self
                .ready
                .wait_timeout(active, CANCEL_POLL)
                .map_err(|_| "native download gate poisoned")?;
        }
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.downloads.opening.lock() {
            active.remove(self.id);
            self.downloads.ready.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn slow_file_does_not_hold_other_files_or_cancelled_waiters() {
        let downloads = Downloads::default();
        let cancelled = AtomicBool::new(false);
        let slow = downloads.acquire("slow", &cancelled).unwrap();
        thread::scope(|scope| {
            let (ready, observed) = mpsc::channel();
            let (done, completed) = mpsc::channel();
            let other = &downloads;
            let cancel = &cancelled;
            scope.spawn(move || {
                ready.send(()).unwrap();
                let result = other.acquire("slow", cancel);
                let _ = done.send(result.is_err());
            });
            observed.recv().unwrap();
            assert!(completed.recv_timeout(Duration::from_millis(50)).is_err());
            cancelled.store(true, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel();
            scope.spawn(move || {
                let permit = other.acquire("different", &AtomicBool::new(false)).unwrap();
                let _ = tx.send(());
                drop(permit);
            });
            let aborted = completed.recv_timeout(Duration::from_secs(2));
            let independent = rx.recv_timeout(Duration::from_secs(2));
            // Always release the slow owner before asserting, even on failure.
            drop(slow);
            assert_eq!((aborted, independent), (Ok(true), Ok(())));
        });
        assert!(downloads.acquire("slow", &cancelled).is_err());
        cancelled.store(false, Ordering::SeqCst);
        assert!(downloads.acquire("slow", &cancelled).is_ok());
    }

    #[test]
    fn saturated_readers_release_a_cancelled_waiter_before_any_download_finishes() {
        let downloads = Downloads::default();
        let cancelled = AtomicBool::new(false);
        let ids: Vec<_> = (0..MAX_OPENING).map(|i| i.to_string()).collect();
        let active: Vec<_> = ids
            .iter()
            .map(|id| downloads.acquire(id, &cancelled).unwrap())
            .collect();
        thread::scope(|scope| {
            let (send, recv) = mpsc::channel();
            let other = &downloads;
            let cancel = &cancelled;
            scope.spawn(move || {
                let _ = send.send(other.acquire("extra", cancel).is_err());
            });
            assert!(recv.recv_timeout(Duration::from_millis(50)).is_err());
            cancelled.store(true, Ordering::SeqCst);
            let result = recv.recv_timeout(Duration::from_secs(2));
            drop(active);
            assert_eq!(result, Ok(true));
        });
        assert!(downloads.opening.lock().unwrap().is_empty());
    }
}
