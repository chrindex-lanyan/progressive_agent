//! Pure SSH connection configuration and process-local authority records.
//! Loading or validating this module never reads credentials or contacts a host.
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RemoteSshSettings {
    pub ssh_program: Option<PathBuf>,
    pub connections: BTreeMap<String, ConnectionConfig>,
}
impl fmt::Debug for RemoteSshSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteSshSettings")
            .field("connection_count", &self.connections.len())
            .finish()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationScope {
    AccountReadonly,
    AccountReadwrite,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity_file: PathBuf,
    pub host_key_type: String,
    pub host_key_base64: String,
    pub host_key_sha256: String,
    pub authorization_scope: AuthorizationScope,
    /// Opt-in remote command execution. File access remains governed by
    /// `authorization_scope`; this flag only adds `ssh.exec`.
    #[serde(default)]
    pub allow_execute: bool,
    /// Opt-in remote file writes. Requires `account_readwrite`; this flag only
    /// adds `ssh.write`.
    #[serde(default)]
    pub allow_write: bool,
}
impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionConfig")
            .field("credential", &"[redacted]")
            .finish_non_exhaustive()
    }
}
fn absolute_reference(path: &Path) -> bool {
    path.to_str().is_some_and(|s| {
        s.starts_with('/')
            && s.len() <= 4096
            && !s.bytes().any(|b| b.is_ascii_control())
            && s.split('/')
                .skip(1)
                .all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains('\\'))
    })
}
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 64
        && user.as_bytes()[0].is_ascii_alphanumeric()
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
fn valid_host(host: &str) -> bool {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}
pub(crate) fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn field<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
    let result = data.get(4..4usize.checked_add(len)?)?;
    *data = data.get(4 + len..)?;
    Some(result)
}
fn valid_public_key(kind: &str, encoded: &str, fingerprint: &str) -> bool {
    if encoded.len() > 16384 {
        return false;
    }
    let Ok(blob) = STANDARD.decode(encoded) else {
        return false;
    };
    if STANDARD.encode(&blob) != encoded {
        return false;
    }
    let mut data = blob.as_slice();
    if field(&mut data) != Some(kind.as_bytes()) {
        return false;
    }
    let shape = match kind {
        "ssh-ed25519" => field(&mut data).is_some_and(|v| v.len() == 32),
        "ssh-rsa" => {
            field(&mut data).is_some_and(|v| !v.is_empty() && v.len() <= 8)
                && field(&mut data).is_some_and(|v| (256..=1025).contains(&v.len()))
        }
        "ecdsa-sha2-nistp256" => {
            field(&mut data) == Some(b"nistp256")
                && field(&mut data).is_some_and(|v| v.len() == 65 && v[0] == 4)
        }
        _ => false,
    };
    shape
        && data.is_empty()
        && fingerprint == format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&blob)))
}
impl RemoteSshSettings {
    pub fn validate(&self) -> anyhow::Result<()> {
        let valid = self.connections.len() <= 8
            && self
                .ssh_program
                .as_ref()
                .is_none_or(|p| absolute_reference(p))
            && (self.connections.is_empty() || self.ssh_program.is_some())
            && self.connections.iter().all(|(id, c)| {
                valid_id(id)
                    && valid_host(&c.host)
                    && valid_user(&c.user)
                    && c.port != 0
                    && absolute_reference(&c.identity_file)
                    && valid_public_key(&c.host_key_type, &c.host_key_base64, &c.host_key_sha256)
                    && (!c.allow_write
                        || c.authorization_scope == AuthorizationScope::AccountReadwrite)
            });
        anyhow::ensure!(valid, "SSH configuration is invalid");
        Ok(())
    }
    pub(crate) fn resolve(
        &self,
    ) -> Result<BTreeMap<String, Arc<ResolvedConnection>>, crate::wire::RpcError> {
        self.validate()
            .map_err(|_| denied("ssh_configuration_invalid"))?;
        let mut result = BTreeMap::new();
        for (id, config) in &self.connections {
            let ssh_program = self
                .ssh_program
                .clone()
                .ok_or_else(|| denied("ssh_configuration_invalid"))?;
            // This value is only hashed; it is never returned or logged.
            let bytes = serde_json::to_vec(&serde_json::json!({"version":1,"connection_id":id,
                "ssh_program":ssh_program,"host":config.host,"port":config.port,"user":config.user,
                "identity_file":config.identity_file,"host_key_type":config.host_key_type,
                "host_key_base64":config.host_key_base64,"host_key_sha256":config.host_key_sha256,
                "authorization_scope":config.authorization_scope,
                "allow_execute":config.allow_execute,"allow_write":config.allow_write}))
            .map_err(|_| denied("ssh_configuration_invalid"))?;
            result.insert(
                id.clone(),
                Arc::new(ResolvedConnection {
                    ssh_program,
                    connection_id: id.clone(),
                    configuration_sha256: format!("{:x}", Sha256::digest(bytes)),
                    config: config.clone(),
                }),
            );
        }
        Ok(result)
    }
}
#[derive(Clone)]
pub(crate) struct ResolvedConnection {
    pub(crate) ssh_program: PathBuf,
    pub(crate) connection_id: String,
    pub(crate) configuration_sha256: String,
    pub(crate) config: ConnectionConfig,
}
impl fmt::Debug for ResolvedConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedConnection")
            .field("connection_id", &self.connection_id)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoteSshSource {
    pub(crate) workspace_id: Uuid,
    pub(crate) connection_id: String,
    pub(crate) configuration_sha256: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) user: String,
    pub(crate) host_key_sha256: String,
    pub(crate) scope: AuthorizationScope,
    #[serde(default)]
    pub(crate) execute: bool,
    #[serde(default)]
    pub(crate) write: bool,
}
impl RemoteSshSource {
    pub(crate) fn valid_for(&self, workspace: Uuid) -> bool {
        !workspace.is_nil()
            && self.workspace_id == workspace
            && valid_id(&self.connection_id)
            && valid_digest(&self.configuration_sha256)
            && valid_host(&self.host)
            && valid_user(&self.user)
            && self.port != 0
            && self
                .host_key_sha256
                .strip_prefix("SHA256:")
                .is_some_and(|s| {
                    STANDARD_NO_PAD
                        .decode(s)
                        .is_ok_and(|v| v.len() == 32 && STANDARD_NO_PAD.encode(v) == s)
                })
            && (!self.write || self.scope == AuthorizationScope::AccountReadwrite)
    }
}
impl RemoteSshSource {
    pub(crate) fn grant_scope(&self) -> &'static str {
        match (self.execute, self.write) {
            (false, false) => "read",
            (true, false) => "read_execute",
            (false, true) => "read_write",
            (true, true) => "read_execute_write",
        }
    }
    pub(crate) fn required_scopes(&self) -> &'static [&'static str] {
        match (self.execute, self.write) {
            (false, false) => &["read"],
            (true, false) => &["read", "execute"],
            (false, true) => &["read", "write"],
            (true, true) => &["read", "execute", "write"],
        }
    }
}
impl ResolvedConnection {
    pub(crate) fn source(&self, workspace_id: Uuid) -> RemoteSshSource {
        RemoteSshSource {
            workspace_id,
            connection_id: self.connection_id.clone(),
            configuration_sha256: self.configuration_sha256.clone(),
            host: self.config.host.clone(),
            port: self.config.port,
            user: self.config.user.clone(),
            host_key_sha256: self.config.host_key_sha256.clone(),
            scope: self.config.authorization_scope,
            execute: self.config.allow_execute,
            write: self.config.allow_write,
        }
    }
}
#[derive(Clone, Debug)]
pub(crate) struct CapturedRemoteSsh {
    pub(crate) source: RemoteSshSource,
    pub(crate) connection: Arc<ResolvedConnection>,
    pub(crate) grant_id: Uuid,
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct RemoteSshGrant {
    pub(crate) grant_id: Uuid,
    pub(crate) target: &'static str,
    pub(crate) scope: &'static str,
    pub(crate) created_by: Uuid,
    pub(crate) workspace_id: Uuid,
    pub(crate) consumer_session_id: Uuid,
    pub(crate) source: RemoteSshSource,
    pub(crate) created_at: String,
}
#[derive(Default)]
pub(crate) struct Registry {
    pub(crate) grants: Vec<RemoteSshGrant>,
    pub(crate) history: BTreeMap<Uuid, std::collections::VecDeque<serde_json::Value>>,
    pub(crate) truncated: std::collections::BTreeSet<Uuid>,
}
impl Registry {
    pub(crate) fn record(&mut self, grant: &RemoteSshGrant, action: &str) {
        let events = self.history.entry(grant.created_by).or_default();
        if events.len() == 128 {
            events.pop_front();
            self.truncated.insert(grant.created_by);
        }
        events.push_back(serde_json::json!({"event_id":Uuid::new_v4(),"action":action,"grant":grant,"occurred_at":chrono::Utc::now().to_rfc3339()}));
    }
}
pub(crate) fn denied(code: &'static str) -> crate::wire::RpcError {
    crate::wire::RpcError::new(crate::wire::CONFLICT, "SSH authority is unavailable")
        .with_data(serde_json::json!({"section":"grant","target":"remote_ssh","code":code}))
}

#[cfg(test)]
#[path = "../tests/unit/remote_ssh.rs"]
mod tests;

#[cfg(test)]
pub(crate) fn test_settings() -> RemoteSshSettings {
    tests::settings()
}
