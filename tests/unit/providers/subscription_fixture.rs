use crate::plugin_registry::{PluginRegistry, RuntimeSnapshot};
use serde_json::json;

// The supervisor clears PATH. Resolve the fixture's interpreter before launch.
// Manifest-only tests can still run on a host without Node.js.
pub(crate) fn node_command() -> std::path::PathBuf {
    let executable = if cfg!(windows) { "node.exe" } else { "node" };
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(executable))
        .find(|bin| bin.is_absolute() && bin.is_file())
        .unwrap_or_else(|| "node".into())
}

pub(crate) fn install(version: &str) -> (tempfile::TempDir, PluginRegistry) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("fixture");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        dir.join("provider.mjs"),
        include_str!("fixture-subscription.mjs"),
    )
    .unwrap();
    let manifest = json!({
        "id":"fixture", "name":"fixture", "kind":"provider", "version":"1.0.0",
        "command":node_command(), "args":["provider.mjs", version], "lifecycle":"oneshot",
        "capabilities":["provider.infer"],
        "provides":{"providers":[{"id":"fixture","protocol":"open_ai",
            "default_base_url":"https://example.org/api"}]}
    });
    std::fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
    let plugins = PluginRegistry::new(tmp.path().join("state"));
    plugins
        .dispatch_rpc(
            "plugin.install",
            json!({"path":dir,"enabled":true}),
            &RuntimeSnapshot::default(),
        )
        .unwrap();
    (tmp, plugins)
}
