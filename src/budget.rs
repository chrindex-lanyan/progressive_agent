//! Session-lifetime accounting. Journal observations never grant execution authority.
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::journal::{JournalEvent, ModelSelection};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetSettings {
    pub max_requests: Option<u64>,
    pub max_tokens: Option<u64>,
    pub prices: Vec<ModelPrice>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    pub selection: ModelSelection,
    pub version: String,
    pub currency: String,
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cached_input_per_million: Option<f64>,
}

impl BudgetSettings {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self
            .max_requests
            .is_some_and(|v| !(1..=1_000_000_000).contains(&v))
            || self
                .max_tokens
                .is_some_and(|v| !(1..=1_000_000_000_000).contains(&v))
            || self.prices.len() > 64
        {
            return Err("cumulative budget is outside supported bounds");
        }
        let mut models = HashSet::new();
        for price in &self.prices {
            price.validate()?;
            if !models.insert((&price.selection.provider_id, &price.selection.model_id)) {
                return Err("duplicate cumulative model price");
            }
        }
        Ok(())
    }
}

impl ModelPrice {
    fn validate(&self) -> Result<(), &'static str> {
        let valid_text =
            |s: &str| !s.trim().is_empty() && s.len() <= 128 && !s.chars().any(char::is_control);
        if !valid_text(&self.selection.provider_id)
            || !valid_text(&self.selection.model_id)
            || !valid_text(&self.version)
            || self.currency.len() != 3
            || !self.currency.bytes().all(|b| b.is_ascii_uppercase())
            || [
                Some(self.input_per_million),
                Some(self.output_per_million),
                self.cached_input_per_million,
            ]
            .into_iter()
            .flatten()
            .any(|v| !v.is_finite() || !(0.0..=1_000_000_000.0).contains(&v))
        {
            return Err("invalid cumulative model price");
        }
        Ok(())
    }

    fn estimate(&self, usage: &Value) -> Option<f64> {
        let input = usage["prompt_tokens"].as_u64()?;
        let output = usage["completion_tokens"].as_u64()?;
        let cached = if self.cached_input_per_million.is_some() {
            usage["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or_else(|| usage["prompt_cache_hit_tokens"].as_u64())?
        } else {
            0
        };
        if cached > input {
            return None;
        }
        Some(
            ((input - cached) as f64 * self.input_per_million
                + cached as f64
                    * self
                        .cached_input_per_million
                        .unwrap_or(self.input_per_million)
                + output as f64 * self.output_per_million)
                / 1_000_000.0,
        )
    }
}

/// Existing pre-ledger observations captured before activation. Missing usage
/// has no defensible reservation; enabling a token limit fails closed for it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyUsage {
    pub requests: u64,
    pub reported_tokens: u64,
    pub unknown_usage_requests: u64,
}

pub(crate) fn total_tokens(usage: &Value) -> Option<u64> {
    let known = usage["prompt_tokens"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(usage["completion_tokens"].as_u64().unwrap_or(0));
    let components = usage["prompt_tokens"]
        .as_u64()
        .zip(usage["completion_tokens"].as_u64())
        .and_then(|(a, b)| a.checked_add(b));
    // Malformed smaller totals must not undercharge known components.
    match (usage["total_tokens"].as_u64(), components) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b).map(|v| v.max(known)),
    }
}

impl LegacyUsage {
    pub(crate) fn observe(&mut self, usage: &Value) {
        self.observe_tokens(total_tokens(usage));
    }

    fn observe_tokens(&mut self, tokens: Option<u64>) {
        self.requests = self.requests.saturating_add(1);
        match tokens {
            Some(tokens) => self.reported_tokens = self.reported_tokens.saturating_add(tokens),
            None => self.unknown_usage_requests = self.unknown_usage_requests.saturating_add(1),
        }
    }
}

#[derive(Default)]
pub(crate) struct LegacyRequests {
    requests: HashMap<Uuid, Option<u64>>,
    latest: HashMap<String, Uuid>,
}

impl LegacyRequests {
    pub(crate) fn observe(&mut self, event: &JournalEvent) {
        if event.kind == "model.request.started" {
            self.requests.insert(event.event_id, None);
            if let Some(snapshot) = event.payload["snapshot_event_id"].as_str() {
                self.latest.insert(snapshot.to_owned(), event.event_id);
            }
        } else if event.kind == "model.response"
            || (event.kind == "context.summary"
                && event.payload["status"] == "ok"
                && event.payload["reused"] != true)
        {
            let id = event.payload["snapshot_event_id"]
                .as_str()
                .and_then(|id| self.latest.remove(id))
                .unwrap_or(event.event_id);
            self.requests
                .insert(id, total_tokens(&event.payload["usage"]));
        }
    }

    pub(crate) fn finish(self) -> LegacyUsage {
        let mut usage = LegacyUsage::default();
        for tokens in self.requests.into_values() {
            usage.observe_tokens(tokens);
        }
        usage
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Admission {
    pub request_id: Uuid,
    pub run_id: Uuid,
    pub purpose: String,
    pub selection: ModelSelection,
    pub request_bytes: u64,
    pub output_tokens: u64,
    pub reserved_tokens: u64,
    pub max_requests: Option<u64>,
    pub max_tokens: Option<u64>,
    pub price: Option<ModelPrice>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settlement {
    pub request_id: Uuid,
    pub status: String,
    pub usage: Option<Value>,
}

// Only the engine's explicit, zero-based retry ordinal establishes a retry.
pub(crate) fn retry_identity(payload: &Value) -> Option<(Uuid, Uuid)> {
    if payload.get("attempt")?.as_u64()? == 0 {
        return None;
    }
    Some((
        payload.get("attempt_id")?.as_str()?.parse().ok()?,
        payload.get("run_id")?.as_str()?.parse().ok()?,
    ))
}

#[derive(Default)]
pub(crate) struct Ledger {
    pub opened: bool,
    pub legacy: LegacyUsage,
    requests: BTreeMap<Uuid, (Admission, Option<Settlement>)>,
    request_charge: u128,
}

impl Ledger {
    pub(crate) fn from_events(history: &[JournalEvent]) -> Result<Self, &'static str> {
        let mut ledger = Self::default();
        for event in history {
            ledger.observe(event)?;
        }
        Ok(ledger)
    }

    // Track outstanding reservations while checking the frozen limit at each admission.
    pub(crate) fn observe(&mut self, event: &JournalEvent) -> Result<(), &'static str> {
        match event.kind.as_str() {
            "budget.opened" => {
                if self.opened {
                    return Err("duplicate budget baseline");
                }
                self.legacy = serde_json::from_value(event.payload.clone())
                    .map_err(|_| "invalid budget baseline")?;
                if self.legacy.unknown_usage_requests > self.legacy.requests {
                    return Err("invalid legacy usage count");
                }
                self.opened = true;
            }
            "budget.admitted" => {
                let admission: Admission = serde_json::from_value(event.payload.clone())
                    .map_err(|_| "invalid budget admission")?;
                if !self.opened
                    || admission.request_id.is_nil()
                    || admission.run_id.is_nil()
                    // Keep retired historical purposes ("auto_approval", "subagent", "kb_organization")
                    // so existing session journals still reconcile cleanly after feature retirement.
                    || !matches!(
                        admission.purpose.as_str(),
                        "main"
                            | "context_summary"
                            | "auto_approval"
                            | "member"
                            | "subagent"
                            | "kb_organization"
                    )
                    || admission.request_bytes == 0
                    || admission.output_tokens == 0
                    || admission.request_bytes.checked_add(admission.output_tokens)
                        != Some(admission.reserved_tokens)
                    || admission.selection.provider_id.trim().is_empty()
                    || admission.selection.model_id.trim().is_empty()
                    || self.requests.contains_key(&admission.request_id)
                {
                    return Err("invalid budget admission identity or reservation");
                }
                BudgetSettings {
                    max_requests: admission.max_requests,
                    max_tokens: admission.max_tokens,
                    prices: Vec::new(),
                }
                .validate()?;
                if let Some(price) = &admission.price {
                    price.validate()?;
                    if price.selection != admission.selection {
                        return Err("budget price model mismatch");
                    }
                }
                if admission
                    .max_requests
                    .is_some_and(|limit| self.request_count() >= limit)
                    || admission.max_tokens.is_some_and(|limit| {
                        self.legacy.unknown_usage_requests > 0
                            || self
                                .request_charge
                                .saturating_add(u128::from(self.legacy.reported_tokens))
                                .saturating_add(u128::from(admission.reserved_tokens))
                                > u128::from(limit)
                    })
                {
                    return Err("budget admission exceeds frozen limit");
                }
                self.request_charge = self
                    .request_charge
                    .saturating_add(u128::from(admission.reserved_tokens));
                self.requests
                    .insert(admission.request_id, (admission, None));
            }
            "budget.settled" => {
                let settlement: Settlement = serde_json::from_value(event.payload.clone())
                    .map_err(|_| "invalid budget settlement")?;
                if !matches!(
                    settlement.status.as_str(),
                    "completed" | "failed" | "not_sent"
                ) || settlement.usage.as_ref().is_some_and(|v| !v.is_object())
                    || (settlement.status == "not_sent" && settlement.usage.is_some())
                {
                    return Err("invalid budget settlement status or usage");
                }
                let (admission, result) = self
                    .requests
                    .get_mut(&settlement.request_id)
                    .ok_or("budget settlement has no admission")?;
                if result.is_some() {
                    return Err("duplicate budget settlement");
                }
                self.request_charge = self
                    .request_charge
                    .saturating_sub(u128::from(Self::charge(admission, None).0))
                    .saturating_add(u128::from(Self::charge(admission, Some(&settlement)).0));
                *result = Some(settlement);
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn request_count(&self) -> u64 {
        self.legacy
            .requests
            .saturating_add(self.requests.len() as u64)
    }

    fn charge(admission: &Admission, settlement: Option<&Settlement>) -> (u64, Option<u64>) {
        if settlement.is_some_and(|v| v.status == "not_sent") {
            return (0, Some(0));
        }
        let actual = settlement
            .and_then(|s| s.usage.as_ref())
            .and_then(total_tokens);
        let known = settlement
            .and_then(|s| s.usage.as_ref())
            .map(|u| {
                u["prompt_tokens"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(u["completion_tokens"].as_u64().unwrap_or(0))
            })
            .unwrap_or(0);
        (
            actual.unwrap_or(admission.reserved_tokens.max(known)),
            actual,
        )
    }

    pub(crate) fn charged_tokens(&self) -> u64 {
        u64::try_from(
            self.request_charge
                .saturating_add(u128::from(self.legacy.reported_tokens)),
        )
        .unwrap_or(u64::MAX)
    }

    pub(crate) fn refusal(
        &self,
        max_requests: Option<u64>,
        max_tokens: Option<u64>,
        reservation: u64,
    ) -> Option<&'static str> {
        if max_requests.is_some_and(|limit| self.request_count() >= limit) {
            return Some("cumulative_request_budget");
        }
        if let Some(limit) = max_tokens {
            if self.legacy.unknown_usage_requests > 0 {
                return Some("cumulative_legacy_usage_unknown");
            }
            if self
                .charged_tokens()
                .checked_add(reservation)
                .is_none_or(|total| total > limit)
            {
                return Some("cumulative_token_budget");
            }
        }
        None
    }

    pub(crate) fn projection(&self, settings: &BudgetSettings, history: &[JournalEvent]) -> Value {
        // Admission and start records have independent identities and may be read
        // in either order. Count each matching admission once, including replays.
        let retries = history
            .iter()
            .filter(|event| event.kind == "model.request.started")
            .filter_map(|event| retry_identity(&event.payload))
            .filter(|(id, run)| {
                self.requests.get(id).is_some_and(|(admission, _)| {
                    admission.run_id == *run
                        && matches!(admission.purpose.as_str(), "main" | "auto_approval")
                })
            })
            .map(|(id, _)| id)
            .collect::<HashSet<_>>();
        let mut reported = self.legacy.reported_tokens;
        let mut unknown = self.legacy.unknown_usage_requests;
        let mut estimated = 0u64;
        let mut pending = 0u64;
        let mut failed = 0u64;
        let mut not_sent = 0u64;
        let mut unpriced = self.legacy.requests;
        let mut by_purpose = BTreeMap::<String, u64>::new();
        let mut costs = BTreeMap::<String, f64>::new();
        for (a, s) in self.requests.values() {
            *by_purpose.entry(a.purpose.clone()).or_default() += 1;
            let (charge, actual) = Self::charge(a, s.as_ref());
            if let Some(actual) = actual {
                reported = reported.saturating_add(actual);
            } else {
                unknown += 1;
                estimated = estimated.saturating_add(charge);
            }
            if s.is_none() {
                pending += 1;
            }
            if s.as_ref().is_some_and(|s| s.status == "failed") {
                failed += 1;
            }
            if s.as_ref().is_some_and(|s| s.status == "not_sent") {
                not_sent += 1;
                continue;
            }
            let cost = a.price.as_ref().and_then(|p| {
                s.as_ref()
                    .and_then(|s| s.usage.as_ref())
                    .and_then(|u| p.estimate(u))
                    .map(|v| (&p.currency, v))
            });
            if let Some((currency, cost)) = cost {
                *costs.entry(currency.clone()).or_default() += cost;
            } else {
                unpriced += 1;
            }
        }
        let first = history
            .iter()
            .find(|e| e.kind == "run.started" || e.kind == "budget.admitted");
        let last = history.iter().rev().find(|e| {
            matches!(
                e.kind.as_str(),
                "run.finished" | "run.interrupted" | "budget.settled"
            )
        });
        let elapsed = first.zip(last).and_then(|(a, b)| {
            let a = chrono::DateTime::parse_from_rfc3339(&a.created_at).ok()?;
            let b = chrono::DateTime::parse_from_rfc3339(&b.created_at).ok()?;
            u64::try_from((b - a).num_milliseconds()).ok()
        });
        let last_run = history
            .iter()
            .rev()
            .find(|e| e.kind == "run.finished" || e.kind == "run.interrupted");
        json!({
            "scope":"session_lifetime_including_members", "requests":self.request_count(),
            "legacy_requests":self.legacy.requests, "legacy_reported_tokens":self.legacy.reported_tokens,
            "recorded_retry_requests":retries.len(), "reported_tokens":reported,
            "charged_tokens":self.charged_tokens(), "estimated_tokens":estimated,
            "unknown_usage_requests":unknown, "legacy_unknown_usage_requests":self.legacy.unknown_usage_requests,
            "pending_requests":pending, "failed_requests":failed, "not_sent_requests":not_sent,
            "by_purpose":by_purpose, "max_requests":settings.max_requests, "max_tokens":settings.max_tokens,
            "remaining_requests":settings.max_requests.map(|v| v.saturating_sub(self.request_count())),
            "remaining_tokens":settings.max_tokens.filter(|_| self.legacy.unknown_usage_requests==0).map(|v| v.saturating_sub(self.charged_tokens())),
            "cost_status":if unpriced>0 {"unknown"} else {"estimated"}, "unpriced_requests":unpriced,
            "cost_estimates":costs.into_iter().map(|(currency,subtotal)| json!({"currency":currency,"known_subtotal":subtotal,"total":if unpriced==0 {Some(subtotal)} else {None}})).collect::<Vec<_>>(),
            "observed_wall_ms":elapsed, "last_run":last_run.map(|e|json!({"event_id":e.event_id,"kind":e.kind,"result":e.payload})),
            "reservation_basis":"request_utf8_bytes_plus_output_limit",
        })
    }
}

#[cfg(test)]
#[path = "../tests/unit/budget.rs"]
mod tests;
