//! Account usage belongs to the saved provider, independent of inference and sessions.
use std::collections::BTreeSet;
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

use super::*;
use crate::providers::plugin::{self, Operation};

const TTL_MS: i64 = 60_000;
const TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Params {
    provider_id: String,
    model_id: String,
    #[serde(default)]
    refresh: bool,
}

// Only these fields cross the operator RPC. Model matching happens here using
// the configured wire name, never the display name or a caller-provided URL.
#[derive(Deserialize, Serialize)]
struct Window {
    period: Period,
    #[serde(skip_serializing_if = "Option::is_none")]
    remaining_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reset_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unlimited: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approximate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_specific: Option<bool>,
    #[serde(skip_serializing)]
    models: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Period {
    Week,
    Month,
    CodeMonth,
    FiveHour,
    Other,
}

#[derive(Deserialize)]
struct Snapshot {
    windows: Vec<Window>,
    credits: Option<f64>,
    credits_unlimited: Option<bool>,
}

#[derive(Default)]
struct Entry {
    last_query: Option<Instant>,
    data: Option<(i64, Snapshot)>,
    error: Option<&'static str>,
    retry_at_ms: Option<i64>,
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
enum Account {
    OAuth(String),
    Plan(String),
}

impl Account {
    fn models<'a>(&self, catalog: &'a ProviderCatalog) -> BTreeSet<&'a str> {
        // Several provider entries may share one ChatGPT account and its limits.
        catalog
            .providers
            .iter()
            .filter(|(id, p)| {
                p.enabled
                    && match self {
                        Self::OAuth(alias) => {
                            p.account_ref.as_ref() == Some(alias)
                                && p.plugin.as_deref()
                                    == Some(crate::plugin_registry::PRESET_OPENAI_OAUTH_ID)
                        }
                        Self::Plan(name) => *id == name,
                    }
            })
            .flat_map(|(_, p)| p.models.values())
            .filter(|model| model.enabled)
            .map(|model| model.wire_model.as_str())
            .collect()
    }
}

struct Slot {
    credential: CredentialFingerprint,
    entry: Arc<AsyncMutex<Entry>>,
}

// One registry represents one settings revision. Only concurrent requests for
// the same subscription wait for each other, including forced refreshes.
#[derive(Default)]
pub(super) struct Cache(Mutex<BTreeMap<Account, Slot>>);

impl Cache {
    fn slot(&self, id: &Account, credential: CredentialFingerprint) -> Arc<AsyncMutex<Entry>> {
        let mut slots = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get(id)
            && slot.credential == credential
        {
            return Arc::clone(&slot.entry);
        }
        let entry = Arc::default();
        slots.insert(
            id.to_owned(),
            Slot {
                credential,
                entry: Arc::clone(&entry),
            },
        );
        entry
    }

    fn current(&self, id: &Account, entry: &Arc<AsyncMutex<Entry>>) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .is_some_and(|slot| Arc::ptr_eq(&slot.entry, entry))
    }
}

impl Entry {
    fn needs_query(&self, requested: Instant, refresh: bool, now: i64) -> bool {
        if self.retry_at_ms.is_some_and(|at| at > now) {
            return false;
        }
        let Some(last) = self.last_query else {
            return true;
        };
        if last >= requested {
            return false;
        }
        refresh
            || requested.duration_since(last) >= Duration::from_millis(TTL_MS as u64)
            || self.retry_at_ms.is_some()
            || (self.error.is_none()
                && self.data.as_ref().is_some_and(|(updated, snapshot)| {
                    snapshot
                        .windows
                        .iter()
                        .any(|w| w.reset_at_ms.is_some_and(|at| *updated < at && at <= now))
                }))
    }

    fn record(&mut self, result: Result<Snapshot, ProviderError>, now: i64) {
        self.last_query = Some(Instant::now());
        self.retry_at_ms = None;
        match result {
            Ok(snapshot) => {
                self.data = Some((now, snapshot));
                self.error = None;
            }
            Err(error) => {
                self.error = Some(match (error.http_status(), error.code(), error.kind()) {
                    (Some(429), _, _) => "rate_limited",
                    (Some(401 | 403), _, _)
                    | (_, "oauth_session_expired" | "quota_unauthorized", _) => "unauthorized",
                    (
                        _,
                        "quota_invalid_response"
                        | "oauth_invalid_response"
                        | "invalid_json"
                        | "response_too_large",
                        _,
                    ) => "invalid_response",
                    (_, _, "timeout") => "timeout",
                    _ => "unavailable",
                });
                let delay = error
                    .refresh_after()
                    .and_then(|d| i64::try_from(d.as_millis()).ok())
                    .or_else(|| (error.http_status() == Some(429)).then_some(TTL_MS));
                self.retry_at_ms = delay.map(|ms| now.saturating_add(ms));
            }
        }
    }

    fn present(&self, output: &mut Value, model: &str, now: i64) {
        if let Some(error) = self.error {
            output["error"] = json!(error);
            if let Some(retry) = self.retry_at_ms.filter(|at| *at > now) {
                output["retry_at_ms"] = json!(retry);
            }
        }
        if let Some((updated, snapshot)) = &self.data {
            output["updated_at_ms"] = json!(updated);
            output["stale"] = json!(self.error.is_some());
            let windows: Vec<_> = snapshot
                .windows
                .iter()
                .filter(|w| {
                    w.models
                        .as_ref()
                        .is_none_or(|models| models.iter().any(|id| id == model))
                })
                .map(|w| {
                    let mut row = json!(w);
                    if w.reset_at_ms.is_some_and(|at| at <= now) {
                        row["remaining_percent"] = Value::Null;
                        row["unlimited"] = Value::Null;
                    }
                    row
                })
                .collect();
            output["windows"] = Value::Array(windows);
            if let Some(credits) = snapshot.credits {
                output["credits"] = json!(credits);
            }
            if snapshot.credits_unlimited == Some(true) {
                output["credits_unlimited"] = json!(true);
            }
        }
    }
}

impl ProviderRegistry {
    pub(crate) fn clear_oauth_quota(&self, account: &str) {
        self.quota
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&Account::OAuth(account.to_owned()));
    }

    pub(crate) async fn quota(
        &self,
        args: Params,
        cancel: CancellationToken,
    ) -> Result<Value, RpcError> {
        let mut output =
            json!({"provider_id":args.provider_id,"model_id":args.model_id,"windows":[]});
        let invalid = || RpcError::invalid_params("unknown provider or model");
        let provider = self
            .catalog
            .providers
            .get(&args.provider_id)
            .filter(|p| p.enabled)
            .ok_or_else(invalid)?;
        let model = provider
            .models
            .get(&args.model_id)
            .filter(|m| m.enabled)
            .ok_or_else(invalid)?;
        if provider.quota_kind().is_none() {
            output["error"] = json!("unsupported");
            return Ok(output);
        }
        let route = self.plugin_route(provider)?.ok_or_else(invalid)?;
        let (account, source) = if let Some(alias) = &provider.account_ref {
            (
                Account::OAuth(alias.clone()),
                CredentialSource::PluginAccount,
            )
        } else {
            let key = CredentialSource::select(
                &provider.api_key_env,
                &provider.api_key_file,
                self.key_lookup.as_ref(),
            )?;
            (Account::Plan(args.provider_id), key)
        };
        let requested = Instant::now();
        let slot = self.quota.slot(&account, source.fingerprint());
        let mut entry = slot.lock().await;
        if entry.needs_query(requested, args.refresh, Utc::now().timestamp_millis()) {
            let result = self
                .fetch_quota(provider, &account, &route, source, cancel)
                .await;
            if matches!(&result, Err(error) if error.kind() == "cancelled") {
                return Err(RpcError::new(NOT_READY, "quota query cancelled"));
            }
            entry.record(result, Utc::now().timestamp_millis());
        }
        if !self.quota.current(&account, &slot) {
            return Err(RpcError::new(CONFLICT, "provider account changed"));
        }
        entry.present(
            &mut output,
            &model.wire_model,
            Utc::now().timestamp_millis(),
        );
        Ok(output)
    }

    async fn fetch_quota(
        &self,
        provider: &ProviderDefinition,
        account: &Account,
        route: &Route,
        source: CredentialSource,
        cancel: CancellationToken,
    ) -> Result<Snapshot, ProviderError> {
        let models = account.models(&self.catalog);
        let mut params = json!({"base_url":provider.base_url, "models":models,
            "connect_timeout_ms": provider.connect_timeout_ms, "idle_timeout_ms": TIMEOUT.as_millis()});
        let routes = self.network().snapshot();
        let proxy_error = |_| fail("configuration", "preset_proxy_scheme");
        if let Some(account) = &provider.account_ref {
            params["account_ref"] = json!(account);
            plugin::oauth_routes(&mut params, &routes, true).map_err(proxy_error)?;
        } else {
            let url = reqwest::Url::parse(&provider.base_url)
                .map_err(|_| fail("configuration", "invalid_base_url"))?;
            params["proxy"] = json!(routes.for_url(&url).map_err(proxy_error)?);
            params["api_key"] = json!(
                source
                    .materialize()
                    .map_err(|_| fail("configuration", "missing_key"))?
                    .value
            );
        }
        let response = plugin::call(
            (route, Operation::Quota),
            params,
            TIMEOUT,
            Instant::now() + TIMEOUT,
            cancel,
            None,
            |_| Ok(false),
        )
        .await?;
        serde_json::from_value(response).map_err(|_| fail("protocol", "quota_invalid_response"))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/providers/quota.rs"]
mod tests;
