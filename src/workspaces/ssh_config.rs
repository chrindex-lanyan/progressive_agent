//! Read-only discovery of local `~/.ssh/config` host presets and candidate
//! private key file paths. Never reads private key contents.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use serde::Serialize;
use serde_json::{Value, json};

const MAX_CONFIG_FILE_BYTES: u64 = 256 * 1024;
const MAX_INCLUDE_DEPTH: usize = 4;
const MAX_INCLUDE_FILES: usize = 32;
const MAX_HOSTS: usize = 256;
const MAX_KEY_FILES: usize = 128;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct SshHostPreset {
    pub(super) alias: String,
    pub(super) host: String,
    pub(super) port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) identity_file: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct SshConfigDiscovery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) config_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ssh_dir: Option<String>,
    pub(super) hosts: Vec<SshHostPreset>,
    pub(super) key_files: Vec<String>,
}

#[derive(Debug, Default)]
struct HostBlock {
    /// Enclosing `Host` pattern conditions inherited from outer `Include` directives.
    enclosing: Vec<Vec<String>>,
    /// `None` represents a `Match` block (options are ignored rather than
    /// leaking into the preceding `Host` block).
    patterns: Option<Vec<String>>,
    host_name: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    identity_files: Vec<String>,
}

pub(super) fn discover() -> Value {
    let Some(home) = user_home_dir() else {
        return json!(SshConfigDiscovery {
            config_path: None,
            ssh_dir: None,
            hosts: Vec::new(),
            key_files: Vec::new(),
        });
    };
    let ssh_dir = home.join(".ssh");
    json!(discover_in(&ssh_dir, &home))
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    }
}

pub(super) fn discover_in(ssh_dir: &Path, home_dir: &Path) -> SshConfigDiscovery {
    let config_file = ssh_dir.join("config");
    let config_path = config_file
        .is_file()
        .then(|| config_file.to_string_lossy().into_owned());
    let ssh_dir_str = ssh_dir
        .is_dir()
        .then(|| ssh_dir.to_string_lossy().into_owned());

    let mut blocks = Vec::new();
    let mut visited_files = 0usize;
    let mut active_files = HashSet::new();
    if config_file.is_file() {
        parse_config_file(
            &config_file,
            ssh_dir,
            home_dir,
            0,
            &[],
            &mut visited_files,
            &mut active_files,
            &mut blocks,
        );
    }

    let hosts = materialize_hosts(&blocks, ssh_dir, home_dir);
    let key_files = collect_key_files(ssh_dir, &hosts);

    SshConfigDiscovery {
        config_path,
        ssh_dir: ssh_dir_str,
        hosts,
        key_files,
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_config_file(
    path: &Path,
    ssh_dir: &Path,
    home_dir: &Path,
    depth: usize,
    enclosing: &[Vec<String>],
    visited_files: &mut usize,
    active_files: &mut HashSet<PathBuf>,
    blocks: &mut Vec<HostBlock>,
) {
    if depth > MAX_INCLUDE_DEPTH || *visited_files >= MAX_INCLUDE_FILES {
        return;
    }
    let canonical =
        crate::platform::canonicalize_normalized(path).unwrap_or_else(|_| path.to_path_buf());
    if !active_files.insert(canonical.clone()) {
        return;
    }
    let Ok(meta) = fs::metadata(&canonical) else {
        active_files.remove(&canonical);
        return;
    };
    if !meta.is_file() || meta.len() > MAX_CONFIG_FILE_BYTES {
        active_files.remove(&canonical);
        return;
    }
    let Ok(raw) = fs::read(&canonical) else {
        active_files.remove(&canonical);
        return;
    };
    *visited_files += 1;

    // Strip UTF-8 BOM if present (common on Windows editors).
    let text = String::from_utf8_lossy(raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&raw));
    // Implicit top-level options apply to all hosts (scoped by any enclosing Host block).
    let mut current: Option<HostBlock> = None;

    let make_default_block = || HostBlock {
        enclosing: enclosing.to_vec(),
        patterns: Some(vec!["*".to_string()]),
        ..HostBlock::default()
    };

    for line in text.lines() {
        let Some((keyword, value)) = parse_directive(line) else {
            continue;
        };
        let key_lower = keyword.to_ascii_lowercase();
        match key_lower.as_str() {
            "host" => {
                if let Some(block) = current.take() {
                    blocks.push(block);
                }
                let patterns = split_ssh_tokens(&value);
                if !patterns.is_empty() {
                    current = Some(HostBlock {
                        enclosing: enclosing.to_vec(),
                        patterns: Some(patterns),
                        ..HostBlock::default()
                    });
                }
            }
            "match" => {
                if let Some(block) = current.take() {
                    blocks.push(block);
                }
                current = Some(HostBlock {
                    enclosing: enclosing.to_vec(),
                    patterns: None,
                    ..HostBlock::default()
                });
            }
            "include" => {
                // Inside an un-evaluated `Match` block, ignore `Include` and keep
                // subsequent directives scoped to the ignored `Match` block.
                if current.as_ref().is_some_and(|b| b.patterns.is_none()) {
                    continue;
                }
                let saved_patterns = current.as_ref().and_then(|b| b.patterns.clone());
                if let Some(block) = current.take() {
                    blocks.push(block);
                }
                let mut child_enclosing = enclosing.to_vec();
                if let Some(ref pats) = saved_patterns
                    && !(pats.len() == 1 && pats[0] == "*")
                {
                    child_enclosing.push(pats.clone());
                }
                for token in split_ssh_tokens(&value) {
                    for inc_path in resolve_include_paths(&token, ssh_dir, home_dir) {
                        parse_config_file(
                            &inc_path,
                            ssh_dir,
                            home_dir,
                            depth + 1,
                            &child_enclosing,
                            visited_files,
                            active_files,
                            blocks,
                        );
                    }
                }
                // Restore the enclosing `Host` block so trailing directives after
                // `Include` do not leak into an unconditional `Host *`.
                if let Some(pats) = saved_patterns {
                    current = Some(HostBlock {
                        enclosing: enclosing.to_vec(),
                        patterns: Some(pats),
                        ..HostBlock::default()
                    });
                }
            }
            "hostname" => {
                let block = current.get_or_insert_with(make_default_block);
                if block.host_name.is_none()
                    && let Some(val) = first_ssh_token(&value)
                    && !val.is_empty()
                {
                    block.host_name = Some(val);
                }
            }
            "port" => {
                let block = current.get_or_insert_with(make_default_block);
                if block.port.is_none()
                    && let Some(val) = first_ssh_token(&value)
                    && let Ok(port) = val.parse::<u16>()
                    && port > 0
                {
                    block.port = Some(port);
                }
            }
            "user" => {
                let block = current.get_or_insert_with(make_default_block);
                if block.user.is_none()
                    && let Some(val) = first_ssh_token(&value)
                    && !val.is_empty()
                {
                    block.user = Some(val);
                }
            }
            "identityfile" => {
                let block = current.get_or_insert_with(make_default_block);
                if let Some(val) = first_ssh_token(&value)
                    && !val.is_empty()
                {
                    block.identity_files.push(val);
                }
            }
            _ => {}
        }
    }
    if let Some(block) = current.take() {
        blocks.push(block);
    }
    active_files.remove(&canonical);
}

/// Parses a single `ssh_config` line into `(keyword, rest)`, ignoring comments
/// and blank lines and supporting both whitespace and `=` delimiters.
fn parse_directive(raw_line: &str) -> Option<(&str, String)> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    // Strip trailing unquoted `#` comments.
    let clean = strip_unquoted_comment(trimmed);
    let clean = clean.trim();
    if clean.is_empty() {
        return None;
    }
    let split_idx = clean.find(|c: char| c.is_whitespace() || c == '=')?;
    let keyword = clean[..split_idx].trim();
    if keyword.is_empty() {
        return None;
    }
    let mut rest = clean[split_idx..].trim_start();
    if let Some(after_eq) = rest.strip_prefix('=') {
        rest = after_eq.trim_start();
    }
    if rest.is_empty() {
        return None;
    }
    Some((keyword, rest.to_string()))
}

fn strip_unquoted_comment(input: &str) -> &str {
    // OpenSSH ssh_config(5) only treats `"` (not `'`) as a quote delimiter.
    let mut in_quotes = false;
    for (idx, ch) in input.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &input[..idx],
            _ => {}
        }
    }
    input
}

fn split_ssh_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut in_token = false;

    for ch in input.chars() {
        if in_quotes {
            if ch == '"' {
                in_quotes = false;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
            in_token = true;
        } else if ch.is_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut cur));
                in_token = false;
            }
        } else {
            cur.push(ch);
            in_token = true;
        }
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

fn first_ssh_token(input: &str) -> Option<String> {
    split_ssh_tokens(input).into_iter().next()
}

fn resolve_include_paths(raw: &str, ssh_dir: &Path, home_dir: &Path) -> Vec<PathBuf> {
    let expanded = expand_tilde(raw, home_dir);
    let full = if expanded.is_absolute() {
        expanded
    } else {
        ssh_dir.join(expanded)
    };
    let Some(file_name) = full.file_name().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    if !file_name.contains('*') && !file_name.contains('?') {
        return if full.is_file() {
            vec![full]
        } else {
            Vec::new()
        };
    }
    let Some(parent) = full.parent() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && wildcard_match(file_name, name)
        {
            matched.push(path);
        }
    }
    matched.sort();
    matched
}

fn expand_tilde(raw: &str, home_dir: &Path) -> PathBuf {
    if raw == "~" {
        return home_dir.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        let mut out = home_dir.to_path_buf();
        for seg in rest.split(['/', '\\']).filter(|s| !s.is_empty()) {
            out.push(seg);
        }
        return out;
    }
    PathBuf::from(raw)
}

fn is_concrete_alias(pattern: &str) -> bool {
    !pattern.is_empty()
        && !pattern.starts_with('!')
        && !pattern.contains('*')
        && !pattern.contains('?')
        && !pattern.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn host_patterns_match(patterns: &[String], alias: &str) -> bool {
    let mut matched_positive = false;
    for pat in patterns {
        if let Some(neg) = pat.strip_prefix('!') {
            if wildcard_match(neg, alias) {
                return false;
            }
        } else if wildcard_match(pat, alias) {
            matched_positive = true;
        }
    }
    matched_positive
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn expand_identity_tokens(
    raw: &str,
    alias: &str,
    host: &str,
    port: u16,
    remote_user: Option<&str>,
    home_dir: &Path,
) -> String {
    let local_user = std::env::var("USER")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("USERNAME").ok().filter(|v| !v.is_empty()))
        .unwrap_or_default();
    let effective_remote = remote_user.unwrap_or(local_user.as_str());
    let home_str = home_dir.to_string_lossy();
    let port_str = port.to_string();
    // On Windows, expand a leading `%USERPROFILE%\` or `%USERPROFILE%/` before
    // OpenSSH `%` token expansion so `%u` never corrupts `%userprofile%`.
    #[cfg(windows)]
    let (prefix, rest) = if raw.len() >= 14
        && raw.as_bytes()[..13].eq_ignore_ascii_case(b"%userprofile%")
        && matches!(raw.as_bytes()[13], b'\\' | b'/')
    {
        (format!("{}{}", home_str, &raw[13..14]), &raw[14..])
    } else {
        (String::new(), raw)
    };
    #[cfg(not(windows))]
    let (prefix, rest) = (String::new(), raw);
    let mut out = String::with_capacity(prefix.len() + rest.len());
    out.push_str(&prefix);
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.next() {
                Some('%') => out.push('%'),
                Some('d') => out.push_str(&home_str),
                Some('h') => out.push_str(host),
                Some('n') => out.push_str(alias),
                Some('p') => out.push_str(&port_str),
                Some('r') => out.push_str(effective_remote),
                Some('u') => out.push_str(&local_user),
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn materialize_hosts(blocks: &[HostBlock], ssh_dir: &Path, home_dir: &Path) -> Vec<SshHostPreset> {
    let mut aliases = Vec::new();
    let mut seen = HashSet::new();
    for block in blocks {
        let Some(patterns) = &block.patterns else {
            continue;
        };
        for pat in patterns {
            if is_concrete_alias(pat)
                && block
                    .enclosing
                    .iter()
                    .all(|outer| host_patterns_match(outer, pat))
                && seen.insert(pat.clone())
            {
                aliases.push(pat.clone());
                if aliases.len() >= MAX_HOSTS {
                    break;
                }
            }
        }
        if aliases.len() >= MAX_HOSTS {
            break;
        }
    }

    let mut presets = Vec::with_capacity(aliases.len());
    for alias in aliases {
        let mut host_name: Option<String> = None;
        let mut port: Option<u16> = None;
        let mut user: Option<String> = None;
        let mut raw_identities: Vec<&str> = Vec::new();

        for block in blocks {
            let Some(patterns) = &block.patterns else {
                continue;
            };
            if !block
                .enclosing
                .iter()
                .all(|outer| host_patterns_match(outer, &alias))
                || !host_patterns_match(patterns, &alias)
            {
                continue;
            }
            if host_name.is_none()
                && let Some(h) = &block.host_name
            {
                host_name = Some(h.replace("%h", &alias));
            }
            if port.is_none() {
                port = block.port;
            }
            if user.is_none() {
                user = block.user.clone();
            }
            for raw_id in &block.identity_files {
                raw_identities.push(raw_id.as_str());
            }
        }

        // OpenSSH expands IdentityFile tokens (%h, %p, %r, %d, ...) against the
        // final resolved HostName/Port/User across all matching Host blocks.
        let effective_host = host_name.as_deref().unwrap_or(alias.as_str());
        let effective_port = port.unwrap_or(22);
        let identity_candidates: Vec<PathBuf> = raw_identities
            .into_iter()
            .map(|raw_id| {
                let tokenized = expand_identity_tokens(
                    raw_id,
                    &alias,
                    effective_host,
                    effective_port,
                    user.as_deref(),
                    home_dir,
                );
                let expanded = expand_tilde(&tokenized, home_dir);
                if expanded.is_absolute() {
                    expanded
                } else {
                    ssh_dir.join(expanded)
                }
            })
            .collect();

        let identity_file = identity_candidates
            .iter()
            .find(|p| p.is_file())
            .or_else(|| identity_candidates.first())
            .map(|p| p.to_string_lossy().into_owned());

        presets.push(SshHostPreset {
            host: host_name.unwrap_or_else(|| alias.clone()),
            port: port.unwrap_or(22),
            username: user,
            identity_file,
            alias,
        });
    }
    presets
}

fn is_candidate_private_key_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "config"
            | "known_hosts"
            | "authorized_keys"
            | "authorized_keys2"
            | "environment"
            | "rc"
            | "agent.sock"
    ) || lower.starts_with("known_hosts.")
        || lower.starts_with("config.")
        || lower.ends_with(".pub")
        || lower.ends_with(".ppk")
        || lower.ends_with(".bak")
        || lower.ends_with(".old")
        || lower.ends_with(".orig")
        || lower.ends_with(".tmp")
        || lower.ends_with(".log")
        || lower.ends_with(".txt")
    {
        return false;
    }
    true
}

fn collect_key_files(ssh_dir: &Path, hosts: &[SshHostPreset]) -> Vec<String> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let push_unique = |list: &mut Vec<PathBuf>, candidate: PathBuf| {
        if list.len() >= MAX_KEY_FILES {
            return;
        }
        if !list
            .iter()
            .any(|existing| crate::platform::paths_equal(existing, &candidate))
        {
            list.push(candidate);
        }
    };

    // Prioritize existing keys explicitly referenced by ~/.ssh/config.
    for host in hosts {
        if let Some(raw) = &host.identity_file {
            let path = PathBuf::from(raw);
            if path.is_file() {
                push_unique(&mut paths, path);
            }
        }
    }

    if let Ok(entries) = fs::read_dir(ssh_dir) {
        let mut discovered: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_str()?.to_string();
                if !is_candidate_private_key_name(&name) {
                    return None;
                }
                let path = entry.path();
                let meta = fs::metadata(&path).ok()?;
                // Private key files are small text/PEM/OpenSSH blobs.
                if !meta.is_file() || meta.len() == 0 || meta.len() > 64 * 1024 {
                    return None;
                }
                Some(path)
            })
            .collect();
        discovered.sort_by(|a, b| {
            let a_name = a
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let b_name = b
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let a_std = a_name.starts_with("id_");
            let b_std = b_name.starts_with("id_");
            b_std.cmp(&a_std).then_with(|| a_name.cmp(&b_name))
        });
        for path in discovered {
            push_unique(&mut paths, path);
        }
    }

    paths
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_config_quotes_wildcards_includes_and_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let ssh_dir = home.join(".ssh");
        let conf_d = ssh_dir.join("config.d");
        fs::create_dir_all(&conf_d).unwrap();

        let key_vm = ssh_dir.join("debian_um790p_vm");
        let key_ed = ssh_dir.join("id_ed25519");
        let key_pub = ssh_dir.join("id_ed25519.pub");
        let known = ssh_dir.join("known_hosts");
        fs::write(&key_vm, "synthetic-key-vm").unwrap();
        fs::write(&key_ed, "synthetic-key-ed").unwrap();
        fs::write(&key_pub, "ssh-ed25519 AAAA").unwrap();
        fs::write(&known, "192.168.3.32 ssh-ed25519 AAAA").unwrap();

        fs::write(
            conf_d.join("extra.conf"),
            "Host staging\n    HostName 10.0.0.5\n    Port=2222\n",
        )
        .unwrap();

        let quoted_vm = key_vm.to_string_lossy();
        let config_body = format!(
            "\u{feff}# Comment header\n\
             Include config.d/*.conf\n\
             Host debian_um790p_vm\n\
                 HostName 192.168.3.32 # inline comment\n\
                 User lanyan\n\
                 IdentityFile \"{quoted_vm}\"\n\
             \n\
             Match exec \"true\"\n\
                 User ignored_match_user\n\
             \n\
             Host dev-box\n\
                 HostName 192.168.3.99\n\
             \n\
             Host *\n\
                 User fallback_user\n\
                 Port 2200\n\
                 IdentityFile ~/.ssh/id_ed25519\n"
        );
        fs::write(ssh_dir.join("config"), config_body).unwrap();

        let result = discover_in(&ssh_dir, home);
        assert!(result.config_path.is_some());
        assert_eq!(result.hosts.len(), 3);

        // Included host inherits Host * defaults for User and IdentityFile, keeps Port=2222.
        assert_eq!(result.hosts[0].alias, "staging");
        assert_eq!(result.hosts[0].host, "10.0.0.5");
        assert_eq!(result.hosts[0].port, 2222);
        assert_eq!(result.hosts[0].username.as_deref(), Some("fallback_user"));
        assert_eq!(
            result.hosts[0].identity_file.as_deref(),
            Some(key_ed.to_string_lossy().as_ref())
        );

        // Concrete host with quoted Windows-style path and inline comment.
        assert_eq!(result.hosts[1].alias, "debian_um790p_vm");
        assert_eq!(result.hosts[1].host, "192.168.3.32");
        assert_eq!(result.hosts[1].port, 2200);
        assert_eq!(result.hosts[1].username.as_deref(), Some("lanyan"));
        assert_eq!(
            result.hosts[1].identity_file.as_deref(),
            Some(key_vm.to_string_lossy().as_ref())
        );

        // Match block does not leak into dev-box.
        assert_eq!(result.hosts[2].alias, "dev-box");
        assert_eq!(result.hosts[2].username.as_deref(), Some("fallback_user"));

        // Key files include private keys only (never .pub, known_hosts, or config).
        assert_eq!(result.key_files.len(), 2);
        assert!(
            result
                .key_files
                .iter()
                .any(|p| crate::platform::paths_equal(Path::new(p), &key_vm))
        );
        assert!(
            result
                .key_files
                .iter()
                .any(|p| crate::platform::paths_equal(Path::new(p), &key_ed))
        );
        assert!(!result.key_files.iter().any(|p| p.ends_with(".pub")));
    }

    #[test]
    fn missing_ssh_dir_returns_empty_without_error() {
        let tmp = tempfile::tempdir().unwrap();
        let result = discover_in(&tmp.path().join(".ssh"), tmp.path());
        assert!(result.config_path.is_none());
        assert!(result.hosts.is_empty());
        assert!(result.key_files.is_empty());
    }

    #[test]
    fn include_inside_host_and_match_preserves_scope_and_handles_cycles_and_apostrophes() {
        let tmp = tempfile::tempdir().unwrap();
        let ssh_dir = tmp.path().join(".ssh");
        fs::create_dir_all(&ssh_dir).unwrap();

        let obrien_key = ssh_dir.join("o'brien_key");
        fs::write(&obrien_key, "PRIVATE").unwrap();

        fs::write(
            ssh_dir.join("prod_extra.conf"),
            "Port 2222\nInclude config\n",
        )
        .unwrap();
        fs::write(
            ssh_dir.join("ignored_match.conf"),
            "User leaked_from_match\n",
        )
        .unwrap();
        fs::write(
            ssh_dir.join("config"),
            format!(
                concat!(
                    "Host prod\n",
                    "    HostName 10.0.0.1\n",
                    "    Include prod_extra.conf\n",
                    "    User prod_admin\n",
                    "    IdentityFile {}\n\n",
                    "Match host dev\n",
                    "    Include ignored_match.conf\n",
                    "    User ignored_match_user\n\n",
                    "Host dev\n",
                    "    HostName 10.0.0.2\n",
                    "    User dev_user\n",
                ),
                obrien_key.display()
            ),
        )
        .unwrap();

        let result = discover_in(&ssh_dir, tmp.path());
        assert_eq!(result.hosts.len(), 2);
        assert_eq!(result.hosts[0].alias, "prod");
        assert_eq!(result.hosts[0].port, 2222);
        assert_eq!(result.hosts[0].username.as_deref(), Some("prod_admin"));
        assert_eq!(
            result.hosts[0].identity_file.as_deref(),
            Some(obrien_key.to_string_lossy().as_ref())
        );

        assert_eq!(result.hosts[1].alias, "dev");
        assert_eq!(result.hosts[1].port, 22);
        assert_eq!(result.hosts[1].username.as_deref(), Some("dev_user"));
    }

    #[test]
    fn identity_file_tokens_expand_against_final_resolved_host_port_user() {
        let tmp = tempfile::tempdir().unwrap();
        let ssh_dir = tmp.path().join(".ssh");
        fs::create_dir_all(&ssh_dir).unwrap();
        let expected_key = ssh_dir.join("id_10.9.8.7_2222_ops");
        fs::write(&expected_key, "PRIVATE").unwrap();
        // Wildcard block appears BEFORE the concrete Host block and defines
        // IdentityFile using %h/%p/%r/%d; tokens must resolve against final values.
        fs::write(
            ssh_dir.join("config"),
            concat!(
                "Host *\n",
                "    IdentityFile %d/.ssh/id_%h_%p_%r\n\n",
                "Host app-prod\n",
                "    HostName 10.9.8.7\n",
                "    Port 2222\n",
                "    User ops\n",
            ),
        )
        .unwrap();
        let result = discover_in(&ssh_dir, tmp.path());
        assert_eq!(result.hosts.len(), 1);
        assert_eq!(result.hosts[0].alias, "app-prod");
        assert!(
            result.hosts[0]
                .identity_file
                .as_deref()
                .is_some_and(|p| crate::platform::paths_equal(Path::new(p), &expected_key)),
            "got={:?}, expected={:?}",
            result.hosts[0].identity_file,
            expected_key
        );

        #[cfg(windows)]
        {
            fs::write(
                ssh_dir.join("config"),
                concat!(
                    "Host win-upper\n",
                    "    HostName 10.9.8.7\n",
                    "    Port 2222\n",
                    "    User ops\n",
                    "    IdentityFile %USERPROFILE%\\.ssh\\id_%h_%p_%r\n\n",
                    "Host win-lower\n",
                    "    HostName 10.9.8.7\n",
                    "    Port 2222\n",
                    "    User ops\n",
                    "    IdentityFile %userprofile%\\.ssh\\id_%h_%p_%r\n",
                ),
            )
            .unwrap();
            let win_res = discover_in(&ssh_dir, tmp.path());
            assert_eq!(win_res.hosts.len(), 2);
            for preset in &win_res.hosts {
                assert!(
                    preset
                        .identity_file
                        .as_deref()
                        .is_some_and(|p| crate::platform::paths_equal(Path::new(p), &expected_key)),
                    "preset {} got={:?}, expected={:?}",
                    preset.alias,
                    preset.identity_file,
                    expected_key
                );
            }
        }
    }
}
