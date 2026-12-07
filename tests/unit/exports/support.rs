#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    builds: std::sync::atomic::AtomicUsize,
    snapshot_scans: std::sync::atomic::AtomicUsize,
    indeterminate: AtomicBool,
    gate: Mutex<Option<(&'static str, Arc<TestGate>)>>,
}
#[cfg(test)]
struct TestGate {
    reached: Semaphore,
    released: Mutex<bool>,
    changed: std::sync::Condvar,
}
#[cfg(test)]
impl TestGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reached: Semaphore::new(0),
            released: Mutex::new(false),
            changed: std::sync::Condvar::new(),
        })
    }
    async fn reached(&self) {
        self.reached.acquire().await.unwrap().forget();
    }
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }
}
#[cfg(test)]
impl TestHooks {
    fn checkpoint(&self, name: &str) {
        let gate = self
            .gate
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|(target, gate)| (*target == name).then(|| gate.clone()));
        if let Some(gate) = gate {
            gate.reached.add_permits(1);
            let mut released = gate.released.lock().unwrap();
            while !*released {
                released = gate.changed.wait(released).unwrap();
            }
        }
    }
}

impl Clock {
    fn test_now(&self, now: Instant) -> Instant {
        now + Duration::from_millis(self.advance_ms.load(Ordering::SeqCst))
    }
}

impl TestHooks {
    fn record_build(&self) {
        self.builds.fetch_add(1, Ordering::SeqCst);
    }

    // Model loss of acknowledgement AFTER the real commit. The normal
    // three-state match must fail closed despite a persisted draft.
    fn append_outcome(&self, event_id: Uuid, outcome: AppendOutcome) -> AppendOutcome {
        if self.indeterminate.swap(false, Ordering::SeqCst) {
            AppendOutcome::Indeterminate {
                event_id,
                error: storage_error(),
            }
        } else {
            outcome
        }
    }
}
