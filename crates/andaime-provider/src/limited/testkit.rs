//! Pretend execution slots that say when they are taken and given back.

use crate::{SlotGuard, SlotSource};
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// A slot source whose guards count acquisitions, releases and how many are held now.
#[derive(Clone, Default)]
pub(super) struct SlotLog(Arc<Mutex<SlotState>>);

#[derive(Default)]
struct SlotState {
    active: u32,
    acquired: u32,
    released: u32,
}

impl SlotLog {
    pub(super) fn source(&self) -> Arc<dyn SlotSource> {
        Arc::new(LoggedSlots { log: self.clone() })
    }

    pub(super) fn counts(&self) -> (u32, u32, u32) {
        let s = self.0.lock().unwrap();
        (s.active, s.acquired, s.released)
    }
}

struct LoggedSlots {
    log: SlotLog,
}

#[async_trait]
impl SlotSource for LoggedSlots {
    async fn acquire(&self, _cancel: &CancellationToken) -> Option<Box<dyn SlotGuard>> {
        let mut s = self.log.0.lock().unwrap();
        s.active += 1;
        s.acquired += 1;
        drop(s);
        Some(Box::new(LoggedSlot { log: self.log.clone() }))
    }
}

struct LoggedSlot {
    log: SlotLog,
}

impl SlotGuard for LoggedSlot {}

impl Drop for LoggedSlot {
    fn drop(&mut self) {
        let mut s = self.log.0.lock().unwrap();
        s.active -= 1;
        s.released += 1;
    }
}

/// One slot, given once `free` fires; the request is withdrawn when `withdrawn` fires.
#[derive(Default)]
pub(super) struct OneSlot {
    pub(super) free: CancellationToken,
    pub(super) withdrawn: CancellationToken,
    pub(super) log: SlotLog,
}

#[async_trait]
impl SlotSource for OneSlot {
    async fn acquire(&self, cancel: &CancellationToken) -> Option<Box<dyn SlotGuard>> {
        self.free.cancelled().await;
        self.log.source().acquire(cancel).await
    }

    async fn withdrawn(&self) {
        self.withdrawn.cancelled().await;
    }
}
