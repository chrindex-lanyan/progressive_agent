//! Session-scoped lifecycle fences for staged single-session image uploads.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

use crate::image_uploads;
use crate::wire::{self, RpcError};

#[derive(Default)]
struct State {
    image_uploads: image_uploads::Registry,
    fences: BTreeMap<Uuid, usize>,
}

pub(crate) struct HistoryAccess {
    state: Mutex<State>,
    image_upload_changed: tokio::sync::Notify,
    image_upload_sweeper: std::sync::atomic::AtomicBool,
    pub(crate) workbench_route: OnceLock<Uuid>,
}

impl Default for HistoryAccess {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            image_upload_changed: tokio::sync::Notify::new(),
            image_upload_sweeper: std::sync::atomic::AtomicBool::new(false),
            workbench_route: OnceLock::new(),
        }
    }
}

impl HistoryAccess {
    pub(crate) fn new(_notifications: tokio::sync::broadcast::Sender<wire::CoreEvent>) -> Self {
        Self::default()
    }

    pub(crate) fn clear_client(&self, creator: Uuid) {
        if let Ok(mut state) = self.state.lock() {
            state.image_uploads.clear_client(creator);
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.image_uploads.clear();
        }
    }

    pub(crate) fn with_image_uploads<T>(
        &self,
        session: Uuid,
        work: impl FnOnce(&mut image_uploads::Registry) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| image_uploads::unavailable())?;
        if state.fences.contains_key(&session) {
            return Err(image_uploads::unavailable());
        }
        work(&mut state.image_uploads)
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn image_upload_entry_count(&self) -> usize {
        self.state.lock().unwrap().image_uploads.entry_count()
    }

    pub(crate) fn list_uploads(
        &self,
        client: Uuid,
        kind: image_uploads::Kind,
    ) -> Result<serde_json::Value, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| image_uploads::unavailable())?;
        Ok(state
            .image_uploads
            .list(client, kind, tokio::time::Instant::now()))
    }

    pub(crate) fn update_image_uploads(&self, work: impl FnOnce(&mut image_uploads::Registry)) {
        if let Ok(mut state) = self.state.lock() {
            work(&mut state.image_uploads);
            self.image_upload_changed.notify_waiters();
        }
    }

    pub(crate) async fn drain_image_uploads(&self, budget: std::time::Duration) -> bool {
        self.drain_image_uploads_with(budget, || async {}).await
    }

    async fn drain_image_uploads_with<F, Fut>(
        &self,
        budget: std::time::Duration,
        mut before_await: F,
    ) -> bool
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        tokio::time::timeout(budget, async {
            loop {
                let changed = self.image_upload_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self
                    .state
                    .lock()
                    .is_ok_and(|state| state.image_uploads.is_settled())
                {
                    break;
                }
                before_await().await;
                changed.await;
            }
        })
        .await
        .is_ok()
    }

    pub(crate) fn start_image_upload_sweeper(
        self: &Arc<Self>,
        stopping: Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::atomic::Ordering;
        if self.image_upload_sweeper.swap(true, Ordering::AcqRel) {
            return;
        }
        let access = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tick.tick().await;
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                access.update_image_uploads(|registry| registry.prune(tokio::time::Instant::now()));
            }
        });
    }

    pub(crate) fn fence(self: &Arc<Self>, session: Uuid) -> Result<LifecycleFence, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| RpcError::new(wire::CONFLICT, "session lifecycle fence unavailable"))?;
        *state.fences.entry(session).or_default() += 1;
        state.image_uploads.clear_session(session);
        Ok(LifecycleFence {
            access: self.clone(),
            session,
        })
    }
}

pub(crate) struct LifecycleFence {
    access: Arc<HistoryAccess>,
    session: Uuid,
}

impl LifecycleFence {
    pub(crate) fn commit(&mut self) -> Result<(), RpcError> {
        let mut state =
            self.access.state.lock().map_err(|_| {
                RpcError::new(wire::CONFLICT, "session lifecycle fence unavailable")
            })?;
        state.image_uploads.clear_session(self.session);
        Ok(())
    }
}

impl Drop for LifecycleFence {
    fn drop(&mut self) {
        if let Ok(mut state) = self.access.state.lock()
            && let Some(count) = state.fences.get_mut(&self.session)
        {
            *count -= 1;
            if *count == 0 {
                state.fences.remove(&self.session);
            }
        }
    }
}

#[cfg(test)]
mod drain_wakeup_tests {
    use super::*;
    use std::sync::{Mutex, atomic::AtomicBool};
    use std::time::Duration;

    #[tokio::test]
    async fn drain_image_uploads_does_not_lose_wakeup_between_state_check_and_await() {
        let access = Arc::new(HistoryAccess::default());
        let mut clients = crate::clients::ClientRegistry::new(8);
        let client = clients.open(Uuid::new_v4(), "drain-test").unwrap();
        let owner = crate::image_uploads::Owner {
            client,
            clients: Arc::new(Mutex::new(clients)),
            history: access.clone(),
            stopping: Arc::new(AtomicBool::new(false)),
        };
        let lease = owner
            .reserve_submit(Uuid::new_v4(), Uuid::new_v4())
            .unwrap();
        let mut lease = Some(lease);
        let drained = access
            .drain_image_uploads_with(Duration::from_millis(100), || {
                drop(lease.take());
                async {}
            })
            .await;
        assert!(
            drained,
            "drain_image_uploads must observe notifications fired after unlocking state"
        );
    }
}
