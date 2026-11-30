// Per-host, in-memory test instrumentation only; absent from production builds.
#[cfg(test)]
pub(super) struct SpawnHook {
    pub(super) before: Box<dyn Fn(usize) + Send + Sync>,
    pub(super) spawned: Mutex<Vec<usize>>,
}

impl ToolHost {
    #[cfg(test)]
    pub(super) fn list_read_count(&self) -> usize {
        self.inner.list_reads.load(Ordering::SeqCst)
    }
    #[cfg(test)]
    pub(super) fn content_read_count(&self) -> usize {
        self.inner.content_reads.load(Ordering::SeqCst)
    }
    #[cfg(test)]
    pub(super) fn set_spawn_hook(&mut self, hook: Arc<SpawnHook>) {
        Arc::get_mut(&mut self.inner).unwrap().spawn_hook = Some(hook);
    }
    #[cfg(test)]
    pub(super) fn set_search_interleave_hook(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        Arc::get_mut(&mut self.inner)
            .unwrap()
            .search_interleave_hook = Mutex::new(Some(hook));
    }
    #[cfg(test)]
    pub(super) fn set_search_snapshot_hook(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        Arc::get_mut(&mut self.inner)
            .unwrap()
            .search_snapshot_hook = Mutex::new(Some(hook));
    }
}

impl Inner {
    fn record_list_read(&self) {
        self.list_reads.fetch_add(1, Ordering::SeqCst);
    }

    fn record_content_read(&self) {
        self.content_reads.fetch_add(1, Ordering::SeqCst);
    }
}

fn before_test_spawn(hook: Option<&SpawnHook>, ordinal: usize) {
    if let Some(hook) = hook {
        (hook.before)(ordinal);
    }
}

fn record_test_spawn(hook: Option<&SpawnHook>, ordinal: usize) {
    if let Some(hook) = hook {
        hook.spawned.lock().unwrap().push(ordinal);
    }
}
