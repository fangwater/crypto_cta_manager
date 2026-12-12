use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, RwLock};

/// Reject duplicate JSON keys before a map can silently drop a target or credential.
pub(super) fn distinct_map<'de, D, V>(de: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: serde::Deserialize<'de>,
{
    struct Unique<V>(std::marker::PhantomData<V>);
    impl<'de, V: serde::Deserialize<'de>> serde::de::Visitor<'de> for Unique<V> {
        type Value = BTreeMap<String, V>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object with unique keys")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if values.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate map key"));
                }
            }
            Ok(values)
        }
    }
    de.deserialize_map(Unique(std::marker::PhantomData))
}

/// Updates share a catalog read lease and hold every affected strategy lock
/// through authorization, queueing and every account write.
/// Catalog/binding edits take the write lease so a stop cannot be followed by an
/// in-flight publish using its former shares. No strategy waiter holds a lease.
#[derive(Clone, Default)]
pub(super) struct PublicationLocks {
    strategies: Arc<Mutex<HashMap<String, VecDeque<Arc<Notify>>>>>,
}

struct Reservation {
    locks: PublicationLocks,
    names: BTreeSet<String>,
    wake: Arc<Notify>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // This also handles a disconnected client in the middle of a queue.
        let mut queues = self
            .locks
            .strategies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for name in &self.names {
            let queue = queues.get_mut(name).expect("registered publication");
            if Arc::ptr_eq(&queue[0], &self.wake) {
                queue.pop_front();
                if let Some(next) = queue.front() {
                    next.notify_one();
                } else {
                    queues.remove(name);
                }
            } else {
                queue.retain(|ticket| !Arc::ptr_eq(ticket, &self.wake));
            }
        }
    }
}

impl PublicationLocks {
    /// Register on every FIFO at once. If A is busy, an earlier [A,B] must
    /// still precede a later B; taking sorted locks one at a time loses that
    /// ordering. All dependencies point to older tickets, never to each other.
    async fn reserve(&self, names: &BTreeSet<String>) -> Reservation {
        let ticket = Reservation {
            locks: self.clone(),
            names: names.clone(),
            wake: Arc::new(Notify::new()),
        };
        {
            let mut queues = self.strategies.lock().unwrap_or_else(|e| e.into_inner());
            for name in names {
                queues
                    .entry(name.clone())
                    .or_default()
                    .push_back(ticket.wake.clone());
            }
        }
        loop {
            let ready = {
                let queues = self.strategies.lock().unwrap_or_else(|e| e.into_inner());
                names
                    .iter()
                    .all(|name| Arc::ptr_eq(&queues[name][0], &ticket.wake))
            };
            if ready {
                return ticket;
            }
            ticket.wake.notified().await;
        }
    }

    /// Queued clients are cancellable and never hold a configuration lease.
    pub(super) async fn run_available<T: Send + 'static>(
        &self,
        configuration: Arc<RwLock<()>>,
        names: &BTreeSet<String>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<Result<T, tokio::task::JoinError>> {
        let reservation = self.reserve(names).await;
        let configuration_guard = configuration.try_read_owned().ok()?;
        Some(
            tokio::spawn(async move {
                let _reservation = reservation;
                let _configuration_guard = configuration_guard;
                work.await
            })
            .await,
        )
    }

    #[cfg(test)]
    pub(super) async fn run<T: Send + 'static>(
        &self,
        configuration: Arc<RwLock<()>>,
        strategy: &str,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        let strategy_guard = self.reserve(&BTreeSet::from([strategy.to_owned()])).await;
        let configuration_guard = configuration.read_owned().await;
        // Waiting HTTP requests remain cancellable. Once admitted, keep the
        // complete publish and both guards alive even if the client disconnects.
        // This is process-local completion, not a durable queue across restarts.
        tokio::spawn(async move {
            let _strategy_guard = strategy_guard;
            let _configuration_guard = configuration_guard;
            work.await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::Poll;
    use tokio::sync::oneshot;
    use tokio::time::{Duration, timeout};

    async fn pending<T>(mut future: Pin<&mut impl Future<Output = T>>) {
        assert!(
            std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx)))
                .await
                .is_pending()
        );
    }

    async fn finish<T>(future: impl Future<Output = T>) -> T {
        timeout(Duration::from_secs(5), future).await.unwrap()
    }

    #[tokio::test]
    async fn batch_holds_all_names_through_disconnect_and_does_not_block_disjoint_updates() {
        let locks = PublicationLocks::default();
        let lease = Arc::new(RwLock::new(()));
        let pair = BTreeSet::from(["b".to_string(), "a".to_string()]);
        let b = BTreeSet::from(["b".to_string()]);
        let other = BTreeSet::from(["c".to_string()]);
        let (release, wait) = oneshot::channel();
        let (started, entered) = oneshot::channel();
        let mut batch = Box::pin(locks.run_available(lease.clone(), &pair, async move {
            started.send(()).unwrap();
            wait.await.unwrap();
        }));
        pending(batch.as_mut()).await;
        finish(entered).await.unwrap();
        drop(batch);
        let mut single = Box::pin(locks.run_available(lease.clone(), &b, async { 1 }));
        pending(single.as_mut()).await;
        let mut overlap = Box::pin(locks.run_available(lease.clone(), &pair, async { 2 }));
        pending(overlap.as_mut()).await;
        assert_eq!(
            finish(locks.run_available(lease.clone(), &other, async { 3 }))
                .await
                .unwrap()
                .unwrap(),
            3
        );
        assert!(lease.try_write().is_err());
        release.send(()).unwrap();
        assert_eq!(finish(single).await.unwrap().unwrap(), 1);
        assert_eq!(finish(overlap).await.unwrap().unwrap(), 2);
        let _editing = lease.write().await;
        assert!(
            finish(locks.run_available(lease.clone(), &pair, async { unreachable!() }))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn batch_cancelled_while_waiting_for_later_name_releases_earlier_name_and_lease() {
        let locks = PublicationLocks::default();
        let lease = Arc::new(RwLock::new(()));
        let pair = BTreeSet::from(["a".to_string(), "b".to_string()]);
        let b = locks.reserve(&BTreeSet::from(["b".into()])).await;
        let mut batch =
            Box::pin(locks.run_available(lease.clone(), &pair, async { unreachable!() }));
        pending(batch.as_mut()).await;
        assert!(lease.try_write().is_ok());
        drop(batch);
        finish(locks.run_available(lease.clone(), &BTreeSet::from(["a".to_string()]), async {}))
            .await
            .unwrap()
            .unwrap();
        drop(b);
    }

    #[tokio::test]
    async fn waiting_batch_precedes_a_later_single_even_on_its_other_member() {
        let locks = PublicationLocks::default();
        let a = locks.reserve(&BTreeSet::from(["a".into()])).await;
        let names = BTreeSet::from(["a".into(), "b".into()]);
        let b = BTreeSet::from(["b".into()]);
        let mut pair = Box::pin(locks.reserve(&names));
        pending(pair.as_mut()).await;
        let mut later = Box::pin(locks.reserve(&b));
        pending(later.as_mut()).await;
        drop(a);
        let held = finish(pair).await;
        pending(later.as_mut()).await;
        drop(held);
        drop(finish(later).await);
        assert!(locks.strategies.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn slow_strategy_does_not_block_another_strategy() {
        let locks = PublicationLocks::default();
        let configuration = Arc::new(RwLock::new(()));
        let (release, wait) = oneshot::channel();
        let (started, entered) = oneshot::channel();
        let mut slow = Box::pin(locks.run(configuration.clone(), "slow", async move {
            started.send(()).unwrap();
            wait.await.unwrap();
            1
        }));
        pending(slow.as_mut()).await;
        finish(entered).await.unwrap();
        assert_eq!(
            finish(locks.run(configuration, "fast", async { 2 }))
                .await
                .unwrap(),
            2
        );
        release.send(()).unwrap();
        assert_eq!(finish(slow).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn same_strategy_updates_keep_order_through_all_account_writes() {
        let locks = PublicationLocks::default();
        let configuration = Arc::new(RwLock::new(()));
        let writes = Arc::new(Mutex::new(Vec::new()));
        let first_writes = writes.clone();
        let (release, wait) = oneshot::channel();
        let (started, entered) = oneshot::channel();
        let mut first = Box::pin(locks.run(configuration.clone(), "same", async move {
            first_writes.lock().unwrap().push((1, "account-a"));
            started.send(()).unwrap();
            wait.await.unwrap();
            first_writes.lock().unwrap().push((1, "account-b"));
        }));
        pending(first.as_mut()).await;
        finish(entered).await.unwrap();
        let second_writes = writes.clone();
        let mut second = Box::pin(locks.run(configuration, "same", async move {
            second_writes
                .lock()
                .unwrap()
                .extend([(2, "account-a"), (2, "account-b")]);
        }));
        pending(second.as_mut()).await;
        release.send(()).unwrap();
        finish(first).await.unwrap();
        finish(second).await.unwrap();
        assert_eq!(
            *writes.lock().unwrap(),
            [
                (1, "account-a"),
                (1, "account-b"),
                (2, "account-a"),
                (2, "account-b")
            ]
        );
    }

    #[tokio::test]
    async fn disconnect_keeps_admitted_publish_and_excludes_configuration_changes() {
        let locks = PublicationLocks::default();
        let configuration = Arc::new(RwLock::new(()));
        let (release, wait) = oneshot::channel();
        let (started, entered) = oneshot::channel();
        let (completed, completion) = oneshot::channel();
        let mut request = Box::pin(locks.run(configuration.clone(), "same", async move {
            started.send(()).unwrap();
            wait.await.unwrap();
            completed.send(()).unwrap();
        }));
        pending(request.as_mut()).await;
        finish(entered).await.unwrap();
        drop(request);
        let mut stop = Box::pin(configuration.write());
        pending(stop.as_mut()).await;
        let mut next = Box::pin(locks.run(configuration.clone(), "same", async {}));
        pending(next.as_mut()).await;
        release.send(()).unwrap();
        finish(completion).await.unwrap();
        let stop_guard = finish(stop).await;
        // Same-strategy waiters must not hold a read lease ahead of the stop.
        pending(next.as_mut()).await;
        drop(stop_guard);
        finish(next).await.unwrap();
    }

    #[tokio::test]
    async fn disconnected_waiter_never_publishes_later() {
        let locks = PublicationLocks::default();
        let configuration = Arc::new(RwLock::new(()));
        let editing = configuration.write().await;
        let (sent, received) = oneshot::channel();
        let mut waiting = Box::pin(locks.run(configuration.clone(), "waiting", async move {
            sent.send(()).unwrap();
        }));
        pending(waiting.as_mut()).await;
        drop(waiting);
        drop(editing);
        assert!(finish(received).await.is_err());
        finish(locks.run(configuration, "waiting", async {}))
            .await
            .unwrap();
        assert!(locks.strategies.lock().unwrap().is_empty());
    }
}
