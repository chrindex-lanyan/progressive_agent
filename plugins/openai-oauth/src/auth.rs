//! One-shot processes share a private store. The account reference binds a PA
//! conversation to one ChatGPT workspace member, not to a rotating access token.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::ErrorKind,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::infer::Failure;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const ISSUER: &str = "https://auth.openai.com";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const STORAGE: &str = "oauth_storage";
const NETWORK: &str = "oauth_network";
const INVALID: &str = "oauth_invalid_response";
const EXPIRED: &str = "oauth_session_expired";
const EXCHANGE: &str = "oauth_exchange_failed";
const LOGIN_EXPIRED: &str = "oauth_login_expired";
const UNSUPPORTED_REGION: &str = "oauth_unsupported_region";
const BAD_REQUEST: &str = "oauth_invalid_request";

type Result<T> = std::result::Result<T, &'static str>;

pub struct Credentials {
    pub access_token: String,
    pub account_id: String,
    pub lite_models: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
struct Account {
    access_token: String,
    refresh_token: String,
    expires_at: u64,
    account_id: String,
    user_id: String,
    // Discovery and inference run in different plugin processes.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    lite_models: BTreeSet<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Grant {
    login_id: String,
    device_auth_id: String,
    user_code: String,
    interval: u64,
    expires_at: u64,
    #[serde(default)]
    exchanging: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct Store {
    accounts: BTreeMap<String, Account>,
    recent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    starting: Option<String>,
    pending: Option<Grant>,
}

impl Store {
    fn load(dir: &Path) -> Result<Self> {
        match fs::read(dir.join("auth.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| STORAGE),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(_) => Err(STORAGE),
        }
    }

    // Lock a stable file rather than the file replaced at commit. A second
    // process must reread the rotated refresh token after acquiring the lock.
    async fn locked(dir: &Path) -> Result<(File, Self)> {
        let path = dir.join("auth.lock");
        let guard = tokio::task::spawn_blocking(move || {
            let file = File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            file.lock()?;
            Ok::<_, std::io::Error>(file)
        })
        .await
        .map_err(|_| STORAGE)?
        .map_err(|_| STORAGE)?;
        Ok((guard, Self::load(dir)?))
    }

    fn save(&self, dir: &Path) -> Result<()> {
        // PA creates the private parent directory with owner-only permissions.
        let file = tempfile::NamedTempFile::new_in(dir).map_err(|_| STORAGE)?;
        serde_json::to_writer(file.as_file(), self).map_err(|_| STORAGE)?;
        file.as_file().sync_all().map_err(|_| STORAGE)?;
        file.persist(dir.join("auth.json")).map_err(|_| STORAGE)?;
        Ok(())
    }

    fn remove(&mut self, account_ref: &str) {
        self.accounts.remove(account_ref);
        if self.recent.as_deref() == Some(account_ref) {
            self.recent = None;
        }
    }

    fn grant(&self, login_id: &str) -> Result<&Grant> {
        self.pending
            .as_ref()
            .filter(|g| g.login_id == login_id && now() < g.expires_at)
            .ok_or(LOGIN_EXPIRED)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

// A 403 during polling also means the user has not confirmed yet. Only
// recognize the explicit server code, never its free-form message.
async fn region_denied(response: Response) -> bool {
    crate::infer::read_json(response, 8192)
        .await
        .is_ok_and(|body| {
            ["code", "type"]
                .iter()
                .any(|&key| body["error"][key] == "unsupported_country_region_territory")
        })
}

fn seconds(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|v| *v > 0)
}

fn grant_expiry(value: &Value) -> u64 {
    if let Some(n) = seconds(value) {
        return if n > 1_000_000_000_000 { n / 1_000 } else { n };
    }
    nonempty(value)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp().max(0) as u64)
        .unwrap_or_else(|| now() + 900)
}

// These issuer-returned claims identify the workspace for routing only.
// Neither the ID token nor the user's email is retained in the account file.
fn claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
}

impl Account {
    fn from_tokens(tokens: &Value, old: Option<&Self>) -> Result<Self> {
        let access_token = nonempty(&tokens["access_token"]).ok_or(INVALID)?;
        let refresh_token = nonempty(&tokens["refresh_token"])
            .or_else(|| old.map(|a| a.refresh_token.as_str()))
            .ok_or(INVALID)?;
        let id = nonempty(&tokens["id_token"]).and_then(claims);
        let access = claims(access_token);
        let claim = |key: &str| {
            id.iter().chain(access.iter()).find_map(|payload| {
                nonempty(&payload["https://api.openai.com/auth"][key])
                    .or_else(|| nonempty(&payload[key]))
            })
        };
        let account_id = claim("chatgpt_account_id")
            .or_else(|| old.map(|a| a.account_id.as_str()))
            .or_else(|| {
                id.iter().chain(access.iter()).find_map(|payload| {
                    nonempty(&payload["organizations"][0]["id"]).or_else(|| {
                        nonempty(&payload["https://api.openai.com/auth"]["organizations"][0]["id"])
                    })
                })
            })
            .ok_or(INVALID)?;
        // Compare the same identifier on refresh. The two claims are in
        // different namespaces and an access token may only have a subject.
        let user_id = match old {
            Some(a) if a.user_id.starts_with("sub:") => claim("sub").map(|s| format!("sub:{s}")),
            Some(_) => claim("chatgpt_user_id").map(String::from),
            None => claim("chatgpt_user_id")
                .map(String::from)
                .or_else(|| claim("sub").map(|s| format!("sub:{s}"))),
        }
        .or_else(|| old.map(|a| a.user_id.clone()))
        .ok_or(INVALID)?;
        let expires_at = seconds(&tokens["expires_in"])
            .map(|ttl| now().saturating_add(ttl))
            .or_else(|| seconds(&access.as_ref()?["exp"]))
            .unwrap_or_else(|| now() + 3600);
        Ok(Self {
            access_token: access_token.into(),
            refresh_token: refresh_token.into(),
            expires_at,
            account_id: account_id.into(),
            user_id,
            lite_models: old.map(|a| a.lite_models.clone()).unwrap_or_default(),
        })
    }

    fn reference(&self) -> String {
        let identity = json!([self.account_id, self.user_id]).to_string();
        let digest = format!("{:x}", Sha256::digest(identity));
        format!("oa-{}", &digest[..32])
    }

    fn usable(&self, rejected_token: Option<&str>) -> bool {
        self.expires_at > now() + 60 && rejected_token != Some(&self.access_token)
    }

    fn credentials(&self) -> Credentials {
        Credentials {
            access_token: self.access_token.clone(),
            account_id: self.account_id.clone(),
            lite_models: self.lite_models.clone(),
        }
    }
}

struct OAuth<'a> {
    dir: &'a Path,
    client: &'a Client,
    issuer: &'a str,
}

fn connected(account_ref: &str) -> Value {
    json!({"state":"connected","account_ref":account_ref})
}

fn disconnected() -> Value {
    json!({"state":"disconnected"})
}

impl OAuth<'_> {
    async fn token(&self, fields: &[(&str, &str)]) -> Result<Response> {
        self.client
            .post(format!("{}/oauth/token", self.issuer))
            .form(fields)
            .send()
            .await
            .map_err(|_| NETWORK)
    }

    async fn begin(&self) -> std::result::Result<Value, Failure> {
        // Reserve the single login slot in start order across plugin processes.
        // The device-code request itself must not block cancellation or refresh.
        let login_id = Uuid::new_v4().simple().to_string();
        {
            let (_guard, mut store) = Store::locked(self.dir).await?;
            store.starting = Some(login_id.clone());
            store.pending = None;
            store.save(self.dir)?;
        }
        let response = self
            .client
            .post(format!("{}/api/accounts/deviceauth/usercode", self.issuer))
            .json(&json!({"client_id":CLIENT_ID}))
            .send()
            .await
            .map_err(|_| NETWORK)?;
        if !response.status().is_success() {
            // This request only identifies the client. It cannot tell whether
            // the user has enabled device login on a particular account.
            let mut failure = crate::infer::http_error(&response);
            if response.status() == StatusCode::FORBIDDEN && region_denied(response).await {
                failure.code = UNSUPPORTED_REGION;
            }
            return Err(failure);
        }
        let data: Value = response.json().await.map_err(|_| INVALID)?;
        let grant = Grant {
            login_id,
            device_auth_id: nonempty(&data["device_auth_id"]).ok_or(INVALID)?.into(),
            user_code: nonempty(&data["user_code"])
                .or_else(|| nonempty(&data["usercode"]))
                .ok_or(INVALID)?
                .into(),
            interval: seconds(&data["interval"]).unwrap_or(5),
            expires_at: grant_expiry(&data["expires_at"]),
            exchanging: false,
        };
        let view = json!({
            "state":"pending", "login_id":grant.login_id, "user_code":grant.user_code,
            "interval_seconds":grant.interval, "verification_url":"https://auth.openai.com/codex/device"
        });
        let (_guard, mut store) = Store::locked(self.dir).await?;
        if store.starting.as_deref() != Some(&grant.login_id) {
            return Err(LOGIN_EXPIRED.into());
        }
        store.starting = None;
        store.pending = Some(grant);
        store.save(self.dir)?;
        Ok(view)
    }

    async fn poll(&self, login_id: &str) -> Result<Value> {
        // The UI schedules individual polls at the grant's interval. Never
        // hold a credential lock over the device confirmation round trip.
        let grant = Store::load(self.dir)?.grant(login_id)?.clone();
        if grant.exchanging {
            return Err(LOGIN_EXPIRED);
        }
        let response = self
            .client
            .post(format!("{}/api/accounts/deviceauth/token", self.issuer))
            .json(&json!({"device_auth_id":grant.device_auth_id,"user_code":grant.user_code}))
            .send()
            .await
            .map_err(|_| NETWORK)?;
        let status = response.status();
        let pending = || json!({"state":"pending","interval_seconds":grant.interval});
        if matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
            if status == StatusCode::FORBIDDEN && region_denied(response).await {
                return Err(UNSUPPORTED_REGION);
            }
            return Ok(pending());
        }
        if status.is_server_error() {
            return Err(NETWORK);
        }
        if !status.is_success() && status != StatusCode::BAD_REQUEST {
            return Err(EXCHANGE);
        }
        let bytes = response.bytes().await.map_err(|_| NETWORK)?;
        let data: Value = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        if [&data["status"], &data["error"]["code"], &data["error"]]
            .iter()
            .any(|v| {
                matches!(
                    v.as_str(),
                    Some("pending" | "authorization_pending" | "deviceauth_pending" | "not_found")
                )
            })
        {
            return Ok(pending());
        }
        if !status.is_success() {
            return Err(EXCHANGE);
        }
        // A lost RPC response may cause another poll. Claim the one-use
        // authorization code before sending it, without locking out cancel.
        let code = nonempty(&data["authorization_code"]).ok_or(INVALID)?;
        let verifier = nonempty(&data["code_verifier"]).ok_or(INVALID)?;
        {
            let (_guard, mut store) = Store::locked(self.dir).await?;
            if store.grant(login_id)?.exchanging {
                return Err(LOGIN_EXPIRED);
            }
            store.pending.as_mut().ok_or(LOGIN_EXPIRED)?.exchanging = true;
            store.save(self.dir)?;
        }
        let response = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT_ID),
                ("code", code),
                ("code_verifier", verifier),
                (
                    "redirect_uri",
                    "https://auth.openai.com/deviceauth/callback",
                ),
            ])
            .await
            .map_err(|_| EXCHANGE)?;
        if !response.status().is_success() {
            return Err(EXCHANGE);
        }
        let mut account = Account::from_tokens(&response.json().await.map_err(|_| INVALID)?, None)?;
        let account_ref = account.reference();
        let (_guard, mut store) = Store::locked(self.dir).await?;
        // A cancellation or newer login during exchange wins.
        store.grant(login_id)?;
        store.pending = None;
        if let Some(previous) = store.accounts.get_mut(&account_ref) {
            account.lite_models = std::mem::take(&mut previous.lite_models);
        }
        store.accounts.insert(account_ref.clone(), account);
        store.recent = Some(account_ref.clone());
        store.save(self.dir)?;
        Ok(connected(&account_ref))
    }

    async fn action(&self, params: &Value) -> std::result::Result<Value, Failure> {
        match params["action"].as_str() {
            Some("begin") => self.begin().await,
            Some("poll") => self
                .poll(nonempty(&params["login_id"]).ok_or(BAD_REQUEST)?)
                .await
                .map_err(Into::into),
            Some("cancel") => {
                let id = nonempty(&params["login_id"]).ok_or(BAD_REQUEST)?;
                let (_guard, mut store) = Store::locked(self.dir).await?;
                if store.pending.as_ref().is_some_and(|g| g.login_id == id) {
                    store.pending = None;
                    store.save(self.dir)?;
                }
                Ok(disconnected())
            }
            Some("logout") => {
                let account_ref = nonempty(&params["account_ref"]).ok_or(BAD_REQUEST)?;
                let (_guard, mut store) = Store::locked(self.dir).await?;
                store.remove(account_ref);
                store.save(self.dir)?;
                Ok(disconnected())
            }
            Some("status") => {
                let store = Store::load(self.dir)?;
                Ok(nonempty(&params["account_ref"])
                    .or(store.recent.as_deref())
                    .filter(|id| store.accounts.contains_key(*id))
                    .map(connected)
                    .unwrap_or_else(disconnected))
            }
            _ => Err(BAD_REQUEST.into()),
        }
    }

    async fn credentials(&self, account_ref: &str, rejected: Option<&str>) -> Result<Credentials> {
        if let Some(account) = Store::load(self.dir)?.accounts.get(account_ref)
            && account.usable(rejected)
        {
            return Ok(account.credentials());
        }
        let (_guard, mut store) = Store::locked(self.dir).await?;
        let old = store.accounts.get(account_ref).ok_or(EXPIRED)?;
        if old.usable(rejected) {
            return Ok(old.credentials());
        }
        let response = self
            .token(&[
                ("grant_type", "refresh_token"),
                ("client_id", CLIENT_ID),
                ("refresh_token", &old.refresh_token),
            ])
            .await?;
        if matches!(
            response.status(),
            StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED
        ) {
            store.remove(account_ref);
            store.save(self.dir)?;
            return Err(EXPIRED);
        }
        if !response.status().is_success() {
            return Err(NETWORK);
        }
        let fresh = Account::from_tokens(&response.json().await.map_err(|_| INVALID)?, Some(old))?;
        if fresh.reference() != account_ref {
            store.remove(account_ref);
            store.save(self.dir)?;
            return Err(EXPIRED);
        }
        let credentials = fresh.credentials();
        store.accounts.insert(account_ref.into(), fresh);
        store.save(self.dir)?;
        Ok(credentials)
    }
}

pub async fn save_lite_models(
    dir: &Path,
    account_ref: &str,
    models: BTreeSet<String>,
) -> Result<()> {
    let (_guard, mut store) = Store::locked(dir).await?;
    let account = store.accounts.get_mut(account_ref).ok_or(EXPIRED)?;
    if account.lite_models != models {
        account.lite_models = models;
        store.save(dir)?;
    }
    Ok(())
}

pub async fn action(
    dir: &Path,
    client: &Client,
    params: &Value,
) -> std::result::Result<Value, Failure> {
    OAuth {
        dir,
        client,
        issuer: ISSUER,
    }
    .action(params)
    .await
}

pub async fn credentials(dir: &Path, client: &Client, account_ref: &str) -> Result<Credentials> {
    OAuth {
        dir,
        client,
        issuer: ISSUER,
    }
    .credentials(account_ref, None)
    .await
}

pub async fn refresh_after_unauthorized(
    dir: &Path,
    client: &Client,
    account_ref: &str,
    access_token: &str,
) -> Result<Credentials> {
    OAuth {
        dir,
        client,
        issuer: ISSUER,
    }
    .credentials(account_ref, Some(access_token))
    .await
}

pub async fn expire_rejected(dir: &Path, account_ref: &str, token: &str) -> Result<bool> {
    let (_guard, mut store) = Store::locked(dir).await?;
    // A different process may have refreshed or signed in again since the 401.
    if let Some(account) = store.accounts.get(account_ref) {
        if account.access_token != token {
            return Ok(false);
        }
        store.remove(account_ref);
        store.save(dir)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
