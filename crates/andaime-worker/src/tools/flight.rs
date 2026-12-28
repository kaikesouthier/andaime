//! Work that is done once for everyone who asks for it at the same time.

use crate::sandbox::lock;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

type Running<T> = Arc<Mutex<HashMap<String, watch::Receiver<Option<T>>>>>;

/// The work under way, by what it is for.
#[derive(Debug)]
pub(crate) struct Flights<T> {
    running: Running<T>,
}

/// Waits for one piece of work. Letting go of it does not stop the work.
#[derive(Debug)]
pub(crate) struct Waiter<T>(watch::Receiver<Option<T>>);

impl<T> Default for Flights<T> {
    fn default() -> Self {
        Self { running: Arc::default() }
    }
}

impl<T: Clone + Send + Sync + 'static> Flights<T> {
    /// Joins the work for `key`, or starts it with `work` when none is under way. It goes on by
    /// itself, whoever still waits.
    pub(crate) fn join<F>(&self, key: &str, work: impl FnOnce() -> F) -> Waiter<T>
    where
        F: Future<Output = T> + Send + 'static,
    {
        let mut running = lock(&self.running);
        if let Some(result) = running.get(key) {
            return Waiter(result.clone());
        }
        let (tell, result) = watch::channel(None);
        running.insert(key.to_owned(), result.clone());
        drop(running);
        let landing = Landing { running: Arc::clone(&self.running), key: key.to_owned() };
        let work = work();
        tokio::spawn(async move {
            let done = work.await;
            // Before the result is out: who comes after it starts anew.
            drop(landing);
            tell.send_replace(Some(done));
        });
        Waiter(result)
    }
}

impl<T: Clone> Waiter<T> {
    /// The work's result, or `None` if it ended without one (it panicked, or the worker stops).
    pub(crate) async fn done(mut self) -> Option<T> {
        self.0.wait_for(Option::is_some).await.ok().and_then(|result| result.clone())
    }
}

/// Takes the work off the list when it ends, however it does.
struct Landing<T> {
    running: Running<T>,
    key: String,
}

impl<T> Drop for Landing<T> {
    fn drop(&mut self) {
        lock(&self.running).remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::sync::Semaphore;

    #[tokio::test]
    async fn everyone_who_asks_meanwhile_shares_one_run() {
        let flights: Flights<u32> = Flights::default();
        let (runs, go) = (Arc::new(AtomicU32::new(0)), Arc::new(Semaphore::new(0)));
        let work = || {
            let (runs, go) = (Arc::clone(&runs), Arc::clone(&go));
            async move {
                go.acquire().await.unwrap().forget();
                runs.fetch_add(1, Ordering::SeqCst) + 1
            }
        };
        let (a, b, other) = (flights.join("a", work), flights.join("a", work), flights.join("b", work));
        // The first asker goes away; the work does not.
        drop(a);
        go.add_permits(2);
        let (b, other) = tokio::join!(b.done(), other.done());
        assert_eq!(b.unwrap() + other.unwrap(), 3, "two runs in all");
        // Done and gone: asking again runs again.
        let again = flights.join("a", work);
        go.add_permits(1);
        assert_eq!(again.done().await, Some(3));
    }

    #[tokio::test]
    async fn work_that_panics_is_not_waited_for_for_ever() {
        let flights: Flights<u32> = Flights::default();
        let failed = flights.join("a", || async { panic!("expected by this test") });
        assert_eq!(failed.done().await, None);
        assert_eq!(flights.join("a", || async { 7 }).done().await, Some(7));
    }
}
