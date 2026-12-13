//! Ingress configuration injected into the Core process.
//!
//! Core treats `PA_INGRESS_CONFIG_JSON` as the opaque WebUI plugin config. We
//! only set the fields the preset WebUI understands; Core's `env_allowlist`
//! already forwards `PA_DEBUG_UI_TOKEN`.

use serde_json::{Value, json};

pub const DEFAULT_IDLE_TIMEOUT_SECONDS: u64 = 8 * 60 * 60;
pub const TOKEN_ENV: &str = "PA_DEBUG_UI_TOKEN";

pub fn build_ingress_json(port: u16, idle_timeout_seconds: u64) -> String {
    serde_json::to_string(&json!({
        "bind": "127.0.0.1",
        "port": port,
        "token_env": TOKEN_ENV,
        "idle_timeout_seconds": idle_timeout_seconds,
        "type": "access",
    }))
    .expect("ingress configuration is a JSON object")
}

pub fn ingress_value(port: u16, idle_timeout_seconds: u64) -> Value {
    serde_json::from_str(&build_ingress_json(port, idle_timeout_seconds))
        .expect("ingress configuration is valid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingress_configuration_contains_only_expected_fields() {
        let value = ingress_value(41234, DEFAULT_IDLE_TIMEOUT_SECONDS);
        assert_eq!(value["bind"], "127.0.0.1");
        assert_eq!(value["port"], 41234);
        assert_eq!(value["token_env"], TOKEN_ENV);
        assert_eq!(value["idle_timeout_seconds"], DEFAULT_IDLE_TIMEOUT_SECONDS);
        assert_eq!(value["type"], "access");
        assert_eq!(value.as_object().unwrap().len(), 5);
    }

    #[test]
    fn idle_timeout_is_configurable() {
        let value = ingress_value(1, 60);
        assert_eq!(value["idle_timeout_seconds"], 60);
    }
}
