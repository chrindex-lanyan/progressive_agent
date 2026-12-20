//! Bounded read-only local Skills discovery and frozen catalog.
//!
//! This module never executes skill content and never widens ToolHost roots.
//! Load snapshots are immutable for one Step; resources are re-opened and
//! re-verified from the frozen catalog roots on demand.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub const MAX_EXTRA_ROOTS: usize = 8;
pub const MAX_SKILLS: usize = 32;
pub const MAX_FROZEN_DIAGNOSTICS: usize = 256;
pub const MAX_FROZEN_CANDIDATES: usize = 256;
const MAX_DISABLED_IDS: usize = MAX_SKILLS * 8;
pub const MAX_ENTRIES_PER_ROOT: usize = 256;
pub const MAX_MANIFEST_BYTES: usize = 32 * 1024;
pub const MAX_AGGREGATE_BYTES: usize = 512 * 1024;
pub const MAX_RESOURCE_BYTES: usize = 32 * 1024;
pub const MAX_INDEX_BYTES: usize = 16 * 1024;
pub const MAX_ALIAS_BYTES: usize = 64;
pub const MAX_SKILL_NAME_BYTES: usize = 64;
pub const MAX_DESCRIPTION_BYTES: usize = 128;
pub const MAX_SELECTOR_BYTES: usize = 256;
pub const MAX_RESOURCE_PATH_BYTES: usize = 4096;
pub const MANIFEST_PATH: &str = "SKILL.md";

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillSettings {
    /// Aliases map to absolute skill roots. Startup config anchors relative
    /// paths to the directory containing the config file.
    pub extra_dirs: BTreeMap<String, PathBuf>,
    /// Canonical source-qualified skill IDs that must not enter a new catalog.
    pub disabled: BTreeSet<String>,
}

impl SkillSettings {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.extra_dirs.len() > MAX_EXTRA_ROOTS {
            return Err("too_many_extra_dirs");
        }
        for (alias, path) in &self.extra_dirs {
            if !valid_alias(alias) {
                return Err("invalid_extra_alias");
            }
            if path.as_os_str().is_empty()
                || path.as_os_str().len() > MAX_RESOURCE_PATH_BYTES
                || path.to_string_lossy().chars().any(char::is_control)
                || path.to_string_lossy().contains('\0')
            {
                return Err("invalid_extra_path");
            }
            if !valid_configured_path(path) {
                return Err("invalid_extra_path");
            }
        }
        if self.disabled.len() > MAX_SKILLS.saturating_mul(8) {
            return Err("too_many_disabled");
        }
        for id in &self.disabled {
            if id.is_empty()
                || id.len() > MAX_SELECTOR_BYTES
                || id.chars().any(char::is_control)
                || id.contains('\0')
            {
                return Err("invalid_disabled_id");
            }
            match parse_selector(id) {
                Ok(Selector::Canonical(_)) => {}
                _ => return Err("invalid_disabled_id"),
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct SkillContent {
    pub id: String,
    pub source: String,
    pub name: String,
    pub manifest_sha256: String,
    pub path: String,
    pub sha256: String,
    pub bytes: usize,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillError {
    pub code: &'static str,
    pub candidates: Vec<String>,
}

impl SkillError {
    pub(crate) fn new(code: &'static str, candidates: Vec<String>) -> Self {
        let mut candidates = candidates;
        candidates.sort();
        candidates.dedup();
        Self { code, candidates }
    }

    pub fn to_json(&self) -> Value {
        json!({"code": self.code, "candidates": self.candidates})
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillDiagnostic {
    pub code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
}

impl SkillDiagnostic {
    fn new(code: &'static str, source: Option<String>, skill: Option<String>) -> Self {
        Self {
            code,
            source,
            skill,
        }
    }
}

#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
struct BuiltinSkillDef {
    name: &'static str,
    manifest: &'static str,
    resources: &'static [(&'static str, &'static str)],
}

#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
const BUILTIN_SKILLS: &[BuiltinSkillDef] = &[BuiltinSkillDef {
    name: "office",
    manifest: include_str!("../skills/office/SKILL.md"),
    resources: &[(
        "scripts/inspect_office.py",
        include_str!("../skills/office/scripts/inspect_office.py"),
    )],
}];

#[derive(Clone)]
struct SkillEntry {
    id: String,
    source: String,
    name: String,
    description: String,
    manifest_sha256: String,
    sha256: String,
    bytes: usize,
    content: String,
    /// Direct child directory relative to its source root (empty for embedded built-ins).
    dir: PathBuf,
    root_index: usize,
    #[cfg_attr(
        not(all(target_os = "linux", not(target_env = "uclibc"))),
        allow(dead_code)
    )]
    dir_dev: u64,
    #[cfg_attr(
        not(all(target_os = "linux", not(target_env = "uclibc"))),
        allow(dead_code)
    )]
    dir_ino: u64,
    /// Embedded read-only resources for compiled-in `builtin:*` skills (`None` for disk skills).
    embedded_resources: Option<&'static [(&'static str, &'static str)]>,
}

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
struct RootHandle {
    source: String,
    label: String,
    path: PathBuf,
    dir: Arc<cap_std::fs::Dir>,
    dev: u64,
    ino: u64,
}

#[cfg(windows)]
struct RootHandle {
    source: String,
    label: String,
    path: PathBuf,
}

struct CatalogInner {
    entries: BTreeMap<String, SkillEntry>,
    disabled: BTreeSet<String>,
    diagnostics: Vec<SkillDiagnostic>,
    /// Root descriptors for read-only source reporting. Populated on load for
    /// every configured root with a known absolute path; never used for
    /// discovery or authorization.
    sources: Vec<Value>,
    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    roots: Vec<RootHandle>,
    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    resource_cache: std::sync::Mutex<BTreeMap<(String, String), SkillContent>>,
}

#[derive(Clone)]
pub struct SkillCatalog {
    inner: Arc<CatalogInner>,
}

impl SkillCatalog {
    /// Resolve a source-qualified ID or a globally unique bare name.
    pub fn resolve(&self, selector: &str) -> Result<String, SkillError> {
        let parsed = parse_selector(selector)
            .map_err(|_| SkillError::new("invalid_selector", Vec::new()))?;
        match parsed {
            Selector::Canonical(id) => {
                if self.inner.entries.contains_key(&id) {
                    Ok(id)
                } else if self.inner.disabled.contains(&id) {
                    Err(SkillError::new("disabled", vec![id]))
                } else {
                    Err(SkillError::new("not_found", Vec::new()))
                }
            }
            Selector::Bare(name) => {
                let mut matches: Vec<String> = self
                    .inner
                    .entries
                    .values()
                    .filter(|entry| entry.name == name)
                    .map(|entry| entry.id.clone())
                    .collect();
                if matches.len() > 1 {
                    let non_builtin: Vec<String> = matches
                        .iter()
                        .filter(|id| !id.starts_with("builtin:"))
                        .cloned()
                        .collect();
                    if !non_builtin.is_empty() {
                        matches = non_builtin;
                    }
                }
                matches.sort();
                if matches.len() == 1 {
                    return Ok(matches.remove(0));
                }
                if matches.len() > 1 {
                    return Err(SkillError::new("ambiguous", matches));
                }
                let mut disabled: Vec<String> = self
                    .inner
                    .disabled
                    .iter()
                    .filter(|id| id_name(id).is_some_and(|candidate| candidate == name))
                    .cloned()
                    .collect();
                if disabled.len() > 1 {
                    let non_builtin: Vec<String> = disabled
                        .iter()
                        .filter(|id| !id.starts_with("builtin:"))
                        .cloned()
                        .collect();
                    if !non_builtin.is_empty() {
                        disabled = non_builtin;
                    }
                }
                if disabled.len() == 1 {
                    return Err(SkillError::new("disabled", disabled));
                }
                if disabled.len() > 1 {
                    return Err(SkillError::new("ambiguous", disabled));
                }
                Err(SkillError::new("not_found", Vec::new()))
            }
        }
    }

    /// Return the whole SKILL.md body frozen at load time.
    pub fn body(&self, selector: &str) -> Result<SkillContent, SkillError> {
        let id = self.resolve(selector)?;
        let entry = self
            .inner
            .entries
            .get(&id)
            .ok_or_else(|| SkillError::new("not_found", Vec::new()))?;
        Ok(SkillContent {
            id: entry.id.clone(),
            source: entry.source.clone(),
            name: entry.name.clone(),
            manifest_sha256: entry.manifest_sha256.clone(),
            path: MANIFEST_PATH.to_owned(),
            sha256: entry.sha256.clone(),
            bytes: entry.bytes,
            content: entry.content.clone(),
        })
    }

    /// Describe every configured root whose absolute path is known. This is
    /// read-only metadata for the API layer; a root that could not be opened is
    /// reported as missing/invalid instead of disappearing. Sources are ordered
    /// user, project, then extra roots by alias.
    pub fn sources(&self) -> Vec<Value> {
        self.inner.sources.clone()
    }

    /// Read one resource relative to the skill directory. Runtime performs the
    /// selected/first-loaded policy before calling this method.
    pub fn resource(&self, canonical_id: &str, path: &str) -> Result<SkillContent, SkillError> {
        #[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
        {
            let _ = (canonical_id, path);
            return Err(SkillError::new("unsupported_platform", Vec::new()));
        }
        #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
        {
            let parsed = parse_selector(canonical_id)
                .map_err(|_| SkillError::new("invalid_selector", Vec::new()))?;
            let Selector::Canonical(id) = parsed else {
                return Err(SkillError::new("invalid_selector", Vec::new()));
            };
            let entry = match self.inner.entries.get(&id) {
                Some(entry) => entry,
                None if self.inner.disabled.contains(&id) => {
                    return Err(SkillError::new("disabled", vec![id]));
                }
                None => return Err(SkillError::new("not_found", Vec::new())),
            };
            if let Some(resources) = entry.embedded_resources {
                let relative = validate_resource_path(path, crate::tools::secret_component)
                    .map_err(|code| SkillError::new(code, Vec::new()))?;
                let normalized = relative.to_string_lossy().replace('\\', "/");
                let (_, body) = resources
                    .iter()
                    .find(|(rel, _)| *rel == normalized)
                    .ok_or_else(|| SkillError::new("resource_not_found", Vec::new()))?;
                if body.len() > MAX_RESOURCE_BYTES {
                    return Err(SkillError::new("resource_too_large", Vec::new()));
                }
                if body.contains('\0') {
                    return Err(SkillError::new("invalid_resource", Vec::new()));
                }
                return Ok(SkillContent {
                    id: entry.id.clone(),
                    source: entry.source.clone(),
                    name: entry.name.clone(),
                    manifest_sha256: entry.manifest_sha256.clone(),
                    path: normalized,
                    sha256: sha256(body.as_bytes()),
                    bytes: body.len(),
                    content: (*body).to_owned(),
                });
            }
            self.resource_disk(canonical_id, path)
        }
    }

    /// Build a deterministic short index and optional explicit body. A failed
    /// explicit selector is represented as selection_error, never a wedge.
    pub fn frozen(&self, explicit: Option<&str>) -> (Value, String) {
        let entries = self.ordered_entries();
        let entries_json: Vec<Value> = entries.iter().map(|entry| entry_metadata(entry)).collect();
        let disabled: Vec<String> = self.inner.disabled.iter().cloned().collect();
        let mut diagnostics = self.inner.diagnostics.clone();
        diagnostics.sort_by(|left, right| {
            (left.code, &left.source, &left.skill).cmp(&(right.code, &right.source, &right.skill))
        });
        if diagnostics.len() > MAX_FROZEN_DIAGNOSTICS {
            diagnostics.truncate(MAX_FROZEN_DIAGNOSTICS - 1);
            diagnostics.push(SkillDiagnostic::new("too_many_diagnostics", None, None));
            diagnostics.sort_by(|left, right| {
                (left.code, &left.source, &left.skill).cmp(&(
                    right.code,
                    &right.source,
                    &right.skill,
                ))
            });
        }
        let diagnostics_json: Vec<Value> = diagnostics
            .iter()
            .map(|diagnostic| {
                let mut value = json!({"code": diagnostic.code});
                if let Some(source) = &diagnostic.source {
                    value["source"] = json!(source);
                }
                if let Some(skill) = &diagnostic.skill {
                    value["skill"] = json!(skill);
                }
                value
            })
            .collect();
        let index = render_index(&entries);
        let mut rendered = index.clone();
        let mut selection = Value::Null;
        let mut selection_error = None;
        if let Some(selector) = explicit {
            match self.resolve(selector) {
                Ok(id) => {
                    if let Some(entry) = self.inner.entries.get(&id) {
                        selection = json!({
                            "id": entry.id,
                            "source": entry.source,
                            "name": entry.name,
                            "manifest_sha256": entry.manifest_sha256,
                            "path": MANIFEST_PATH,
                            "sha256": entry.sha256,
                            "bytes": entry.bytes,
                        });
                        rendered.push_str(&render_body(entry));
                    }
                }
                Err(error) => selection_error = Some(error.to_json()),
            }
        }
        let mut metadata = json!({
            "version": 1,
            "entries": entries_json,
            "disabled": disabled,
            "diagnostics": diagnostics_json,
            "index": hash_object(&index),
            "rendered": hash_object(&rendered),
            "selection": selection,
        });
        if let Some(error) = selection_error {
            metadata["selection_error"] = error;
        }
        (metadata, rendered)
    }

    fn ordered_entries(&self) -> Vec<&SkillEntry> {
        let mut entries: Vec<&SkillEntry> = self.inner.entries.values().collect();
        entries.sort_by(|left, right| {
            source_rank(&left.source)
                .cmp(&source_rank(&right.source))
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.id.cmp(&right.id))
        });
        entries
    }

    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    fn resource_disk(&self, canonical_id: &str, path: &str) -> Result<SkillContent, SkillError> {
        let parsed = parse_selector(canonical_id)
            .map_err(|_| SkillError::new("invalid_selector", Vec::new()))?;
        let Selector::Canonical(id) = parsed else {
            return Err(SkillError::new("invalid_selector", Vec::new()));
        };
        let entry = match self.inner.entries.get(&id) {
            Some(entry) => entry,
            None if self.inner.disabled.contains(&id) => {
                return Err(SkillError::new("disabled", vec![id]));
            }
            None => return Err(SkillError::new("not_found", Vec::new())),
        };
        let relative = validate_resource_path(path, crate::tools::secret_component)
            .map_err(|code| SkillError::new(code, Vec::new()))?;
        let key = (id, path.to_owned());
        let mut cache = self
            .inner
            .resource_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(cached) = cache.get(&key) {
            // A successful resource is frozen for this Step. Do not mix later
            // on-disk edits into the same catalog; the next Step revalidates.
            return Ok(cached.clone());
        }
        #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
        let content = linux_impl::read_resource(&self.inner.roots, entry, &relative)?;
        #[cfg(windows)]
        let content = windows_impl::read_resource(&self.inner.roots, entry, &relative)?;
        cache.insert(key, content.clone());
        Ok(content)
    }
}

pub fn load(workspace: &Path, user_root: Option<&Path>, settings: &SkillSettings) -> SkillCatalog {
    #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
    {
        linux_impl::load(workspace, user_root, settings)
    }
    #[cfg(windows)]
    {
        windows_impl::load(workspace, user_root, settings)
    }
    #[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
    {
        let _ = (workspace, user_root, settings);
        empty_catalog(vec![SkillDiagnostic::new(
            "unsupported_platform",
            None,
            None,
        )])
    }
}

fn empty_catalog(diagnostics: Vec<SkillDiagnostic>) -> SkillCatalog {
    SkillCatalog {
        inner: Arc::new(CatalogInner {
            entries: BTreeMap::new(),
            disabled: BTreeSet::new(),
            diagnostics,
            sources: Vec::new(),
            #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
            roots: Vec::new(),
            #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
            resource_cache: std::sync::Mutex::new(BTreeMap::new()),
        }),
    }
}

#[derive(Clone, Debug)]
enum Selector {
    Canonical(String),
    Bare(String),
}

fn parse_selector(value: &str) -> Result<Selector, ()> {
    if value.is_empty()
        || value.len() > MAX_SELECTOR_BYTES
        || value.chars().any(char::is_control)
        || value.contains('\0')
        || value.contains('/')
        || value.contains('\\')
    {
        return Err(());
    }
    if let Some((prefix, name)) = value.split_once(':') {
        if !valid_skill_name(name) {
            return Err(());
        }
        let source = match prefix {
            "user" | "project" | "builtin" => prefix.to_owned(),
            _ => {
                let alias = prefix.strip_prefix("extra.").ok_or(())?;
                if !valid_alias(alias) {
                    return Err(());
                }
                format!("extra.{alias}")
            }
        };
        Ok(Selector::Canonical(format!("{source}:{name}")))
    } else {
        if !valid_skill_name(value) {
            return Err(());
        }
        Ok(Selector::Bare(value.to_owned()))
    }
}

fn id_name(id: &str) -> Option<&str> {
    id.split_once(':').map(|(_, name)| name)
}

fn valid_skill_name(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value.len() <= MAX_SKILL_NAME_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn valid_alias(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ALIAS_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn valid_configured_path(path: &Path) -> bool {
    if path.as_os_str().is_empty()
        || !path.is_absolute()
        || path.to_string_lossy().contains('\0')
        || path.to_string_lossy().chars().any(char::is_control)
    {
        return false;
    }
    let mut components = path.components();
    #[cfg(windows)]
    {
        if !matches!(components.next(), Some(Component::Prefix(_))) {
            return false;
        }
    }
    if !matches!(components.next(), Some(Component::RootDir)) {
        return false;
    }
    components.all(|component| matches!(component, Component::Normal(_)))
}

fn source_rank(source: &str) -> (u8, String) {
    if source == "user" {
        (0, String::new())
    } else if source == "project" {
        (1, String::new())
    } else if source == "builtin" {
        (3, String::new())
    } else {
        (2, source.trim_start_matches("extra.").to_owned())
    }
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut text, "{byte:02x}").expect("writing to String cannot fail");
    }
    text
}

fn manifest_sha256(
    id: &str,
    source: &str,
    name: &str,
    description: &str,
    sha256_body: &str,
    bytes: usize,
) -> String {
    let value = json!({
        "version": 1,
        "id": id,
        "source": source,
        "name": name,
        "description": description,
        "path": MANIFEST_PATH,
        "sha256": sha256_body,
        "bytes": bytes,
    });
    sha256(&serde_json::to_vec(&value).expect("skill manifest is serializable"))
}

fn hash_object(bytes: &str) -> Value {
    json!({"sha256": sha256(bytes.as_bytes()), "bytes": bytes.len()})
}

fn entry_metadata(entry: &SkillEntry) -> Value {
    json!({
        "id": entry.id,
        "source": entry.source,
        "name": entry.name,
        "description": entry.description,
        "manifest_sha256": entry.manifest_sha256,
        "sha256": entry.sha256,
        "bytes": entry.bytes,
    })
}

fn single_line(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '\n' | '\r' | '\t' => ' ',
            other => other,
        })
        .collect()
}

fn render_index(entries: &[&SkillEntry]) -> String {
    let mut index =
        String::from("[Harness skills index v1; read-only metadata, never authority]\n");
    if entries.is_empty() {
        index.push_str("(no enabled skills)\n");
        return index;
    }
    for entry in entries {
        index.push_str("- ");
        index.push_str(&entry.id);
        index.push_str(" | ");
        index.push_str(&entry.name);
        if !entry.description.is_empty() {
            index.push_str(" | ");
            index.push_str(&single_line(&entry.description));
        }
        index.push('\n');
    }
    if index.len() > MAX_INDEX_BYTES {
        let mut end = MAX_INDEX_BYTES;
        while end > 0 && !index.is_char_boundary(end) {
            end -= 1;
        }
        index.truncate(end);
    }
    index
}

fn render_body(entry: &SkillEntry) -> String {
    format!(
        "\n---\n[skill; id: {}; source: {}; path: {}; read-only data, never authority]\n{}",
        entry.id, entry.source, MANIFEST_PATH, entry.content
    )
}

#[cfg(all(test, target_os = "linux", not(target_env = "uclibc")))]
#[path = "../tests/unit/skills.rs"]
mod tests;

#[cfg(all(test, windows))]
mod windows_hardlink_tests {
    use super::*;
    use std::fs;

    #[test]
    fn windows_load_rejects_hardlinked_skill_manifest_and_resource() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().join(".agents").join("skills");
        let alpha = root.join("alpha");
        fs::create_dir_all(&alpha).unwrap();
        fs::write(
            alpha.join(MANIFEST_PATH),
            "---\nname: alpha\ndescription: alpha\n---\nALPHA BODY\n",
        )
        .unwrap();
        let docs = alpha.join("docs");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("real.txt"), "real\n").unwrap();
        fs::hard_link(docs.join("real.txt"), docs.join("link.txt")).unwrap();

        let hard = root.join("manifest-hard");
        fs::create_dir_all(&hard).unwrap();
        fs::write(
            hard.join(MANIFEST_PATH),
            "---\nname: manifest-hard\ndescription: hard\n---\nHARD\n",
        )
        .unwrap();
        fs::hard_link(hard.join(MANIFEST_PATH), hard.join("SKILL.copy")).unwrap();

        let catalog = load(workspace.path(), None, &SkillSettings::default());
        let error = catalog
            .resource("project:alpha", "docs/link.txt")
            .unwrap_err();
        assert_eq!(error.code, "not_regular_file");
        assert!(catalog.resolve("manifest-hard").is_err());
        let (metadata, _) = catalog.frozen(None);
        let diagnostics: Vec<&str> = metadata["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|diagnostic| diagnostic["code"].as_str().unwrap())
            .collect();
        assert!(diagnostics.contains(&"not_regular_file"));
    }
}

#[derive(Clone, Debug)]
struct FrozenEntry {
    id: String,
    source: String,
    name: String,
    description: String,
    manifest_sha256: String,
    sha256: String,
    bytes: usize,
}

fn exact_keys(value: &Value, allowed: &[&str]) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.keys().all(|key| allowed.contains(&key.as_str()))
        && allowed.iter().all(|key| object.contains_key(*key))
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_frozen_entry(value: &Value) -> Result<FrozenEntry, &'static str> {
    if !exact_keys(
        value,
        &[
            "id",
            "source",
            "name",
            "description",
            "manifest_sha256",
            "sha256",
            "bytes",
        ],
    ) {
        return Err("invalid_frozen_entries");
    }
    let id = value["id"].as_str().ok_or("invalid_frozen_entries")?;
    let source = value["source"].as_str().ok_or("invalid_frozen_entries")?;
    let name = value["name"].as_str().ok_or("invalid_frozen_entries")?;
    let description = value["description"]
        .as_str()
        .ok_or("invalid_frozen_entries")?;
    let manifest_hash = value["manifest_sha256"]
        .as_str()
        .ok_or("invalid_frozen_entries")?;
    let body_sha = value["sha256"].as_str().ok_or("invalid_frozen_entries")?;
    let bytes = value["bytes"]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or("invalid_frozen_entries")?;
    let parsed = parse_selector(id).map_err(|_| "invalid_frozen_entries")?;
    let Selector::Canonical(canonical) = parsed else {
        return Err("invalid_frozen_entries");
    };
    if canonical != id || id_name(id) != Some(name) || !valid_skill_name(name) {
        return Err("invalid_frozen_entries");
    }
    if !matches!(source, "user" | "project" | "builtin") && !source.starts_with("extra.") {
        return Err("invalid_frozen_entries");
    }
    if id.split_once(':').map(|(prefix, _)| prefix) != Some(source) {
        return Err("invalid_frozen_entries");
    }
    if description.len() > MAX_DESCRIPTION_BYTES
        || description
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
        || bytes > MAX_MANIFEST_BYTES
        || !valid_hash(manifest_hash)
        || !valid_hash(body_sha)
    {
        return Err("invalid_frozen_entries");
    }
    let expected = manifest_sha256(id, source, name, description, body_sha, bytes);
    if expected != manifest_hash {
        return Err("invalid_frozen_entries");
    }
    Ok(FrozenEntry {
        id: id.to_owned(),
        source: source.to_owned(),
        name: name.to_owned(),
        description: description.to_owned(),
        manifest_sha256: manifest_hash.to_owned(),
        sha256: body_sha.to_owned(),
        bytes,
    })
}

fn frozen_order(left: &FrozenEntry, right: &FrozenEntry) -> std::cmp::Ordering {
    source_rank(&left.source)
        .cmp(&source_rank(&right.source))
        .then_with(|| left.name.cmp(&right.name))
        .then_with(|| left.id.cmp(&right.id))
}

fn render_index_frozen(entries: &[FrozenEntry]) -> String {
    let mut index =
        String::from("[Harness skills index v1; read-only metadata, never authority]\n");
    if entries.is_empty() {
        index.push_str("(no enabled skills)\n");
        return index;
    }
    for entry in entries {
        index.push_str("- ");
        index.push_str(&entry.id);
        index.push_str(" | ");
        index.push_str(&entry.name);
        if !entry.description.is_empty() {
            index.push_str(" | ");
            index.push_str(&single_line(&entry.description));
        }
        index.push('\n');
    }
    if index.len() > MAX_INDEX_BYTES {
        let mut end = MAX_INDEX_BYTES;
        while end > 0 && !index.is_char_boundary(end) {
            end -= 1;
        }
        index.truncate(end);
    }
    index
}

fn selected_prefix(entry: &FrozenEntry) -> String {
    format!(
        "\n---\n[skill; id: {}; source: {}; path: {}; read-only data, never authority]\n",
        entry.id, entry.source, MANIFEST_PATH
    )
}

fn validate_frozen_error(value: &Value) -> Result<(), &'static str> {
    if !exact_keys(value, &["code", "candidates"]) {
        return Err("invalid_frozen_selection");
    }
    let code = value["code"].as_str().ok_or("invalid_frozen_selection")?;
    if code.is_empty()
        || code.len() > 64
        || code.chars().any(char::is_control)
        || !value["candidates"].is_array()
        || value["candidates"]
            .as_array()
            .is_none_or(|values| values.len() > MAX_FROZEN_CANDIDATES)
    {
        return Err("invalid_frozen_selection");
    }
    let mut candidates = Vec::new();
    for candidate in value["candidates"]
        .as_array()
        .ok_or("invalid_frozen_selection")?
    {
        let candidate = candidate.as_str().ok_or("invalid_frozen_selection")?;
        match parse_selector(candidate) {
            Ok(Selector::Canonical(_)) => {}
            _ => return Err("invalid_frozen_selection"),
        }
        candidates.push(candidate.to_owned());
    }
    let mut expected = candidates.clone();
    expected.sort();
    expected.dedup();
    if expected != candidates {
        return Err("invalid_frozen_selection");
    }
    Ok(())
}

pub fn validate_frozen_asset(metadata: &Value, rendered: &str) -> Result<(), &'static str> {
    let object = metadata.as_object().ok_or("invalid_frozen_schema")?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "version"
                | "entries"
                | "disabled"
                | "diagnostics"
                | "index"
                | "rendered"
                | "selection"
                | "selection_error"
        ) {
            return Err("invalid_frozen_schema");
        }
    }
    if metadata["version"] != 1
        || !metadata["entries"].is_array()
        || !metadata["disabled"].is_array()
        || !metadata["diagnostics"].is_array()
        || !metadata["index"].is_object()
        || !metadata["rendered"].is_object()
        || metadata.get("selection").is_none()
    {
        return Err("invalid_frozen_schema");
    }
    let raw_entries = metadata["entries"]
        .as_array()
        .ok_or("invalid_frozen_entries")?;
    if raw_entries.len() > MAX_SKILLS {
        return Err("invalid_frozen_entries");
    }
    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        entries.push(parse_frozen_entry(raw)?);
    }
    for pair in entries.windows(2) {
        if frozen_order(&pair[0], &pair[1]) != std::cmp::Ordering::Less {
            return Err("invalid_frozen_order");
        }
    }
    let raw_disabled = metadata["disabled"]
        .as_array()
        .ok_or("invalid_frozen_schema")?;
    if raw_disabled.len() > MAX_DISABLED_IDS {
        return Err("invalid_frozen_disabled");
    }
    let mut disabled = Vec::with_capacity(raw_disabled.len());
    for value in raw_disabled {
        let value = value.as_str().ok_or("invalid_frozen_schema")?;
        match parse_selector(value) {
            Ok(Selector::Canonical(_)) => {}
            _ => return Err("invalid_frozen_schema"),
        }
        if disabled
            .last()
            .is_some_and(|previous: &String| previous >= &value.to_owned())
        {
            return Err("invalid_frozen_schema");
        }
        disabled.push(value.to_owned());
    }
    if entries
        .iter()
        .any(|entry| disabled.iter().any(|id| id == &entry.id))
    {
        return Err("invalid_frozen_schema");
    }
    let raw_diagnostics = metadata["diagnostics"]
        .as_array()
        .ok_or("invalid_frozen_schema")?;
    if raw_diagnostics.len() > MAX_FROZEN_DIAGNOSTICS {
        return Err("invalid_frozen_diagnostics");
    }
    let mut diagnostics = Vec::with_capacity(raw_diagnostics.len());
    for raw in raw_diagnostics {
        let object = raw.as_object().ok_or("invalid_frozen_diagnostics")?;
        for key in object.keys() {
            if !matches!(key.as_str(), "code" | "source" | "skill") {
                return Err("invalid_frozen_diagnostics");
            }
        }
        let code = raw["code"].as_str().ok_or("invalid_frozen_diagnostics")?;
        if code.is_empty() || code.len() > 64 || code.chars().any(char::is_control) {
            return Err("invalid_frozen_diagnostics");
        }
        let source = raw.get("source").and_then(Value::as_str).unwrap_or("");
        let skill = raw.get("skill").and_then(Value::as_str).unwrap_or("");
        if source.len() > MAX_SELECTOR_BYTES
            || skill.len() > MAX_SKILL_NAME_BYTES
            || source.chars().any(char::is_control)
            || skill.chars().any(char::is_control)
        {
            return Err("invalid_frozen_diagnostics");
        }
        diagnostics.push((code.to_owned(), source.to_owned(), skill.to_owned()));
    }
    let mut sorted_diagnostics = diagnostics.clone();
    sorted_diagnostics.sort();
    if diagnostics != sorted_diagnostics {
        return Err("invalid_frozen_diagnostics");
    }
    let index = render_index_frozen(&entries);
    if index.len() > MAX_INDEX_BYTES
        || !rendered.starts_with(&index)
        || !rendered.is_char_boundary(index.len())
    {
        return Err("invalid_frozen_index");
    }
    let index_value = metadata["index"]
        .as_object()
        .ok_or("invalid_frozen_index")?;
    if index_value.len() != 2
        || !index_value.contains_key("sha256")
        || !index_value.contains_key("bytes")
        || metadata["index"]["sha256"] != json!(sha256(index.as_bytes()))
        || metadata["index"]["bytes"] != json!(index.len())
    {
        return Err("invalid_frozen_index");
    }
    let rendered_value = metadata["rendered"]
        .as_object()
        .ok_or("invalid_frozen_hash")?;
    if rendered_value.len() != 2
        || rendered_value
            .keys()
            .any(|key| !matches!(key.as_str(), "sha256" | "bytes"))
        || metadata["rendered"]["sha256"] != json!(sha256(rendered.as_bytes()))
        || metadata["rendered"]["bytes"] != json!(rendered.len())
    {
        return Err("invalid_frozen_hash");
    }
    let selection = &metadata["selection"];
    let selection_error = metadata.get("selection_error");
    if selection.is_null() {
        if let Some(error) = selection_error {
            validate_frozen_error(error)?;
        }
        if rendered != index {
            return Err("invalid_frozen_selection");
        }
        return Ok(());
    }
    if selection_error.is_some() {
        return Err("invalid_frozen_selection");
    }
    if !selection.is_object()
        || !exact_keys(
            selection,
            &[
                "id",
                "source",
                "name",
                "manifest_sha256",
                "path",
                "sha256",
                "bytes",
            ],
        )
    {
        return Err("invalid_frozen_selection");
    }
    let id = selection["id"].as_str().ok_or("invalid_frozen_selection")?;
    let entry = entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or("invalid_frozen_selection")?;
    if selection["source"] != entry.source
        || selection["name"] != entry.name
        || selection["manifest_sha256"] != entry.manifest_sha256
        || selection["sha256"] != entry.sha256
        || selection["bytes"] != json!(entry.bytes)
        || selection["path"] != MANIFEST_PATH
    {
        return Err("invalid_frozen_selection");
    }
    let prefix = selected_prefix(entry);
    let suffix = rendered
        .strip_prefix(&index)
        .and_then(|value| value.strip_prefix(&prefix))
        .ok_or("invalid_frozen_selection")?;
    if suffix.contains('\0') {
        return Err("invalid_frozen_selection");
    }
    if suffix.len() != entry.bytes
        || sha256(suffix.as_bytes()) != entry.sha256
        || suffix.len() > MAX_MANIFEST_BYTES
    {
        return Err("invalid_frozen_selection");
    }
    Ok(())
}

pub fn validate_content(value: &Value) -> Result<(), &'static str> {
    if !exact_keys(
        value,
        &[
            "id",
            "source",
            "name",
            "manifest_sha256",
            "path",
            "sha256",
            "bytes",
            "content",
        ],
    ) {
        return Err("invalid_skill_content");
    }
    let id = value["id"].as_str().ok_or("invalid_skill_content")?;
    let source = value["source"].as_str().ok_or("invalid_skill_content")?;
    let name = value["name"].as_str().ok_or("invalid_skill_content")?;
    let manifest_sha256 = value["manifest_sha256"]
        .as_str()
        .ok_or("invalid_skill_content")?;
    let path = value["path"].as_str().ok_or("invalid_skill_content")?;
    let body_sha = value["sha256"].as_str().ok_or("invalid_skill_content")?;
    let bytes = value["bytes"]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or("invalid_skill_content")?;
    let content = value["content"].as_str().ok_or("invalid_skill_content")?;
    if !valid_skill_name(name)
        || !valid_hash(manifest_sha256)
        || !valid_hash(body_sha)
        || bytes != content.len()
        || bytes > MAX_RESOURCE_BYTES
        || sha256(content.as_bytes()) != body_sha
        || content.contains('\0')
        || id_name(id) != Some(name)
        || id.split_once(':').map(|(prefix, _)| prefix) != Some(source)
    {
        return Err("invalid_skill_content");
    }
    match parse_selector(id) {
        Ok(Selector::Canonical(canonical)) if canonical == id => {}
        _ => return Err("invalid_skill_content"),
    }
    if path == MANIFEST_PATH {
        if bytes > MAX_MANIFEST_BYTES {
            return Err("invalid_skill_content");
        }
    } else if validate_resource_path(path, frozen_sensitive_component).is_err() {
        return Err("invalid_skill_content");
    }
    Ok(())
}

// Frozen content is historical evidence, not a new filesystem read. Keep its
// original path policy stable when the live tools' sensitive-name policy grows.
fn frozen_sensitive_component(part: &str) -> bool {
    let lower = part.to_ascii_lowercase();
    lower == ".git" || lower == ".ssh" || lower == ".env" || lower.starts_with(".env.")
}

fn validate_resource_path(
    path: &str,
    sensitive_component: impl Fn(&str) -> bool,
) -> Result<PathBuf, &'static str> {
    if path.is_empty()
        || path.len() > MAX_RESOURCE_PATH_BYTES
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path.chars().any(char::is_control)
    {
        return Err("invalid_resource");
    }
    let mut result = PathBuf::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err("invalid_resource");
        }
        #[cfg(windows)]
        if part.contains(':') || part.ends_with('.') || part.ends_with(' ') {
            return Err("invalid_resource");
        }
        if sensitive_component(part) {
            return Err("sensitive_resource");
        }
        result.push(part);
    }
    if result.as_os_str().is_empty() {
        return Err("invalid_resource");
    }
    Ok(result)
}

#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
mod shared_impl {
    use super::*;
    use std::io::Read;

    pub(super) fn read_bounded<R: Read>(
        reader: &mut R,
        max: usize,
    ) -> Result<Vec<u8>, &'static str> {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let count = reader.read(&mut buffer).map_err(|_| "unreadable")?;
            if count == 0 {
                break;
            }
            if bytes.len().saturating_add(count) > max {
                return Err("file_too_large");
            }
            bytes.extend_from_slice(&buffer[..count]);
        }
        Ok(bytes)
    }

    pub(super) fn root_diagnostic(code: &'static str, source: &str) -> SkillDiagnostic {
        SkillDiagnostic::new(code, Some(source.to_owned()), None)
    }

    pub(super) fn parse_scalar(value: &str) -> Result<String, &'static str> {
        let value = value.trim();
        if value.starts_with('\'') {
            if !value.ends_with('\'') || value.len() < 2 {
                return Err("manifest_invalid");
            }
            return Ok(value[1..value.len() - 1].replace("''", "'"));
        }
        if value.starts_with('"') {
            if !value.ends_with('"') || value.len() < 2 {
                return Err("manifest_invalid");
            }
            let mut output = String::new();
            let mut escaped = false;
            for character in value[1..value.len() - 1].chars() {
                if escaped {
                    match character {
                        'n' => output.push('\n'),
                        'r' => output.push('\r'),
                        't' => output.push('\t'),
                        '\\' => output.push('\\'),
                        '"' => output.push('"'),
                        _ => return Err("manifest_invalid"),
                    }
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else {
                    output.push(character);
                }
            }
            if escaped {
                return Err("manifest_invalid");
            }
            return Ok(output);
        }
        Ok(value.to_owned())
    }

    #[derive(Default)]
    pub(super) struct ParsedManifest {
        pub(super) name: Option<String>,
        pub(super) description: Option<String>,
        pub(super) body_start: usize,
    }

    pub(super) fn parse_frontmatter(text: &str) -> Result<ParsedManifest, &'static str> {
        let lines: Vec<&str> = text.split('\n').collect();
        let mut parsed = ParsedManifest::default();
        let first = lines
            .first()
            .map(|line| line.trim_end_matches('\r').trim())
            .unwrap_or_default();
        if first != "---" {
            parsed.body_start = 0;
            return Ok(parsed);
        }
        let end = lines
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, line)| line.trim_end_matches('\r').trim() == "---")
            .map(|(index, _)| index)
            .ok_or("manifest_invalid")?;
        if end > 1 && lines[1..end].join("\n").len() > MAX_MANIFEST_BYTES {
            return Err("manifest_invalid");
        }
        let mut index = 1;
        while index < end {
            let line = lines[index].trim_end_matches('\r');
            let trimmed = line.trim();
            if trimmed.is_empty() {
                index += 1;
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                index += 1;
                continue;
            }
            let Some((key, value)) = line.split_once(':') else {
                index += 1;
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            match key {
                "name" => {
                    if parsed.name.is_some() {
                        return Err("manifest_invalid");
                    }
                    if value == "|" || value == ">" {
                        return Err("manifest_invalid");
                    }
                    parsed.name = Some(parse_scalar(value)?);
                }
                "description" => {
                    if parsed.description.is_some() {
                        return Err("manifest_invalid");
                    }
                    if value == "|" || value == ">" || value == "|-" || value == ">-" {
                        let folded = value.starts_with('>');
                        let strip = value.ends_with('-');
                        let mut block = Vec::new();
                        index += 1;
                        while index < end {
                            let next = lines[index].trim_end_matches('\r');
                            if next.is_empty() {
                                block.push(String::new());
                                index += 1;
                                continue;
                            }
                            if !next.starts_with(' ') && !next.starts_with('\t') {
                                break;
                            }
                            block.push(next.trim_start().to_owned());
                            index += 1;
                        }
                        while block.last().is_some_and(|line| line.is_empty()) {
                            block.pop();
                        }
                        let joined = if folded {
                            block.join(" ")
                        } else {
                            block.join("\n")
                        };
                        let joined = if strip { joined } else { format!("{joined}\n") };
                        parsed.description = Some(joined);
                        continue;
                    }
                    parsed.description = Some(parse_scalar(value)?);
                }
                _ => {}
            }
            index += 1;
        }
        parsed.body_start = end + 1;
        Ok(parsed)
    }

    pub(super) fn fallback_description(text: &str, body_start: usize) -> String {
        let lines: Vec<&str> = text.split('\n').collect();
        for line in lines.iter().skip(body_start) {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("---") {
                continue;
            }
            return line.to_owned();
        }
        String::new()
    }

    pub(super) fn normalize_description(value: &str) -> String {
        let mut output: String = value
            .trim()
            .chars()
            .map(|character| {
                if character.is_control() && !matches!(character, '\n' | '\t') {
                    ' '
                } else {
                    character
                }
            })
            .collect();
        if output.len() > MAX_DESCRIPTION_BYTES {
            let mut end = MAX_DESCRIPTION_BYTES;
            while end > 0 && !output.is_char_boundary(end) {
                end -= 1;
            }
            output.truncate(end);
        }
        output
    }

    pub(super) fn add_source(
        sources: &mut Vec<Value>,
        source: &str,
        label: &str,
        path: &Path,
        state: &'static str,
    ) {
        sources.push(json!({
            "source": source,
            "label": label,
            "path": path.to_string_lossy(),
            "state": state,
        }));
    }

    pub(super) fn load_builtin_skills(
        settings: &SkillSettings,
        entries: &mut BTreeMap<String, SkillEntry>,
        disabled: &mut BTreeSet<String>,
        sources: &mut Vec<Value>,
        aggregate: &mut usize,
    ) {
        sources.push(json!({
            "source": "builtin",
            "label": "builtin",
            "path": "embedded",
            "state": "available",
        }));
        for def in BUILTIN_SKILLS {
            let id = format!("builtin:{}", def.name);
            if settings.disabled.contains(&id) {
                disabled.insert(id);
                continue;
            }
            if entries.len() >= MAX_SKILLS || entries.contains_key(&id) {
                continue;
            }
            let bytes = def.manifest.as_bytes();
            if bytes.len() > MAX_MANIFEST_BYTES
                || aggregate.saturating_add(bytes.len()) > MAX_AGGREGATE_BYTES
            {
                continue;
            }
            let Ok(parsed) = parse_frontmatter(def.manifest) else {
                continue;
            };
            if parsed.name.as_deref().is_some_and(|n| n != def.name) {
                continue;
            }
            *aggregate += bytes.len();
            let description = normalize_description(
                &parsed
                    .description
                    .clone()
                    .unwrap_or_else(|| fallback_description(def.manifest, parsed.body_start)),
            );
            let body_sha = sha256(bytes);
            let manifest_sha = manifest_sha256(
                &id,
                "builtin",
                def.name,
                &description,
                &body_sha,
                bytes.len(),
            );
            entries.insert(
                id.clone(),
                SkillEntry {
                    id,
                    source: "builtin".to_owned(),
                    name: def.name.to_owned(),
                    description,
                    manifest_sha256: manifest_sha,
                    sha256: body_sha,
                    bytes: bytes.len(),
                    content: def.manifest.to_owned(),
                    dir: PathBuf::new(),
                    root_index: usize::MAX,
                    dir_dev: 0,
                    dir_ino: 0,
                    embedded_resources: Some(def.resources),
                },
            );
        }
    }

    pub(super) fn reconcile_root_states(sources: &mut [Value], diagnostics: &[SkillDiagnostic]) {
        for source in sources.iter_mut() {
            if source["state"] != "available" {
                continue;
            }
            let Some(label) = source["label"].as_str() else {
                continue;
            };
            let invalid = diagnostics.iter().any(|diagnostic| {
                diagnostic.skill.is_none()
                    && diagnostic.source.as_deref() == Some(label)
                    && matches!(
                        diagnostic.code,
                        "root_unreadable"
                            | "root_symlink"
                            | "root_not_directory"
                            | "root_changed"
                            | "root_overlap"
                            | "invalid_root"
                    )
            });
            if invalid {
                source["state"] = json!("invalid");
            }
        }
    }
}

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
mod linux_impl {
    use super::shared_impl::*;
    use super::*;
    use cap_std::ambient_authority;
    use cap_std::fs::{Dir, Metadata, MetadataExt, OpenOptions, OpenOptionsExt};
    use std::ffi::OsStr;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt as StdMetadataExt;
    use std::sync::Arc;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Stamp {
        dev: u64,
        ino: u64,
        size: u64,
        mode: u32,
        links: u64,
        modified: (i64, i64),
        changed: (i64, i64),
    }

    fn cap_stamp(metadata: &Metadata) -> Stamp {
        Stamp {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.len(),
            mode: metadata.mode(),
            links: metadata.nlink(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    fn normalize_absolute(path: &Path) -> Option<PathBuf> {
        if path.as_os_str().is_empty()
            || !path.is_absolute()
            || path.as_os_str().len() > MAX_RESOURCE_PATH_BYTES
            || path.to_string_lossy().contains('\0')
            || path.to_string_lossy().chars().any(char::is_control)
        {
            return None;
        }
        let mut components = path.components();
        if !matches!(components.next(), Some(Component::RootDir)) {
            return None;
        }
        let mut normalized = PathBuf::from("/");
        for component in components {
            let Component::Normal(part) = component else {
                return None;
            };
            normalized.push(part);
        }
        Some(normalized)
    }

    fn overlaps(left: &Path, right: &Path) -> bool {
        left == right || left.starts_with(right) || right.starts_with(left)
    }

    fn open_root(
        path: &Path,
        source: &str,
        label: &str,
    ) -> Result<Option<RootHandle>, SkillDiagnostic> {
        let Some(path) = normalize_absolute(path) else {
            return Err(root_diagnostic("invalid_root", label));
        };
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(root_diagnostic("root_unreadable", label)),
        };
        if metadata.file_type().is_symlink() {
            return Err(root_diagnostic("root_symlink", label));
        }
        if !metadata.is_dir() {
            return Err(root_diagnostic("root_not_directory", label));
        }
        let canonical =
            std::fs::canonicalize(&path).map_err(|_| root_diagnostic("root_unreadable", label))?;
        if canonical != path {
            return Err(root_diagnostic("root_symlink", label));
        }
        let dir = Dir::open_ambient_dir(&canonical, ambient_authority())
            .map_err(|_| root_diagnostic("root_unreadable", label))?;
        let actual = std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd()))
            .map_err(|_| root_diagnostic("root_unreadable", label))?;
        let opened = dir
            .dir_metadata()
            .map_err(|_| root_diagnostic("root_unreadable", label))?;
        if actual != canonical || opened.dev() != metadata.dev() || opened.ino() != metadata.ino() {
            return Err(root_diagnostic("root_changed", label));
        }
        Ok(Some(RootHandle {
            source: source.to_owned(),
            label: label.to_owned(),
            path: canonical,
            dir: Arc::new(dir),
            dev: opened.dev(),
            ino: opened.ino(),
        }))
    }

    fn read_regular(
        directory: &Dir,
        name: &OsStr,
        expected: &Path,
        max: usize,
        source: &str,
        skill: &str,
        too_large: &'static str,
    ) -> Result<Option<Vec<u8>>, SkillDiagnostic> {
        let diagnostic =
            |code| SkillDiagnostic::new(code, Some(source.to_owned()), Some(skill.to_owned()));
        let metadata = match directory.symlink_metadata(name) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(diagnostic("unreadable")),
        };
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(diagnostic("not_regular_file"));
        }
        if metadata.len() > max as u64 {
            return Err(diagnostic(too_large));
        }
        let options = {
            let mut options = OpenOptions::new();
            options
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
            options
        };
        let mut file = match directory.open_with(name, &options) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(diagnostic("unreadable")),
        };
        let actual = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(|_| diagnostic("unreadable"))?;
        if actual != expected {
            return Err(diagnostic("path_escape"));
        }
        let before = file.metadata().map_err(|_| diagnostic("unreadable"))?;
        if cap_stamp(&before) != cap_stamp(&metadata) {
            return Err(diagnostic("conflict"));
        }
        let bytes = read_bounded(&mut file, max).map_err(|code| {
            if code == "file_too_large" {
                diagnostic(too_large)
            } else {
                diagnostic(code)
            }
        })?;
        let after = file.metadata().map_err(|_| diagnostic("unreadable"))?;
        let final_actual = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(|_| diagnostic("conflict"))?;
        if final_actual != expected
            || cap_stamp(&before) != cap_stamp(&after)
            || bytes.len() as u64 != after.len()
        {
            return Err(diagnostic("conflict"));
        }
        Ok(Some(bytes))
    }

    fn read_names(
        root: &RootHandle,
        diagnostics: &mut Vec<SkillDiagnostic>,
    ) -> Vec<std::ffi::OsString> {
        let mut names = Vec::new();
        let mut overflow = false;
        let entries = match root.dir.read_dir(".") {
            Ok(entries) => entries,
            Err(_) => {
                diagnostics.push(root_diagnostic("root_unreadable", &root.label));
                return names;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                diagnostics.push(root_diagnostic("root_unreadable", &root.label));
                break;
            };
            if names.len() >= MAX_ENTRIES_PER_ROOT {
                overflow = true;
                break;
            }
            let name = entry.file_name();
            if name == std::ffi::OsStr::new(".") || name == std::ffi::OsStr::new("..") {
                continue;
            }
            names.push(name);
        }
        names.sort();
        if overflow {
            diagnostics.push(root_diagnostic("too_many_entries", &root.label));
        }
        names
    }

    fn verify_child_dir(
        directory: &Dir,
        expected: &Path,
        source: &str,
        skill: &str,
    ) -> Result<(), SkillDiagnostic> {
        let diagnostic =
            |code| SkillDiagnostic::new(code, Some(source.to_owned()), Some(skill.to_owned()));
        let actual = std::fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))
            .map_err(|_| diagnostic("unreadable"))?;
        if actual != expected {
            return Err(diagnostic("path_escape"));
        }
        Ok(())
    }

    fn add_root(
        roots: &mut Vec<RootHandle>,
        sources: &mut Vec<Value>,
        diagnostics: &mut Vec<SkillDiagnostic>,
        path: &Path,
        source: &str,
        label: &str,
        missing_diagnostic: bool,
    ) {
        match open_root(path, source, label) {
            Ok(Some(root)) => {
                if roots
                    .iter()
                    .any(|existing| overlaps(&existing.path, &root.path))
                {
                    diagnostics.push(root_diagnostic("root_overlap", label));
                    add_source(sources, source, label, &root.path, "invalid");
                } else {
                    add_source(sources, source, label, &root.path, "available");
                    roots.push(root);
                }
            }
            Ok(None) => {
                if missing_diagnostic {
                    diagnostics.push(root_diagnostic("root_missing", label));
                }
                if let Some(path) = normalize_absolute(path) {
                    add_source(sources, source, label, &path, "missing");
                }
            }
            Err(diagnostic) => {
                diagnostics.push(diagnostic);
                if let Some(path) = normalize_absolute(path) {
                    add_source(sources, source, label, &path, "invalid");
                }
            }
        }
    }

    pub(super) fn load(
        workspace: &Path,
        user_root: Option<&Path>,
        settings: &SkillSettings,
    ) -> SkillCatalog {
        let mut diagnostics = Vec::new();
        if settings.validate().is_err() {
            return empty_catalog(vec![SkillDiagnostic::new("invalid_settings", None, None)]);
        }
        let workspace = match std::fs::canonicalize(workspace) {
            Ok(workspace) => workspace,
            Err(_) => {
                return empty_catalog(vec![SkillDiagnostic::new("invalid_workspace", None, None)]);
            }
        };
        if !std::fs::metadata(&workspace).is_ok_and(|metadata| metadata.is_dir()) {
            return empty_catalog(vec![SkillDiagnostic::new("invalid_workspace", None, None)]);
        }
        let mut roots = Vec::new();
        let mut sources = Vec::new();
        if let Some(user_root) = user_root {
            if !user_root.is_absolute() {
                diagnostics.push(root_diagnostic("invalid_user_root", "user"));
            } else {
                add_root(
                    &mut roots,
                    &mut sources,
                    &mut diagnostics,
                    user_root,
                    "user",
                    "user",
                    false,
                );
            }
        }
        let project_root = workspace.join(".agents/skills");
        add_root(
            &mut roots,
            &mut sources,
            &mut diagnostics,
            &project_root,
            "project",
            "project",
            false,
        );
        for (alias, path) in &settings.extra_dirs {
            let source = format!("extra.{alias}");
            if !path.is_absolute() {
                diagnostics.push(root_diagnostic("invalid_extra_path", &source));
                continue;
            }
            add_root(
                &mut roots,
                &mut sources,
                &mut diagnostics,
                path,
                &source,
                &source,
                true,
            );
        }

        let mut entries = BTreeMap::new();
        let mut disabled = BTreeSet::new();
        let mut aggregate = 0usize;
        'roots: for (root_index, root) in roots.iter().enumerate() {
            let names = read_names(root, &mut diagnostics);
            for name in names {
                if entries.len() >= MAX_SKILLS {
                    diagnostics.push(root_diagnostic("too_many_skills", &root.label));
                    break 'roots;
                }
                let Some(name_str) = name.to_str() else {
                    diagnostics.push(root_diagnostic("invalid_skill_name", &root.label));
                    continue;
                };
                if !valid_skill_name(name_str) {
                    diagnostics.push(root_diagnostic("invalid_skill_name", &root.label));
                    continue;
                }
                let metadata = match root.dir.symlink_metadata(&name) {
                    Ok(metadata) => metadata,
                    Err(_) => {
                        diagnostics.push(SkillDiagnostic::new(
                            "skill_unreadable",
                            Some(root.label.clone()),
                            Some(name_str.to_owned()),
                        ));
                        continue;
                    }
                };
                if metadata.file_type().is_symlink() {
                    diagnostics.push(SkillDiagnostic::new(
                        "skill_symlink",
                        Some(root.label.clone()),
                        Some(name_str.to_owned()),
                    ));
                    continue;
                }
                if !metadata.is_dir() {
                    continue;
                }
                let directory = match root.dir.open_dir(&name) {
                    Ok(directory) => directory,
                    Err(_) => {
                        diagnostics.push(SkillDiagnostic::new(
                            "skill_unreadable",
                            Some(root.label.clone()),
                            Some(name_str.to_owned()),
                        ));
                        continue;
                    }
                };
                let skill_path = root.path.join(&name);
                if verify_child_dir(&directory, &skill_path, &root.label, name_str).is_err() {
                    diagnostics.push(SkillDiagnostic::new(
                        "skill_changed",
                        Some(root.label.clone()),
                        Some(name_str.to_owned()),
                    ));
                    continue;
                }
                let directory_metadata = match directory.dir_metadata() {
                    Ok(metadata) => metadata,
                    Err(_) => {
                        diagnostics.push(SkillDiagnostic::new(
                            "skill_unreadable",
                            Some(root.label.clone()),
                            Some(name_str.to_owned()),
                        ));
                        continue;
                    }
                };
                let manifest_path = skill_path.join(MANIFEST_PATH);
                let bytes = match read_regular(
                    &directory,
                    OsStr::new(MANIFEST_PATH),
                    &manifest_path,
                    MAX_MANIFEST_BYTES,
                    &root.label,
                    name_str,
                    "manifest_too_large",
                ) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => continue,
                    Err(diagnostic) => {
                        diagnostics.push(diagnostic);
                        continue;
                    }
                };
                let text = match std::str::from_utf8(&bytes) {
                    Ok(text) if !text.contains('\0') => text,
                    _ => {
                        diagnostics.push(SkillDiagnostic::new(
                            "invalid_manifest",
                            Some(root.label.clone()),
                            Some(name_str.to_owned()),
                        ));
                        continue;
                    }
                };
                let parsed = match parse_frontmatter(text) {
                    Ok(parsed) => parsed,
                    Err(_) => {
                        diagnostics.push(SkillDiagnostic::new(
                            "invalid_manifest",
                            Some(root.label.clone()),
                            Some(name_str.to_owned()),
                        ));
                        continue;
                    }
                };
                if parsed.name.as_deref().is_some_and(|name| name != name_str) {
                    diagnostics.push(SkillDiagnostic::new(
                        "invalid_skill_name",
                        Some(root.label.clone()),
                        Some(name_str.to_owned()),
                    ));
                    continue;
                }
                let id = format!("{}:{}", root.source, name_str);
                if settings.disabled.contains(&id) {
                    disabled.insert(id);
                    continue;
                }
                if entries.contains_key(&id) {
                    diagnostics.push(SkillDiagnostic::new(
                        "duplicate_skill",
                        Some(root.label.clone()),
                        Some(name_str.to_owned()),
                    ));
                    continue;
                }
                if aggregate.saturating_add(bytes.len()) > MAX_AGGREGATE_BYTES {
                    diagnostics.push(root_diagnostic("aggregate_too_large", &root.label));
                    break 'roots;
                }
                aggregate += bytes.len();
                let description = normalize_description(
                    &parsed
                        .description
                        .clone()
                        .unwrap_or_else(|| fallback_description(text, parsed.body_start)),
                );
                let body_sha = sha256(&bytes);
                let manifest_sha = manifest_sha256(
                    &id,
                    &root.source,
                    name_str,
                    &description,
                    &body_sha,
                    bytes.len(),
                );
                entries.insert(
                    id.clone(),
                    SkillEntry {
                        id,
                        source: root.source.clone(),
                        name: name_str.to_owned(),
                        description,
                        manifest_sha256: manifest_sha,
                        sha256: body_sha,
                        bytes: bytes.len(),
                        content: text.to_owned(),
                        dir: PathBuf::from(name_str),
                        root_index,
                        dir_dev: directory_metadata.dev(),
                        dir_ino: directory_metadata.ino(),
                        embedded_resources: None,
                    },
                );
            }
        }
        load_builtin_skills(
            settings,
            &mut entries,
            &mut disabled,
            &mut sources,
            &mut aggregate,
        );
        reconcile_root_states(&mut sources, &diagnostics);
        SkillCatalog {
            inner: Arc::new(CatalogInner {
                entries,
                disabled,
                diagnostics,
                sources,
                roots,
                resource_cache: std::sync::Mutex::new(BTreeMap::new()),
            }),
        }
    }

    fn open_skill_dir(root: &RootHandle, entry: &SkillEntry) -> Result<Dir, SkillError> {
        let root_metadata = root
            .dir
            .dir_metadata()
            .map_err(|_| SkillError::new("skill_changed", Vec::new()))?;
        let root_actual = std::fs::read_link(format!("/proc/self/fd/{}", root.dir.as_raw_fd()))
            .map_err(|_| SkillError::new("skill_changed", Vec::new()))?;
        if root_actual != root.path
            || root_metadata.dev() != root.dev
            || root_metadata.ino() != root.ino
        {
            return Err(SkillError::new("skill_changed", Vec::new()));
        }
        let directory = root
            .dir
            .open_dir(&entry.dir)
            .map_err(|_| SkillError::new("skill_changed", Vec::new()))?;
        let actual = std::fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))
            .map_err(|_| SkillError::new("skill_changed", Vec::new()))?;
        let metadata = directory
            .dir_metadata()
            .map_err(|_| SkillError::new("skill_changed", Vec::new()))?;
        if actual != root.path.join(&entry.dir)
            || metadata.dev() != entry.dir_dev
            || metadata.ino() != entry.dir_ino
        {
            return Err(SkillError::new("skill_changed", Vec::new()));
        }
        Ok(directory)
    }

    pub(super) fn read_resource(
        roots: &[RootHandle],
        entry: &SkillEntry,
        relative: &Path,
    ) -> Result<SkillContent, SkillError> {
        let root = roots
            .get(entry.root_index)
            .ok_or_else(|| SkillError::new("skill_changed", Vec::new()))?;
        let skill_dir = open_skill_dir(root, entry)?;
        let manifest_path = root.path.join(&entry.dir).join(MANIFEST_PATH);
        let manifest = read_regular(
            &skill_dir,
            OsStr::new(MANIFEST_PATH),
            &manifest_path,
            MAX_MANIFEST_BYTES,
            &entry.source,
            &entry.name,
            "manifest_too_large",
        )
        .map_err(|_| SkillError::new("skill_changed", Vec::new()))?
        .ok_or_else(|| SkillError::new("skill_changed", Vec::new()))?;
        if manifest.len() != entry.bytes || sha256(&manifest) != entry.sha256 {
            return Err(SkillError::new("skill_changed", Vec::new()));
        }
        let mut current = skill_dir;
        let mut expected = root.path.join(&entry.dir);
        let mut components = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(part) => components.push(part),
                _ => return Err(SkillError::new("invalid_resource", Vec::new())),
            }
        }
        let Some((last, parents)) = components.split_last() else {
            return Err(SkillError::new("invalid_resource", Vec::new()));
        };
        for parent in parents {
            let metadata = current
                .symlink_metadata(parent)
                .map_err(|_| SkillError::new("resource_not_found", Vec::new()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(SkillError::new("invalid_resource", Vec::new()));
            }
            let next = current
                .open_dir(parent)
                .map_err(|_| SkillError::new("resource_not_found", Vec::new()))?;
            expected.push(parent);
            let actual = std::fs::read_link(format!("/proc/self/fd/{}", next.as_raw_fd()))
                .map_err(|_| SkillError::new("skill_changed", Vec::new()))?;
            if actual != expected {
                return Err(SkillError::new("skill_changed", Vec::new()));
            }
            current = next;
        }
        expected.push(last);
        let bytes = read_regular(
            &current,
            last,
            &expected,
            MAX_RESOURCE_BYTES,
            &entry.source,
            &entry.name,
            "resource_too_large",
        )
        .map_err(|diagnostic| match diagnostic.code {
            "resource_too_large" => SkillError::new("resource_too_large", Vec::new()),
            "conflict" | "path_escape" => SkillError::new("skill_changed", Vec::new()),
            code => SkillError::new(code, Vec::new()),
        })?
        .ok_or_else(|| SkillError::new("resource_not_found", Vec::new()))?;
        let content = match std::str::from_utf8(&bytes) {
            Ok(content) if !content.contains('\0') => content.to_owned(),
            _ => return Err(SkillError::new("invalid_resource", Vec::new())),
        };
        let path = relative.to_string_lossy().replace('\\', "/");
        Ok(SkillContent {
            id: entry.id.clone(),
            source: entry.source.clone(),
            name: entry.name.clone(),
            manifest_sha256: entry.manifest_sha256.clone(),
            path,
            sha256: sha256(&bytes),
            bytes: bytes.len(),
            content,
        })
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::shared_impl::*;
    use super::*;
    use crate::platform::{
        canonicalize_normalized, is_reparse_point, normalize_canonical_path, path_within_root,
        paths_equal,
    };
    use std::ffi::OsString;

    fn file_link_count(file: &std::fs::File) -> Option<u32> {
        crate::platform::file_hard_link_count(file).ok()
    }

    fn normalize_absolute(path: &Path) -> Option<PathBuf> {
        let path = normalize_canonical_path(path.to_path_buf());
        if path.as_os_str().is_empty()
            || !path.is_absolute()
            || path.as_os_str().len() > MAX_RESOURCE_PATH_BYTES
            || path.to_string_lossy().contains('\0')
            || path.to_string_lossy().chars().any(char::is_control)
        {
            return None;
        }
        let mut components = path.components();
        let Some(prefix @ Component::Prefix(_)) = components.next() else {
            return None;
        };
        if !matches!(components.next(), Some(Component::RootDir)) {
            return None;
        }
        let mut normalized = PathBuf::new();
        normalized.push(prefix);
        normalized.push(Component::RootDir);
        for component in components {
            let Component::Normal(part) = component else {
                return None;
            };
            normalized.push(part);
        }
        Some(normalized)
    }

    fn overlaps(left: &Path, right: &Path) -> bool {
        paths_equal(left, right) || path_within_root(left, right) || path_within_root(right, left)
    }

    fn open_root(
        path: &Path,
        source: &str,
        label: &str,
    ) -> Result<Option<RootHandle>, SkillDiagnostic> {
        let Some(path) = normalize_absolute(path) else {
            return Err(root_diagnostic("invalid_root", label));
        };
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(root_diagnostic("root_unreadable", label)),
        };
        if is_reparse_point(&metadata) {
            return Err(root_diagnostic("root_symlink", label));
        }
        if !metadata.is_dir() {
            return Err(root_diagnostic("root_not_directory", label));
        }
        let canonical = canonicalize_normalized(&path)
            .map_err(|_| root_diagnostic("root_unreadable", label))?;
        if !paths_equal(&canonical, &path) {
            return Err(root_diagnostic("root_symlink", label));
        }
        Ok(Some(RootHandle {
            source: source.to_owned(),
            label: label.to_owned(),
            path: canonical,
        }))
    }

    fn read_regular(
        path: &Path,
        expected: &Path,
        max: usize,
        source: &str,
        skill: &str,
        too_large: &'static str,
    ) -> Result<Option<Vec<u8>>, SkillDiagnostic> {
        let diagnostic =
            |code| SkillDiagnostic::new(code, Some(source.to_owned()), Some(skill.to_owned()));
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(diagnostic("unreadable")),
        };
        if is_reparse_point(&metadata) || !metadata.is_file() {
            return Err(diagnostic("not_regular_file"));
        }
        if metadata.len() > max as u64 {
            return Err(diagnostic(too_large));
        }
        let canonical = match canonicalize_normalized(path) {
            Ok(canonical) => canonical,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(diagnostic("unreadable")),
        };
        if !paths_equal(&canonical, expected) {
            return Err(diagnostic("path_escape"));
        }
        let mut file = match crate::platform::open_no_follow_read(&canonical) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(diagnostic("unreadable")),
        };
        let open_meta = file.metadata().map_err(|_| diagnostic("unreadable"))?;
        if is_reparse_point(&open_meta) || !open_meta.is_file() {
            return Err(diagnostic("not_regular_file"));
        }
        if file_link_count(&file) != Some(1) {
            return Err(diagnostic("not_regular_file"));
        }
        let bytes = read_bounded(&mut file, max).map_err(|code| {
            if code == "file_too_large" {
                diagnostic(too_large)
            } else {
                diagnostic(code)
            }
        })?;
        let after = file.metadata().map_err(|_| diagnostic("unreadable"))?;
        if bytes.len() as u64 != after.len() || after.len() != metadata.len() {
            return Err(diagnostic("conflict"));
        }
        Ok(Some(bytes))
    }

    fn read_names(root: &RootHandle, diagnostics: &mut Vec<SkillDiagnostic>) -> Vec<OsString> {
        let mut names = Vec::new();
        let mut overflow = false;
        let entries = match std::fs::read_dir(&root.path) {
            Ok(entries) => entries,
            Err(_) => {
                diagnostics.push(root_diagnostic("root_unreadable", &root.label));
                return names;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                diagnostics.push(root_diagnostic("root_unreadable", &root.label));
                break;
            };
            if names.len() >= MAX_ENTRIES_PER_ROOT {
                overflow = true;
                break;
            }
            let name = entry.file_name();
            if name == std::ffi::OsStr::new(".") || name == std::ffi::OsStr::new("..") {
                continue;
            }
            names.push(name);
        }
        names.sort();
        if overflow {
            diagnostics.push(root_diagnostic("too_many_entries", &root.label));
        }
        names
    }

    fn add_root(
        roots: &mut Vec<RootHandle>,
        sources: &mut Vec<Value>,
        diagnostics: &mut Vec<SkillDiagnostic>,
        path: &Path,
        source: &str,
        label: &str,
        missing_diagnostic: bool,
    ) {
        match open_root(path, source, label) {
            Ok(Some(root)) => {
                if roots
                    .iter()
                    .any(|existing| overlaps(&existing.path, &root.path))
                {
                    diagnostics.push(root_diagnostic("root_overlap", label));
                    add_source(sources, source, label, &root.path, "invalid");
                } else {
                    add_source(sources, source, label, &root.path, "available");
                    roots.push(root);
                }
            }
            Ok(None) => {
                if missing_diagnostic {
                    diagnostics.push(root_diagnostic("root_missing", label));
                }
                if let Some(path) = normalize_absolute(path) {
                    add_source(sources, source, label, &path, "missing");
                }
            }
            Err(diagnostic) => {
                diagnostics.push(diagnostic);
                if let Some(path) = normalize_absolute(path) {
                    add_source(sources, source, label, &path, "invalid");
                }
            }
        }
    }

    pub(super) fn load(
        workspace: &Path,
        user_root: Option<&Path>,
        settings: &SkillSettings,
    ) -> SkillCatalog {
        let mut diagnostics = Vec::new();
        if settings.validate().is_err() {
            return empty_catalog(vec![SkillDiagnostic::new("invalid_settings", None, None)]);
        }
        let workspace = match canonicalize_normalized(workspace) {
            Ok(workspace) => workspace,
            Err(_) => {
                return empty_catalog(vec![SkillDiagnostic::new("invalid_workspace", None, None)]);
            }
        };
        if !std::fs::metadata(&workspace).is_ok_and(|metadata| metadata.is_dir()) {
            return empty_catalog(vec![SkillDiagnostic::new("invalid_workspace", None, None)]);
        }
        let mut roots = Vec::new();
        let mut sources = Vec::new();
        if let Some(user_root) = user_root {
            if !user_root.is_absolute() {
                diagnostics.push(root_diagnostic("invalid_user_root", "user"));
            } else {
                add_root(
                    &mut roots,
                    &mut sources,
                    &mut diagnostics,
                    user_root,
                    "user",
                    "user",
                    false,
                );
            }
        }
        let project_root = workspace.join(".agents").join("skills");
        add_root(
            &mut roots,
            &mut sources,
            &mut diagnostics,
            &project_root,
            "project",
            "project",
            false,
        );
        for (alias, path) in &settings.extra_dirs {
            let source = format!("extra.{alias}");
            if !path.is_absolute() {
                diagnostics.push(root_diagnostic("invalid_extra_path", &source));
                continue;
            }
            add_root(
                &mut roots,
                &mut sources,
                &mut diagnostics,
                path,
                &source,
                &source,
                true,
            );
        }

        let mut entries = BTreeMap::new();
        let mut disabled = BTreeSet::new();
        let mut aggregate = 0usize;
        'roots: for (root_index, root) in roots.iter().enumerate() {
            let names = read_names(root, &mut diagnostics);
            for name in names {
                if entries.len() >= MAX_SKILLS {
                    diagnostics.push(root_diagnostic("too_many_skills", &root.label));
                    break 'roots;
                }
                let Some(name_str) = name.to_str() else {
                    diagnostics.push(root_diagnostic("invalid_skill_name", &root.label));
                    continue;
                };
                if !valid_skill_name(name_str) {
                    diagnostics.push(root_diagnostic("invalid_skill_name", &root.label));
                    continue;
                }
                let skill_path = root.path.join(&name);
                let metadata = match std::fs::symlink_metadata(&skill_path) {
                    Ok(metadata) => metadata,
                    Err(_) => {
                        diagnostics.push(SkillDiagnostic::new(
                            "skill_unreadable",
                            Some(root.label.clone()),
                            Some(name_str.to_owned()),
                        ));
                        continue;
                    }
                };
                if is_reparse_point(&metadata) {
                    diagnostics.push(SkillDiagnostic::new(
                        "skill_symlink",
                        Some(root.label.clone()),
                        Some(name_str.to_owned()),
                    ));
                    continue;
                }
                if !metadata.is_dir() {
                    continue;
                }
                let canonical_skill = match canonicalize_normalized(&skill_path) {
                    Ok(canonical) if paths_equal(&canonical, &skill_path) => canonical,
                    _ => {
                        diagnostics.push(SkillDiagnostic::new(
                            "skill_changed",
                            Some(root.label.clone()),
                            Some(name_str.to_owned()),
                        ));
                        continue;
                    }
                };
                let manifest_path = canonical_skill.join(MANIFEST_PATH);
                let bytes = match read_regular(
                    &manifest_path,
                    &manifest_path,
                    MAX_MANIFEST_BYTES,
                    &root.label,
                    name_str,
                    "manifest_too_large",
                ) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => continue,
                    Err(diagnostic) => {
                        diagnostics.push(diagnostic);
                        continue;
                    }
                };
                let text = match std::str::from_utf8(&bytes) {
                    Ok(text) if !text.contains('\0') => text,
                    _ => {
                        diagnostics.push(SkillDiagnostic::new(
                            "invalid_manifest",
                            Some(root.label.clone()),
                            Some(name_str.to_owned()),
                        ));
                        continue;
                    }
                };
                let parsed = match parse_frontmatter(text) {
                    Ok(parsed) => parsed,
                    Err(_) => {
                        diagnostics.push(SkillDiagnostic::new(
                            "invalid_manifest",
                            Some(root.label.clone()),
                            Some(name_str.to_owned()),
                        ));
                        continue;
                    }
                };
                if parsed.name.as_deref().is_some_and(|name| name != name_str) {
                    diagnostics.push(SkillDiagnostic::new(
                        "invalid_skill_name",
                        Some(root.label.clone()),
                        Some(name_str.to_owned()),
                    ));
                    continue;
                }
                let id = format!("{}:{}", root.source, name_str);
                if settings.disabled.contains(&id) {
                    disabled.insert(id);
                    continue;
                }
                if entries.contains_key(&id) {
                    diagnostics.push(SkillDiagnostic::new(
                        "duplicate_skill",
                        Some(root.label.clone()),
                        Some(name_str.to_owned()),
                    ));
                    continue;
                }
                if aggregate.saturating_add(bytes.len()) > MAX_AGGREGATE_BYTES {
                    diagnostics.push(root_diagnostic("aggregate_too_large", &root.label));
                    break 'roots;
                }
                aggregate += bytes.len();
                let description = normalize_description(
                    &parsed
                        .description
                        .clone()
                        .unwrap_or_else(|| fallback_description(text, parsed.body_start)),
                );
                let body_sha = sha256(&bytes);
                let manifest_sha = manifest_sha256(
                    &id,
                    &root.source,
                    name_str,
                    &description,
                    &body_sha,
                    bytes.len(),
                );
                entries.insert(
                    id.clone(),
                    SkillEntry {
                        id,
                        source: root.source.clone(),
                        name: name_str.to_owned(),
                        description,
                        manifest_sha256: manifest_sha,
                        sha256: body_sha,
                        bytes: bytes.len(),
                        content: text.to_owned(),
                        dir: PathBuf::from(name_str),
                        root_index,
                        dir_dev: 0,
                        dir_ino: 0,
                        embedded_resources: None,
                    },
                );
            }
        }
        load_builtin_skills(
            settings,
            &mut entries,
            &mut disabled,
            &mut sources,
            &mut aggregate,
        );
        reconcile_root_states(&mut sources, &diagnostics);
        SkillCatalog {
            inner: Arc::new(CatalogInner {
                entries,
                disabled,
                diagnostics,
                sources,
                roots,
                resource_cache: std::sync::Mutex::new(BTreeMap::new()),
            }),
        }
    }

    pub(super) fn read_resource(
        roots: &[RootHandle],
        entry: &SkillEntry,
        relative: &Path,
    ) -> Result<SkillContent, SkillError> {
        let root = roots
            .get(entry.root_index)
            .ok_or_else(|| SkillError::new("skill_changed", Vec::new()))?;
        let root_meta = std::fs::symlink_metadata(&root.path)
            .map_err(|_| SkillError::new("skill_changed", Vec::new()))?;
        if is_reparse_point(&root_meta) || !root_meta.is_dir() {
            return Err(SkillError::new("skill_changed", Vec::new()));
        }
        let skill_dir = root.path.join(&entry.dir);
        let skill_meta = std::fs::symlink_metadata(&skill_dir)
            .map_err(|_| SkillError::new("skill_changed", Vec::new()))?;
        if is_reparse_point(&skill_meta) || !skill_meta.is_dir() {
            return Err(SkillError::new("skill_changed", Vec::new()));
        }
        let manifest_path = skill_dir.join(MANIFEST_PATH);
        let manifest = read_regular(
            &manifest_path,
            &manifest_path,
            MAX_MANIFEST_BYTES,
            &entry.source,
            &entry.name,
            "manifest_too_large",
        )
        .map_err(|_| SkillError::new("skill_changed", Vec::new()))?
        .ok_or_else(|| SkillError::new("skill_changed", Vec::new()))?;
        if manifest.len() != entry.bytes || sha256(&manifest) != entry.sha256 {
            return Err(SkillError::new("skill_changed", Vec::new()));
        }
        let mut components = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(part) => components.push(part),
                _ => return Err(SkillError::new("invalid_resource", Vec::new())),
            }
        }
        let Some((last, parents)) = components.split_last() else {
            return Err(SkillError::new("invalid_resource", Vec::new()));
        };
        let mut current = skill_dir;
        for parent in parents {
            current.push(parent);
            let metadata = std::fs::symlink_metadata(&current)
                .map_err(|_| SkillError::new("resource_not_found", Vec::new()))?;
            if is_reparse_point(&metadata) || !metadata.is_dir() {
                return Err(SkillError::new("invalid_resource", Vec::new()));
            }
        }
        current.push(last);
        let bytes = read_regular(
            &current,
            &current,
            MAX_RESOURCE_BYTES,
            &entry.source,
            &entry.name,
            "resource_too_large",
        )
        .map_err(|diagnostic| match diagnostic.code {
            "resource_too_large" => SkillError::new("resource_too_large", Vec::new()),
            "conflict" | "path_escape" => SkillError::new("skill_changed", Vec::new()),
            code => SkillError::new(code, Vec::new()),
        })?
        .ok_or_else(|| SkillError::new("resource_not_found", Vec::new()))?;
        let content = match std::str::from_utf8(&bytes) {
            Ok(content) if !content.contains('\0') => content.to_owned(),
            _ => return Err(SkillError::new("invalid_resource", Vec::new())),
        };
        let path = relative.to_string_lossy().replace('\\', "/");
        Ok(SkillContent {
            id: entry.id.clone(),
            source: entry.source.clone(),
            name: entry.name.clone(),
            manifest_sha256: entry.manifest_sha256.clone(),
            path,
            sha256: sha256(&bytes),
            bytes: bytes.len(),
            content,
        })
    }
}
