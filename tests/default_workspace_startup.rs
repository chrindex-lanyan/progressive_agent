#![cfg(target_os = "linux")]

use progressive_agent::storage::Storage;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

struct Owned(Child);
impl Drop for Owned {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
        let pid = nix::unistd::Pid::from_raw(self.0.id() as i32);
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn request(
    conn: &mut BufReader<UnixStream>,
    workspace: Option<Uuid>,
    method: &str,
    params: Value,
) -> Value {
    let inner = json!({"jsonrpc":"2.0","id":2,"method":method,"params":params});
    let mut args = json!({"request":inner});
    if let Some(id) = workspace {
        args["workspace_id"] = json!(id);
    }
    writeln!(
        conn.get_mut(),
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"workbench.request","params":args})
    )
    .unwrap();
    let mut line = String::new();
    conn.read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert!(
        reply["result"]["error"].is_null(),
        "unexpected RPC error: {reply}"
    );
    reply["result"]["result"].clone()
}

fn start_with(root: &Path, options: impl FnOnce(&mut Command)) -> Owned {
    let mut command = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
    command
        .arg("--headless")
        .env_clear()
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    options(&mut command);
    Owned(command.spawn().unwrap())
}

fn connect(owned: &mut Owned, data: &Path) -> BufReader<UnixStream> {
    let pathname = data.join("workspaces/workspaces.sock");
    let deadline = Instant::now() + Duration::from_secs(12);
    let stream = loop {
        if let Ok(socket) = UnixStream::connect(&pathname) {
            break socket;
        }
        assert!(
            owned.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "default Core did not become ready"
        );
        thread::sleep(Duration::from_millis(20));
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(25)))
        .unwrap();
    BufReader::new(stream)
}

#[test]
fn default_start_browses_without_creating_a_workspace_and_retains_explicit_additions() {
    use nix::unistd::{User, geteuid};
    let home = User::from_uid(geteuid())
        .unwrap()
        .unwrap()
        .dir
        .canonicalize()
        .unwrap();
    let fixture = tempfile::tempdir_in(&home).unwrap();
    let launch = fixture.path().join("source");
    let project = fixture.path().join("picked");
    std::fs::create_dir(&launch).unwrap();
    std::fs::create_dir(&project).unwrap();
    let next_release = fixture.path().join("next-release");
    std::fs::create_dir_all(next_release.join("config")).unwrap();
    // Auto-loaded config/default.toml without explicit data_dir must still
    // resolve to ~/.progressive-agent rather than dropping state in config/.
    std::fs::write(
        next_release.join("config/default.toml"),
        "max_clients = 4\n",
    )
    .unwrap();
    let fake_home = fixture.path().join("home");
    std::fs::create_dir(&fake_home).unwrap();
    let state_home = fixture.path().join("state");
    let data = fake_home.join(".progressive-agent");
    let start_release = |root: &Path| {
        start_with(root, |cmd| {
            cmd.env("HOME", &fake_home)
                .env("XDG_STATE_HOME", &state_home);
        })
    };
    let workspace = {
        let mut owned = start_release(&launch);
        let mut conn = connect(&mut owned, &data);
        assert_eq!(
            request(&mut conn, None, "workbench.list", json!({})),
            json!({"workspaces": []})
        );
        let browsed = request(
            &mut conn,
            None,
            "workbench.browse",
            json!({"directory":project}),
        );
        assert_eq!(browsed["selectable"], true);
        assert_eq!(
            request(&mut conn, None, "workbench.list", json!({}))["workspaces"],
            json!([])
        );
        assert_eq!(
            std::fs::read_dir(data.join("workspaces/workers"))
                .unwrap()
                .count(),
            0
        );
        assert!(!data.join("storage.sqlite3").exists());
        assert!(!data.join("instance.lock").exists());
        let added = request(
            &mut conn,
            None,
            "workbench.add",
            json!({"directory":project}),
        );
        assert_eq!(added["workspace"]["path"], json!(project));
        assert_eq!(added["workspace"]["status"], "ready");
        assert!(added["workspace"]["default"].is_null());
        added["workspace"]["id"].clone()
    };
    assert!(!launch.join(".progressive-agent").exists());
    assert!(!state_home.exists());
    let mut owned = start_release(&next_release);
    let mut conn = connect(&mut owned, &data);
    let listed = request(&mut conn, None, "workbench.list", json!({}));
    assert_eq!(listed["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(listed["workspaces"][0]["id"], workspace);
    assert!(!data.join("storage.sqlite3").exists());
    assert!(!next_release.join(".progressive-agent").exists());
    assert!(!next_release.join("config/.progressive-agent").exists());
}

#[test]
fn config_without_a_workspace_keeps_the_home_picker_available() {
    use nix::unistd::{User, geteuid};
    let home = User::from_uid(geteuid())
        .unwrap()
        .unwrap()
        .dir
        .canonicalize()
        .unwrap();
    let config = tempfile::NamedTempFile::new_in(&home).unwrap();
    let fixture = tempfile::tempdir_in(&home).unwrap();
    let project = fixture.path().join("project");
    let data = fixture.path().join("data");
    std::fs::create_dir(&project).unwrap();
    let mut owned = start_with(fixture.path(), |run| {
        run.arg("--config")
            .arg(config.path())
            .env("PA_DATA_DIR", &data);
    });
    let mut conn = connect(&mut owned, &data);
    assert_eq!(
        request(&mut conn, None, "workbench.list", json!({}))["workspaces"],
        json!([])
    );
    assert_eq!(
        request(
            &mut conn,
            None,
            "workbench.browse",
            json!({"directory":project})
        )["selectable"],
        true
    );
    assert!(!data.join("storage.sqlite3").exists());
}

#[test]
fn explicitly_configured_dot_keeps_the_standalone_binding() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    std::fs::create_dir(&root).unwrap();
    let config = root.join("core.toml");
    std::fs::write(&config, "workspace_dir = \".\"\n").unwrap();
    let data = root.join(".progressive-agent");
    let mut owned = start_with(&root, |run| {
        run.arg("--config").arg(&config);
    });
    let mut conn = connect(&mut owned, &data);
    let listed = request(&mut conn, None, "workbench.list", json!({}));
    assert_eq!(listed["workspaces"][0]["path"], json!(root));
    assert_eq!(listed["workspaces"][0]["default"], true);
    assert!(data.join("storage.sqlite3").is_file());
}

#[test]
fn startup_reads_an_older_binding_without_migrating_or_switching_to_launch_directory() {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("old-project");
    let data = fixture.path().join("data");
    let launch = fixture.path().join("unrelated-source");
    for directory in [&root, &data, &launch] {
        std::fs::create_dir(directory).unwrap();
    }
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    let database = data.join("storage.sqlite3");
    let id = Uuid::new_v4();
    {
        let db = rusqlite::Connection::open(&database).unwrap();
        std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch("CREATE TABLE workspaces (id TEXT PRIMARY KEY NOT NULL, canonical_path BLOB UNIQUE NOT NULL); PRAGMA user_version=1;").unwrap();
        db.execute(
            "INSERT INTO workspaces VALUES (?1, ?2)",
            rusqlite::params![id.to_string(), root.as_os_str().as_bytes()],
        )
        .unwrap();
    }
    let original = std::fs::read(&database).unwrap();
    let mut owned = start_with(&launch, |run| {
        run.env("PA_DATA_DIR", &data);
    });
    let mut conn = connect(&mut owned, &data);
    let listed = request(&mut conn, None, "workbench.list", json!({}));
    assert_eq!(listed["workspaces"][0]["id"], json!(id));
    assert_eq!(listed["workspaces"][0]["path"], json!(root));
    assert_eq!(std::fs::read(&database).unwrap(), original);
    assert!(!data.join("instance.lock").exists());
}

#[test]
fn no_config_reuses_a_preexisting_single_root_identity_and_session_without_copying() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("project");
    std::fs::create_dir(&root).unwrap();
    let data = root.join(".progressive-agent");
    let (original, session) = {
        let mut store = Storage::open(&data, &root).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "Existing history")
            .unwrap();
        (session.workspace_id, session.id)
    };
    let original_database = std::fs::metadata(data.join("storage.sqlite3")).unwrap();
    let state_home = fixture.path().join("state");
    let mut owned = start_with(&root, |cmd| {
        cmd.env("XDG_STATE_HOME", &state_home);
    });
    let mut conn = connect(&mut owned, &data);
    let listed = request(&mut conn, None, "workbench.list", json!({}));
    assert!(!state_home.exists());
    assert_eq!(listed["workspaces"][0]["id"], json!(original));
    assert_eq!(listed["workspaces"][0]["default"], true);

    // With no HOME in the environment, the picker uses the operating system account.
    use nix::unistd::{User, geteuid};
    let home = User::from_uid(geteuid())
        .unwrap()
        .unwrap()
        .dir
        .canonicalize()
        .unwrap();
    let roots = request(&mut conn, None, "workbench.browse", json!({}));
    assert_eq!(roots["current"], Value::Null);
    let roots = roots["directories"].as_array().unwrap();
    assert!(roots.iter().any(|value| value["path"] == json!(home)));
    let launch_parent = fixture.path().canonicalize().unwrap();
    if !launch_parent.starts_with(&home) && !home.starts_with(&launch_parent) {
        assert!(
            roots
                .iter()
                .any(|value| value["path"] == json!(launch_parent))
        );
        let sibling = launch_parent.join("existing-sibling");
        std::fs::create_dir(&sibling).unwrap();
        assert_eq!(
            request(
                &mut conn,
                None,
                "workbench.browse",
                json!({"directory":sibling})
            )["selectable"],
            true
        );
    }
    assert!(roots.iter().all(|value| value["path"] != "/"));
    let home_fixture = tempfile::tempdir_in(&home).unwrap();
    let project = home_fixture.path().join("nested/project");
    std::fs::create_dir_all(&project).unwrap();
    let browsed = request(
        &mut conn,
        None,
        "workbench.browse",
        json!({"directory":project}),
    );
    assert_eq!(browsed["current"], json!(project));
    assert_eq!(browsed["selectable"], true);
    assert_eq!(
        request(&mut conn, None, "workbench.list", json!({})),
        listed
    );
    assert_eq!(
        std::fs::read_dir(data.join("workspaces/workers"))
            .unwrap()
            .count(),
        0
    );

    request(
        &mut conn,
        None,
        "workbench.open",
        json!({"workspace_id":original}),
    );
    let retained = request(
        &mut conn,
        Some(original),
        "session.get",
        json!({"session_id":session}),
    );
    assert_eq!(retained["id"], json!(session));
    assert_eq!(retained["workspace_id"], json!(original));
    assert_eq!(retained["title"], "Existing history");
    use std::os::unix::fs::MetadataExt;
    let database = std::fs::metadata(data.join("storage.sqlite3")).unwrap();
    assert_eq!(
        (database.dev(), database.ino()),
        (original_database.dev(), original_database.ino())
    );
    assert!(
        !data
            .join("workspaces/workers")
            .join(original.to_string())
            .exists()
    );
    let added = request(
        &mut conn,
        None,
        "workbench.add",
        json!({"directory":project}),
    );
    assert_eq!(added["workspace"]["path"], json!(project));
    assert_ne!(added["workspace"]["id"], json!(original));
    assert_eq!(added["workspace"]["status"], "ready");
    drop(conn);
    drop(owned);
}
