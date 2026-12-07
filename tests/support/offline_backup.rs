use std::{path::Path, process::Command};

/// Run the real offline backup tool on an already stopped fixture.
pub fn copy_stopped_data(source: &Path, backup: &Path, restored: &Path) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py");
    for (operation, input_flag, input, output) in [
        ("backup", "--data-dir", source, backup),
        ("restore", "--backup", backup, restored),
    ] {
        let result = Command::new("python3")
            .args(["-I", "-B"])
            .arg(&script)
            .args([operation, input_flag])
            .arg(input)
            .arg("--output")
            .arg(output)
            .current_dir(source.parent().unwrap())
            .output()
            .unwrap();
        assert!(result.status.success(), "{operation}: {result:?}");
    }
    for name in [
        "instance.lock",
        "storage.sqlite3-wal",
        "storage.sqlite3-shm",
    ] {
        assert!(
            !restored.join(name).exists(),
            "restore copied live file {name}"
        );
    }
}
