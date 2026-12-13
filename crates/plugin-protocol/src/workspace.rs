#![forbid(unsafe_code)]
//! Workspace backend plugin protocol types and handshake validation.
//!
//! Shared between Core (`progressive_agent`) and `kind = "workspace"` plugins
//! (starting with the preset `plugins/ssh` plugin) so manifest declarations,
//! handshake envelopes, and capability checks cannot drift.

use serde::{Deserialize, Serialize};

use crate::ProtocolVersion;

pub const WORKSPACE_PROTOCOL_MAJOR: u16 = 1;
pub const WORKSPACE_PROTOCOL_MINOR: u16 = 0;

pub const VALID_WORKSPACE_CAPABILITIES: &[&str] =
    &["fs", "search", "exec", "job", "sandbox", "shell"];

pub const METHOD_HANDSHAKE: &str = "workspace.handshake";
pub const METHOD_CAPABILITIES: &str = "workspace.capabilities";

pub const fn protocol_version() -> ProtocolVersion {
    ProtocolVersion {
        major: WORKSPACE_PROTOCOL_MAJOR,
        minor: WORKSPACE_PROTOCOL_MINOR,
    }
}

pub fn is_valid_capability(cap: &str) -> bool {
    VALID_WORKSPACE_CAPABILITIES.contains(&cap)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HandshakeParams {
    pub protocol: ProtocolVersion,
    pub core_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HandshakeResult {
    pub protocol: ProtocolVersion,
    pub backend_id: String,
    pub plugin_version: String,
    pub capabilities: Vec<String>,
}

impl HandshakeResult {
    pub fn is_protocol_compatible(&self) -> bool {
        self.protocol.major == WORKSPACE_PROTOCOL_MAJOR
    }

    pub fn validate(&self, expected_backend_id: &str) -> Result<(), &'static str> {
        if !self.is_protocol_compatible() {
            return Err("unsupported_workspace_protocol");
        }
        if self.backend_id != expected_backend_id {
            return Err("workspace_backend_id_mismatch");
        }
        let version = self.plugin_version.trim();
        if version.is_empty() || version.len() > 64 || version.chars().any(char::is_control) {
            return Err("invalid_plugin_version");
        }
        if self.capabilities.is_empty()
            || !self
                .capabilities
                .iter()
                .all(|cap| is_valid_capability(cap.as_str()))
        {
            return Err("invalid_workspace_capability");
        }
        Ok(())
    }

    pub fn has_capability(&self, name: &str) -> bool {
        self.capabilities.iter().any(|cap| cap == name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesResult {
    pub backend_id: String,
    pub capabilities: Vec<String>,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_validation_checks_protocol_backend_and_capabilities() {
        let valid = HandshakeResult {
            protocol: protocol_version(),
            backend_id: "ssh".into(),
            plugin_version: "0.1.0".into(),
            capabilities: vec!["fs".into(), "exec".into(), "sandbox".into()],
        };
        assert!(valid.validate("ssh").is_ok());
        assert!(valid.has_capability("fs"));
        assert!(!valid.has_capability("shell"));

        let mut bad_major = valid.clone();
        bad_major.protocol.major = WORKSPACE_PROTOCOL_MAJOR + 1;
        assert_eq!(
            bad_major.validate("ssh"),
            Err("unsupported_workspace_protocol")
        );

        assert_eq!(
            valid.validate("other"),
            Err("workspace_backend_id_mismatch")
        );

        let mut bad_cap = valid.clone();
        bad_cap.capabilities.push("bogus".into());
        assert_eq!(bad_cap.validate("ssh"), Err("invalid_workspace_capability"));

        let mut empty_caps = valid.clone();
        empty_caps.capabilities.clear();
        assert_eq!(
            empty_caps.validate("ssh"),
            Err("invalid_workspace_capability")
        );
    }

    #[test]
    fn handshake_types_reject_unknown_fields() {
        let raw = r#"{"protocol":{"major":1,"minor":0},"core_version":"0.1.0","extra":1}"#;
        assert!(serde_json::from_str::<HandshakeParams>(raw).is_err());

        let raw_cap =
            r#"{"backend_id":"ssh","capabilities":["fs"],"ready":false,"unknown_field":true}"#;
        assert!(serde_json::from_str::<CapabilitiesResult>(raw_cap).is_err());
    }
}
