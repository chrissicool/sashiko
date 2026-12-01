// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A bound on how many expensive git commands run at once across all
//! reviews. The daemon owns it; its workers ask for slots over their stdio
//! link, and a worker that dies gives its slots back with its pipe.

use anyhow::{Result, anyhow};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

enum Source {
    Local(Arc<Semaphore>),
    Daemon,
}

static SOURCE: OnceLock<Source> = OnceLock::new();

static PENDING: OnceLock<Mutex<HashMap<u64, oneshot::Sender<()>>>> = OnceLock::new();

pub fn default_limit() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

pub fn init_local(limit: Option<usize>) {
    let limit = limit.unwrap_or_else(default_limit).max(1);
    let _ = SOURCE.set(Source::Local(Arc::new(Semaphore::new(limit))));
}

pub fn init_daemon() {
    let _ = SOURCE.set(Source::Daemon);
}

fn source() -> &'static Source {
    SOURCE.get_or_init(|| Source::Local(Arc::new(Semaphore::new(default_limit()))))
}

pub fn local_semaphore() -> Option<Arc<Semaphore>> {
    match source() {
        Source::Local(semaphore) => Some(semaphore.clone()),
        Source::Daemon => None,
    }
}

struct GitSlot {
    _inner: SlotInner,
}

enum SlotInner {
    Local(#[allow(dead_code)] OwnedSemaphorePermit),
    Daemon(u64),
    /// The link to the daemon is gone and the worker is about to stop.
    Unbounded,
}

impl Drop for SlotInner {
    fn drop(&mut self) {
        if let SlotInner::Daemon(tx_id) = *self {
            let line = release_envelope(tx_id).to_string();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = crate::ai::ipc_writer().write_line(&line).await;
                });
            }
        }
    }
}

tokio::task_local! {
    /// Set while the current future holds a git slot.
    static HOLDING: ();
}

/// Builds the future with `work` once a git slot is held and runs it while
/// holding the slot. The future is built only then because some start their
/// command when they are created, not when first polled: tokio's
/// `Command::output()` spawns the child at once. The work must not ask for
/// another slot: once every slot is held by work waiting for a second one,
/// no git command runs again, so a nested request fails instead of waiting.
pub async fn with_slot<W, F>(work: W) -> Result<F::Output>
where
    W: FnOnce() -> F,
    F: Future,
{
    if HOLDING.try_with(|_| ()).is_ok() {
        debug_assert!(false, "nested git slot request");
        return Err(anyhow!("nested git slot request"));
    }
    let _slot = acquire().await?;
    Ok(HOLDING.scope((), work()).await)
}

async fn acquire() -> Result<GitSlot> {
    let inner = match source() {
        Source::Local(semaphore) => SlotInner::Local(
            semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| anyhow!("git slot limiter closed"))?,
        ),
        Source::Daemon => acquire_from_daemon().await,
    };
    Ok(GitSlot { _inner: inner })
}

async fn acquire_from_daemon() -> SlotInner {
    let registry = crate::ai::ipc_registry();
    if registry.is_closed() {
        return SlotInner::Unbounded;
    }
    crate::ai::ensure_stdin_reader();

    let tx_id = registry.next_id();
    let (tx, rx) = oneshot::channel();
    pending().lock().unwrap().insert(tx_id, tx);
    // The reader may have cleared the pending grants since the check above.
    if registry.is_closed() {
        pending().lock().unwrap().remove(&tx_id);
        return SlotInner::Unbounded;
    }

    let line = acquire_envelope(tx_id).to_string();
    if crate::ai::ipc_writer().write_line(&line).await.is_err() {
        pending().lock().unwrap().remove(&tx_id);
        return SlotInner::Unbounded;
    }
    match rx.await {
        Ok(()) => SlotInner::Daemon(tx_id),
        Err(_) => SlotInner::Unbounded,
    }
}

fn pending() -> &'static Mutex<HashMap<u64, oneshot::Sender<()>>> {
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn granted(tx_id: u64) {
    if let Some(tx) = pending().lock().unwrap().remove(&tx_id) {
        let _ = tx.send(());
    }
}

pub(crate) fn abort_pending() {
    pending().lock().unwrap().clear();
}

pub(crate) fn acquire_envelope(tx_id: u64) -> serde_json::Value {
    serde_json::json!({ "type": "git_acquire", "tx_id": tx_id, "payload": null })
}

pub(crate) fn release_envelope(tx_id: u64) -> serde_json::Value {
    serde_json::json!({ "type": "git_release", "tx_id": tx_id, "payload": null })
}

pub fn granted_envelope(tx_id: u64) -> serde_json::Value {
    serde_json::json!({ "type": "git_granted", "tx_id": tx_id, "payload": null })
}

/// The slots one worker holds, kept in the daemon's read loop for it.
#[derive(Clone, Default)]
pub struct WorkerSlots {
    held: Arc<Mutex<HashMap<u64, OwnedSemaphorePermit>>>,
}

impl WorkerSlots {
    pub async fn acquire(&self, semaphore: Arc<Semaphore>, tx_id: u64) -> Result<()> {
        let permit = semaphore
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("git slot limiter closed"))?;
        self.held.lock().unwrap().insert(tx_id, permit);
        Ok(())
    }

    pub fn release(&self, tx_id: u64) {
        self.held.lock().unwrap().remove(&tx_id);
    }

    #[cfg(test)]
    fn held(&self) -> usize {
        self.held.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_worker_slots_hold_a_permit_until_released() {
        let semaphore = Arc::new(Semaphore::new(1));
        let slots = WorkerSlots::default();

        slots.acquire(semaphore.clone(), 7).await.unwrap();
        assert_eq!(semaphore.available_permits(), 0);
        assert_eq!(slots.held(), 1);

        slots.release(7);
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn test_worker_slots_give_everything_back_when_dropped() {
        let semaphore = Arc::new(Semaphore::new(2));
        let slots = WorkerSlots::default();
        slots.acquire(semaphore.clone(), 1).await.unwrap();
        slots.acquire(semaphore.clone(), 2).await.unwrap();
        assert_eq!(semaphore.available_permits(), 0);

        drop(slots);
        assert_eq!(semaphore.available_permits(), 2);
    }

    #[test]
    fn test_envelopes_name_the_transaction() {
        assert_eq!(acquire_envelope(3)["type"], "git_acquire");
        assert_eq!(release_envelope(3)["tx_id"], 3);
        assert_eq!(granted_envelope(3)["type"], "git_granted");
    }

    #[tokio::test]
    #[cfg_attr(debug_assertions, should_panic(expected = "nested git slot request"))]
    async fn test_a_nested_slot_request_fails() {
        init_local(None);
        let nested = with_slot(|| with_slot(|| async {})).await.unwrap();
        assert!(nested.is_err());
    }

    #[test]
    fn test_a_grant_wakes_the_waiting_request() {
        let (tx, mut rx) = oneshot::channel();
        pending().lock().unwrap().insert(9_000_001, tx);
        granted(9_000_001);
        assert!(rx.try_recv().is_ok());
    }
}
