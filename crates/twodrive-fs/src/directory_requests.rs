use fuser::{ReplyEntry, ReplyOpen};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// FUSE directory replies that are waiting on remote metadata.
#[derive(Clone, Default)]
pub struct DirectoryRequests(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    paused: bool,
    pending: HashMap<u64, DirectoryReply>,
}

pub(crate) enum DirectoryReply {
    Lookup(ReplyEntry),
    Open(ReplyOpen),
}

impl DirectoryReply {
    fn retry(self) {
        match self {
            Self::Lookup(reply) => reply.error(libc::EAGAIN),
            Self::Open(reply) => reply.error(libc::EAGAIN),
        }
    }
}

pub(crate) struct PendingDirectoryRequest {
    requests: DirectoryRequests,
    id: u64,
}

impl DirectoryRequests {
    pub(crate) fn register(
        &self,
        id: u64,
        reply: DirectoryReply,
    ) -> Option<PendingDirectoryRequest> {
        let mut state = self.0.lock().unwrap();
        if state.paused {
            reply.retry();
            return None;
        }
        state.pending.insert(id, reply);
        Some(PendingDirectoryRequest {
            requests: self.clone(),
            id,
        })
    }

    /// Release kernel waiters before the process that would reply can freeze.
    /// The remote operation may still finish and refresh the metadata cache.
    pub fn prepare_for_sleep(&self) -> usize {
        let mut state = self.0.lock().unwrap();
        state.paused = true;
        let count = state.pending.len();
        for (_, reply) in state.pending.drain() {
            reply.retry();
        }
        count
    }

    pub fn resume(&self) {
        self.0.lock().unwrap().paused = false;
    }
}

impl PendingDirectoryRequest {
    pub(crate) fn waiting(&self) -> bool {
        self.requests
            .0
            .lock()
            .unwrap()
            .pending
            .contains_key(&self.id)
    }

    pub(crate) fn complete(self, send: impl FnOnce(DirectoryReply)) {
        let mut state = self.requests.0.lock().unwrap();
        if let Some(reply) = state.pending.remove(&self.id) {
            // Sleep preparation must wait for the reply to reach the kernel
            // even when a worker wins the race to complete the request.
            send(reply);
        }
    }
}

impl Drop for PendingDirectoryRequest {
    fn drop(&mut self) {
        let mut state = self
            .requests
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Dropping a live fuser reply sends EIO if a worker never completes.
        drop(state.pending.remove(&self.id));
    }
}
