//! Session authorization and retention live in JobService. This tracker holds only
//! diagnostic references; inspecting one cannot wait for, reap, or signal a child.
use chrono::Utc;
use serde_json::{Value, json};

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
pub(super) use linux::{ObservationLease, ScriptObservation};
#[cfg(windows)]
pub(super) use windows_obs::{ObservationLease, ScriptObservation};

#[derive(Default)]
pub(crate) struct ProcessTracker {
    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    scripts: std::sync::OnceLock<Vec<std::sync::Arc<ScriptObservation>>>,
}

impl ProcessTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn inspect(&self) -> Value {
        let observed_at = Utc::now();
        #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
        let (processes, empty_reason): (Vec<Value>, _) = (
            self.scripts
                .get()
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(index, slot)| {
                    let (state, reason) = slot.inspect();
                    json!({"script_index":index, "identity":format!("script:{index}:leader"),
                    "state":state, "reason":reason, "group_state":"unverifiable"})
                })
                .collect(),
            "no_registered_scripts",
        );
        #[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
        let (processes, empty_reason): (Vec<Value>, _) = (Vec::new(), "unsupported_platform");
        // This aggregate is about script leaders ONLY, not descendants or groups.
        let (state, reason) = if processes.is_empty() {
            ("unverifiable", empty_reason)
        } else if processes.iter().any(|p| p["state"] == "alive") {
            ("alive", "owned_leader_observed_alive")
        } else if processes.iter().all(|p| p["state"] == "exited") {
            ("exited", "all_script_leaders_observed_exited")
        } else {
            ("unverifiable", "not_all_script_leaders_verifiable")
        };
        json!({"observed_at":observed_at, "scope":"same_core_owned_processes", "state":state,
            "reason":reason, "group_state":"unverifiable", "group_reason":"no_group_wide_reference",
            "processes":processes})
    }
}

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
mod linux {
    use super::ProcessTracker;
    use crate::tools::MAX_SCRIPTS;
    use nix::sys::statfs::{PROC_SUPER_MAGIC, fstatfs};
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
    use nix::unistd::Pid;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
    use std::sync::{Arc, OnceLock, Weak};
    use tokio::process::Child;
    use tokio::sync::{Semaphore, SemaphorePermit};

    impl ProcessTracker {
        pub(in crate::tools) fn prepare_scripts(&self, count: usize) {
            self.scripts.get_or_init(|| {
                (0..count.min(MAX_SCRIPTS))
                    .map(|_| Arc::default())
                    .collect()
            });
        }
        pub(in crate::tools) fn script(&self, index: usize) -> Option<Arc<ScriptObservation>> {
            self.scripts.get()?.get(index).cloned()
        }
    }

    // All Cores in this process share the cap. Reserve before opening even the
    // namespace proof; a slot holds two FDs transiently and only stat afterward.
    static FD_BUDGET: Semaphore = Semaphore::const_new(128);

    struct BoundStat {
        file: File,
        _permit: SemaphorePermit<'static>,
    }
    enum Disposition {
        Reaped(Option<Arc<BoundStat>>),
        OwnershipLost,
        Released,
    }

    // Until an owned reap, only the supervisor (and an in-flight read) keeps
    // the FD alive. Loss/release needs no lock and returns the permit on drop.
    pub(in crate::tools) struct ObservationLease {
        slot: Arc<ScriptObservation>,
        bound: Option<Arc<BoundStat>>,
    }
    impl ObservationLease {
        pub(in crate::tools) fn reaped(self) {
            let _ = self.slot.disposition.set(Disposition::Reaped(self.bound));
        }
        pub(in crate::tools) fn ownership_lost(self) {
            let _ = self.slot.disposition.set(Disposition::OwnershipLost);
        }
        pub(in crate::tools) fn released(self) {
            let _ = self.slot.disposition.set(Disposition::Released);
        }
    }

    #[derive(Default)]
    pub(in crate::tools) struct ScriptObservation {
        reference: OnceLock<Result<Weak<BoundStat>, &'static str>>,
        // Single writer: only OwnedProcess owns, reaps or relinquishes its child.
        disposition: OnceLock<Disposition>,
    }

    impl ScriptObservation {
        pub(in crate::tools) fn bind(self: Arc<Self>, child: &Child) -> ObservationLease {
            self.bind_with(&FD_BUDGET, || bind_stat(child))
        }
        fn bind_with(
            self: Arc<Self>,
            budget: &'static Semaphore,
            open: impl FnOnce() -> Result<File, &'static str>,
        ) -> ObservationLease {
            let bound = budget
                .try_acquire()
                .map_err(|_| "process_reference_budget_exhausted")
                .and_then(|permit| {
                    open().map(|file| {
                        Arc::new(BoundStat {
                            file,
                            _permit: permit,
                        })
                    })
                });
            let _ = self
                .reference
                .set(bound.as_ref().map(Arc::downgrade).map_err(|&reason| reason));
            ObservationLease {
                slot: self,
                bound: bound.ok(),
            }
        }
        fn reference(&self) -> Result<Arc<BoundStat>, &'static str> {
            match self.disposition.get() {
                Some(Disposition::OwnershipLost) => Err("process_ownership_lost"),
                Some(Disposition::Released) => Err("supervisor_released"),
                Some(Disposition::Reaped(Some(bound))) => Ok(bound.clone()),
                _ => self
                    .reference
                    .get()
                    .ok_or("no_spawn_observed")?
                    .as_ref()
                    .map_err(|&reason| reason)?
                    .upgrade()
                    .ok_or("supervisor_released"),
            }
        }
        pub(super) fn inspect(&self) -> (&'static str, &'static str) {
            let bound = match self.reference() {
                Ok(bound) => bound,
                Err(reason) => return ("unverifiable", reason),
            };
            // No path lookup, PID lookup, waiting, or cursor shared between queries.
            // Re-read the bound kernel object, never a status cached in JobService.
            let sample = read_stat(&bound.file);
            // Loss or relinquishment during this read still wins.
            match (self.disposition.get(), sample) {
                (Some(Disposition::OwnershipLost), _) => ("unverifiable", "process_ownership_lost"),
                (Some(Disposition::Released), _) => ("unverifiable", "supervisor_released"),
                (Some(Disposition::Reaped(_)), Err(e))
                    if e.raw_os_error() == Some(nix::libc::ESRCH) =>
                {
                    ("exited", "bound_leader_absent_after_owned_reap")
                }
                (_, Ok(stat)) if matches!(stat.state, b'Z' | b'X' | b'x') && stat.threads == 1 => {
                    ("exited", "bound_leader_exit_observed")
                }
                (None, Ok(stat))
                    if matches!(
                        stat.state,
                        b'R' | b'S' | b'D' | b'T' | b't' | b'I' | b'W' | b'P' | b'K'
                    ) =>
                {
                    ("alive", "bound_leader_observed_alive")
                }
                _ => ("unverifiable", "bound_leader_state_unavailable"),
            }
        }
    }

    // Pinned procfs files refer to the original kernel struct pid, even after PID
    // reuse: https://docs.kernel.org/filesystems/proc.html ("Process-Specific Subdirectories").
    // Capture ONLY while the spawned Child is exclusively owned and not reaped.
    fn bind_stat(child: &Child) -> Result<File, &'static str> {
        let pid = child.id().ok_or("spawn_identity_unavailable")?;
        let current = std::process::id();
        let status = proc_file("/proc/self/status")?;
        let mut buf = [0; 4096];
        let n = status
            .read_at(&mut buf, 0)
            .map_err(|_| "procfs_pid_namespace_unverified")?;
        // NStgid is rendered from the procfs mount's namespace down to ours. A
        // single matching entry excludes an ancestor namespace, even for equal PIDs.
        if !same_pid_namespace(&buf[..n], current) {
            return Err("procfs_pid_namespace_unverified");
        }
        let file = proc_file(&format!("/proc/{pid}/stat"))?;
        let dev = |f: &File| {
            f.metadata()
                .map(|m| m.dev())
                .map_err(|_| "procfs_reference_unavailable")
        };
        if dev(&status)? != dev(&file)? {
            return Err("procfs_pid_namespace_unverified");
        }
        let stat = read_stat(&file).map_err(|_| "procfs_reference_unavailable")?;
        if stat.pid != pid || stat.parent != current {
            return Err("spawn_identity_unconfirmed");
        }
        // Same exclusive-reaper contract as OwnedProcess. This is a non-consuming
        // check during binding; readers never use the numeric PID again.
        match waitid(
            Id::Pid(Pid::from_raw(pid as i32)),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
        ) {
            Ok(WaitStatus::StillAlive | WaitStatus::Exited(..) | WaitStatus::Signaled(..)) => {
                Ok(file)
            }
            _ => Err("child_ownership_unconfirmed"),
        }
    }

    fn same_pid_namespace(status: &[u8], current: u32) -> bool {
        status
            .split_inclusive(|&b| b == b'\n')
            .find_map(|line| line.strip_suffix(b"\n")?.strip_prefix(b"NStgid:"))
            .and_then(number)
            == Some(current)
    }

    fn proc_file(path: &str) -> Result<File, &'static str> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| "procfs_reference_unavailable")?;
        if fstatfs(&file).is_ok_and(|fs| fs.filesystem_type() == PROC_SUPER_MAGIC) {
            Ok(file)
        } else {
            Err("untrusted_process_filesystem")
        }
    }

    struct Stat {
        pid: u32,
        parent: u32,
        state: u8,
        threads: u32,
    }

    fn number(bytes: &[u8]) -> Option<u32> {
        std::str::from_utf8(bytes.trim_ascii()).ok()?.parse().ok()
    }
    fn read_stat(file: &File) -> io::Result<Stat> {
        let mut buf = [0; 4096];
        let n = file.read_at(&mut buf, 0)?;
        if n == buf.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        parse_stat(&buf[..n]).ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
    fn parse_stat(bytes: &[u8]) -> Option<Stat> {
        let pid = number(bytes.split(|&b| b == b' ').next()?)?;
        // comm may contain arbitrary bytes, spaces, ')' and even newlines.
        let end = bytes.iter().rposition(|&b| b == b')')?;
        let mut fields = bytes[end + 1..]
            .split(|b| b.is_ascii_whitespace())
            .filter(|f| !f.is_empty());
        let &[state] = fields.next()? else {
            return None;
        };
        let parent = number(fields.next()?)?; // stat field 4 (PPID)
        let threads = number(fields.nth(15)?)?; // field 20 (num_threads)
        Some(Stat {
            pid,
            parent,
            state,
            threads,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn bounded_reference_budget_skips_open_and_returns_permits() {
            // A private budget makes this independent of other tests or real jobs.
            static BUDGET: Semaphore = Semaphore::const_new(1);
            let slot = || Arc::new(ScriptObservation::default());
            let open = || proc_file("/proc/self/stat");
            let original = slot();
            let live = original.clone().bind_with(&BUDGET, open);
            assert_eq!(BUDGET.available_permits(), 0);

            let refused = slot();
            let _empty = refused
                .clone()
                .bind_with(&BUDGET, || panic!("must reserve before opening"));
            assert_eq!(
                refused.inspect(),
                ("unverifiable", "process_reference_budget_exhausted")
            );

            let reader = original.reference().unwrap();
            live.ownership_lost();
            assert_eq!(
                original.inspect(),
                ("unverifiable", "process_ownership_lost")
            );
            assert_eq!(BUDGET.available_permits(), 0); // one in-flight read still owns it
            drop(reader);
            assert_eq!(BUDGET.available_permits(), 1);

            let released = slot();
            released.clone().bind_with(&BUDGET, open).released();
            assert_eq!(released.inspect(), ("unverifiable", "supervisor_released"));
            assert_eq!(BUDGET.available_permits(), 1);

            let ended = slot();
            ended.clone().bind_with(&BUDGET, open).reaped();
            assert_eq!(BUDGET.available_permits(), 0); // fresh reads after the owned reap
            drop(ended); // eviction without any other reader
            assert_eq!(BUDGET.available_permits(), 1);

            let failed = slot();
            let _failed = failed.clone().bind_with(&BUDGET, || Err("probe_failed"));
            assert_eq!(failed.inspect(), ("unverifiable", "probe_failed"));
            assert_eq!(BUDGET.available_permits(), 1);
        }

        #[test]
        fn wrong_namespace_or_untrusted_filesystem_cannot_be_process_evidence() {
            assert!(same_pid_namespace(b"Name:\tself\nNStgid:\t12\n", 12));
            assert!(!same_pid_namespace(b"NStgid:\t12\t12\n", 12));
            assert!(!same_pid_namespace(b"NStgid:\t13\n", 12));
            assert!(!same_pid_namespace(b"Name:\t12\n", 12));
            assert!(!same_pid_namespace(b"NStgid:\t12", 12)); // truncated before a possible inner ID
            static BUDGET: Semaphore = Semaphore::const_new(1);
            let slot = Arc::new(ScriptObservation::default());
            let _lease = slot.clone().bind_with(&BUDGET, || proc_file("/dev/null"));
            assert_eq!(BUDGET.available_permits(), 1);
            assert_eq!(
                slot.inspect(),
                ("unverifiable", "untrusted_process_filesystem")
            );
        }
    }
}

#[cfg(all(test, target_os = "linux", not(target_env = "uclibc")))]
mod tests {
    use super::*;
    use crate::tools::MAX_SCRIPTS;
    use std::process::Stdio;
    use tokio::process::{Child, Command};

    // EOF on the parent-owned pipe ends this test process, even on unwind.
    fn waiting_child(pgid: i32) -> Child {
        Command::new("/bin/sh")
            .args(["-c", "read x; exit 7"])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(pgid)
            .spawn()
            .unwrap()
    }

    #[tokio::test]
    async fn retained_reference_distinguishes_live_exited_and_surviving_group_member() {
        let tracker = ProcessTracker::new();
        tracker.prepare_scripts(1);
        let slot = tracker.script(0).unwrap();
        let mut leader = waiting_child(0);
        let lease = slot.bind(&leader);
        let running = tracker.inspect();
        let stamp =
            chrono::DateTime::parse_from_rfc3339(running["observed_at"].as_str().unwrap()).unwrap();
        assert_eq!(stamp.offset().local_minus_utc(), 0);
        assert_eq!(running["scope"], "same_core_owned_processes");
        assert_eq!(running["state"], "alive", "{running}");
        let row = &running["processes"][0];
        assert_eq!(row["script_index"], 0);
        assert_eq!(row["identity"], "script:0:leader");
        assert!(row.get("pid").is_none());
        let mut group_member = waiting_child(leader.id().unwrap() as i32);
        drop(leader.stdin.take());
        // WNOWAIT: observing a zombie must not reap, just as the live inspection didn't.
        let pid = nix::unistd::Pid::from_raw(leader.id().unwrap() as i32);
        let flags = nix::sys::wait::WaitPidFlag::WEXITED | nix::sys::wait::WaitPidFlag::WNOWAIT;
        assert!(matches!(
            nix::sys::wait::waitid(nix::sys::wait::Id::Pid(pid), flags),
            Ok(nix::sys::wait::WaitStatus::Exited(_, 7))
        ));
        assert_eq!(tracker.inspect()["processes"][0]["state"], "exited");
        assert_eq!(leader.wait().await.unwrap().code(), Some(7));
        lease.reaped();
        let ended = tracker.inspect();
        assert_eq!(ended["state"], "exited", "{ended}");
        assert_eq!(
            ended["processes"][0]["reason"],
            "bound_leader_absent_after_owned_reap"
        );
        assert_eq!(ended["group_state"], "unverifiable");
        assert_eq!(ended["processes"][0]["group_state"], "unverifiable");
        assert!(
            group_member.try_wait().unwrap().is_none(),
            "the leader's group still has a live member"
        );
        drop(group_member.stdin.take());
        assert_eq!(group_member.wait().await.unwrap().code(), Some(7));
    }

    #[test]
    fn bounded_declared_but_not_spawned_scripts_are_unverifiable() {
        let tracker = ProcessTracker::new();
        assert_eq!(tracker.inspect()["reason"], "no_registered_scripts");
        tracker.prepare_scripts(usize::MAX);
        let inspection = tracker.inspect();
        let rows = inspection["processes"].as_array().unwrap();
        assert_eq!(rows.len(), MAX_SCRIPTS);
        assert!(
            rows.iter()
                .all(|r| r["state"] == "unverifiable" && r["reason"] == "no_spawn_observed")
        );
        assert!(tracker.script(MAX_SCRIPTS).is_none());
    }
}

#[cfg(windows)]
mod windows_obs {
    use super::ProcessTracker;
    use crate::platform::ProcessReference;
    use crate::tools::MAX_SCRIPTS;
    use std::sync::{Arc, Mutex};
    use tokio::process::Child;

    type ProcessHandle = ProcessReference;

    fn duplicate_process_handle(child: &Child) -> Result<ProcessHandle, &'static str> {
        if child.raw_handle().is_none() {
            return Err("spawn_identity_unavailable");
        }
        ProcessReference::duplicate_child(child).map_err(|_| "process_reference_unavailable")
    }

    enum Reference {
        Unbound,
        Bound(ProcessHandle),
        Failed(&'static str),
    }

    enum Disposition {
        Active,
        Reaped { bound: bool },
        OwnershipLost,
        Released,
    }

    struct ObservationState {
        reference: Reference,
        disposition: Disposition,
    }

    impl Default for ObservationState {
        fn default() -> Self {
            Self {
                reference: Reference::Unbound,
                disposition: Disposition::Active,
            }
        }
    }

    #[derive(Default)]
    pub(in crate::tools) struct ScriptObservation {
        state: Mutex<ObservationState>,
    }

    impl ProcessTracker {
        pub(in crate::tools) fn prepare_scripts(&self, count: usize) {
            self.scripts.get_or_init(|| {
                (0..count.min(MAX_SCRIPTS))
                    .map(|_| Arc::default())
                    .collect()
            });
        }
        pub(in crate::tools) fn script(&self, index: usize) -> Option<Arc<ScriptObservation>> {
            self.scripts.get()?.get(index).cloned()
        }
    }

    pub(in crate::tools) struct ObservationLease {
        slot: Arc<ScriptObservation>,
        finalized: bool,
    }

    impl ObservationLease {
        pub(in crate::tools) fn reaped(mut self) {
            self.finalized = true;
            let mut state = self.slot.lock();
            let bound = match std::mem::replace(&mut state.reference, Reference::Unbound) {
                Reference::Bound(_handle) => true,
                other => {
                    state.reference = other;
                    false
                }
            };
            state.disposition = Disposition::Reaped { bound };
        }

        pub(in crate::tools) fn ownership_lost(mut self) {
            self.finalized = true;
            let mut state = self.slot.lock();
            state.reference = Reference::Unbound;
            state.disposition = Disposition::OwnershipLost;
        }

        pub(in crate::tools) fn released(mut self) {
            self.finalized = true;
            let mut state = self.slot.lock();
            state.reference = Reference::Unbound;
            state.disposition = Disposition::Released;
        }
    }

    impl Drop for ObservationLease {
        fn drop(&mut self) {
            if !self.finalized {
                let mut state = self.slot.lock();
                state.reference = Reference::Unbound;
                state.disposition = Disposition::Released;
            }
        }
    }

    impl ScriptObservation {
        fn lock(&self) -> std::sync::MutexGuard<'_, ObservationState> {
            self.state.lock().unwrap_or_else(|error| error.into_inner())
        }

        pub(in crate::tools) fn bind(self: Arc<Self>, child: &Child) -> ObservationLease {
            let reference = match duplicate_process_handle(child) {
                Ok(handle) => Reference::Bound(handle),
                Err(reason) => Reference::Failed(reason),
            };
            {
                let mut state = self.lock();
                state.reference = reference;
                state.disposition = Disposition::Active;
            }
            ObservationLease {
                slot: self,
                finalized: false,
            }
        }

        pub(super) fn inspect(&self) -> (&'static str, &'static str) {
            let state = self.lock();
            match &state.disposition {
                Disposition::OwnershipLost => ("unverifiable", "process_ownership_lost"),
                Disposition::Released => ("unverifiable", "supervisor_released"),
                Disposition::Reaped { bound: true } => {
                    ("exited", "bound_leader_absent_after_owned_reap")
                }
                Disposition::Reaped { bound: false } | Disposition::Active => {
                    match &state.reference {
                        Reference::Failed(reason) => ("unverifiable", reason),
                        Reference::Unbound => ("unverifiable", "no_spawn_observed"),
                        Reference::Bound(handle) => match handle.has_exited() {
                            Ok(true) => ("exited", "bound_leader_exit_observed"),
                            Ok(false) => ("alive", "bound_leader_observed_alive"),
                            Err(_) => ("unverifiable", "process_ownership_lost"),
                        },
                    }
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::process::Command;

        fn comspec() -> std::ffi::OsString {
            std::env::var_os("COMSPEC")
                .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows\System32\cmd.exe"))
        }

        #[tokio::test]
        async fn handle_observation_tracks_exited_leader_before_and_after_reap() {
            let tracker = ProcessTracker::new();
            tracker.prepare_scripts(1);
            let slot = tracker.script(0).unwrap();
            let mut child = Command::new(comspec())
                .args(["/C", "exit /b 7"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn");
            let lease = slot.clone().bind(&child);
            let mut observed = slot.inspect();
            for _ in 0..500 {
                if observed.0 == "exited" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
                observed = slot.inspect();
            }
            assert_eq!(observed, ("exited", "bound_leader_exit_observed"));
            assert_eq!(tracker.inspect()["state"], "exited");
            assert_eq!(tracker.inspect()["processes"][0]["state"], "exited");
            assert_eq!(child.wait().await.expect("wait").code(), Some(7));
            lease.reaped();
            assert_eq!(
                slot.inspect(),
                ("exited", "bound_leader_absent_after_owned_reap")
            );
        }

        #[tokio::test]
        async fn handle_observation_reports_alive_and_release_states() {
            let tracker = ProcessTracker::new();
            tracker.prepare_scripts(1);
            let slot = tracker.script(0).unwrap();
            let mut child = Command::new(comspec())
                .args(["/C", "ping -n 30 127.0.0.1 >nul"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn");
            let _job = crate::platform::WindowsJob::attach_tokio_child(&child, "test");
            let lease = slot.clone().bind(&child);
            assert_eq!(slot.inspect(), ("alive", "bound_leader_observed_alive"));
            drop(_job);
            let _ = child.wait().await;
            lease.ownership_lost();
            assert_eq!(slot.inspect(), ("unverifiable", "process_ownership_lost"));

            let released = ProcessTracker::new();
            released.prepare_scripts(1);
            let released_slot = released.script(0).unwrap();
            let mut other = Command::new(comspec())
                .args(["/C", "exit /b 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn");
            let other_lease = released_slot.clone().bind(&other);
            other_lease.released();
            assert_eq!(
                released_slot.inspect(),
                ("unverifiable", "supervisor_released")
            );
            let _ = other.wait().await;
        }
    }
}

#[cfg(all(
    test,
    not(any(all(target_os = "linux", not(target_env = "uclibc")), windows))
))]
#[test]
fn unsupported_platform_never_claims_a_process_or_group_state() {
    let v = ProcessTracker::new().inspect();
    assert_eq!(v["state"], "unverifiable");
    assert_eq!(v["reason"], "unsupported_platform");
    assert_eq!(v["group_state"], "unverifiable");
}
