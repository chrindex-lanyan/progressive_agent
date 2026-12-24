//! Exercise the compiled plugin with no Core crate, Python or working-tree assets.
use flate2::read::GzDecoder;
use pa_webui::assets;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{io::Read, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout},
    task::JoinHandle,
};

const CLIENT_A: &str = "10000000-0000-4000-8000-000000000001";
const CLIENT_B: &str = "10000000-0000-4000-8000-000000000002";
const COOKIE: &str = "pa_session=invalid";
const TOKEN: &str = "fixture-token-0123456789abcdef0123456789abcdef";

type Output = Lines<BufReader<ChildStdout>>;

async fn next_frame(output: &mut Output) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(5), output.next_line())
        .await
        .expect("managed frame must arrive")
        .expect("managed output must stay readable")
        .expect("managed output must not close");
    serde_json::from_str(&line).unwrap()
}
async fn reply(input: &mut ChildStdin, frame: &Value, result: Value) {
    let response = json!({"jsonrpc":"2.0","id":frame["id"].clone(),"result":result});
    input
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
}
fn header(response: &reqwest::Response, name: &str) -> String {
    response.headers()[name].to_str().unwrap().to_owned()
}
fn login_request(
    client: &reqwest::Client,
    endpoint: &str,
    origin: &str,
    cookie: Option<&str>,
) -> JoinHandle<reqwest::Response> {
    let client = client.clone();
    let url = format!("{endpoint}/api/login");
    let origin = origin.to_owned();
    let cookie = cookie.map(str::to_owned);
    tokio::spawn(async move {
        let mut request = client
            .post(url)
            .header("Origin", origin)
            .json(&json!({"token":TOKEN}));
        if let Some(cookie) = cookie {
            request = request.header("Cookie", cookie);
        }
        request.send().await.unwrap()
    })
}
fn dispatch_request(
    client: &reqwest::Client,
    endpoint: &str,
    origin: &str,
    cookie: &str,
) -> JoinHandle<reqwest::Response> {
    let client = client.clone();
    let url = format!("{endpoint}/rpc");
    let origin = origin.to_owned();
    let cookie = cookie.to_owned();
    tokio::spawn(async move {
        client
            .post(url)
            .header("Origin", origin)
            .header("Cookie", cookie)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"system.info","params":{}}))
            .send()
            .await
            .unwrap()
    })
}
fn logout_request(
    client: &reqwest::Client,
    endpoint: &str,
    origin: &str,
    cookie: &str,
) -> JoinHandle<reqwest::Response> {
    let client = client.clone();
    let url = format!("{endpoint}/api/logout");
    let origin = origin.to_owned();
    let cookie = cookie.to_owned();
    tokio::spawn(async move {
        client
            .post(url)
            .header("Origin", origin)
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap()
    })
}
async fn complete(handle: JoinHandle<reqwest::Response>) -> reqwest::Response {
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("HTTP response must arrive")
        .expect("HTTP request task must succeed")
}

// Opt-in receipts for offline measurement; the client never decompresses.
async fn measured_body(request: reqwest::RequestBuilder, encoding: &str) -> Value {
    let response = request
        .header("Accept-Encoding", encoding)
        .send()
        .await
        .unwrap();
    let field = |name: &str| response.headers().get(name).map(|v| v.to_str().unwrap());
    let mut observation = json!({"status":response.status().as_u16(), "content_type":field("content-type"),
        "encoding":field("content-encoding"), "cache_control":field("cache-control"), "etag":field("etag")});
    if encoding == "gzip" {
        observation["vary"] = json!(field("vary"));
        observation["content_length"] =
            json!(field("content-length").map(|len| len.parse::<usize>().unwrap()));
    }
    let bytes = response.bytes().await.unwrap();
    observation["bytes"] = json!(bytes.len());
    observation["sha256"] = json!(format!("{:x}", Sha256::digest(&bytes)));
    if observation["encoding"] == "gzip" {
        let mut decoded = Vec::new();
        GzDecoder::new(bytes.as_ref())
            .read_to_end(&mut decoded)
            .unwrap();
        observation["decoded_sha256"] = json!(format!("{:x}", Sha256::digest(&decoded)));
    }
    observation
}

async fn record_asset_body_passes(client: &reqwest::Client, endpoint: &str) {
    for (encoding, marker) in [
        ("identity", "WEBUI004_HTTP_V1"),
        ("gzip", "WEBUI004_HTTP_GZIP_V1"),
    ] {
        // Complete each cold pass before using its validators on the warm pass.
        let mut cold_pass = Vec::new();
        for asset in assets::ASSETS {
            let cold =
                measured_body(client.get(format!("{endpoint}{}", asset.path)), encoding).await;
            assert_eq!(cold["status"], 200, "{encoding} {}", asset.path);
            let body_hash = if encoding == "gzip" {
                assert_eq!(cold["encoding"], "gzip", "{}", asset.path);
                assert_eq!(cold["content_length"], cold["bytes"], "{}", asset.path);
                assert_eq!(cold["vary"], "Accept-Encoding", "{}", asset.path);
                &cold["decoded_sha256"]
            } else {
                assert!(cold["encoding"].is_null(), "{}", asset.path);
                &cold["sha256"]
            };
            assert_eq!(
                *body_hash,
                format!("{:x}", Sha256::digest(asset.body.as_bytes())),
                "{encoding} {}",
                asset.path
            );
            cold_pass.push((asset.path, cold));
        }
        let mut receipts = Vec::new();
        for (route, cold) in cold_pass {
            let mut request = client.get(format!("{endpoint}{route}"));
            let validator = cold["etag"].as_str();
            if let Some(etag) = validator {
                request = request.header("If-None-Match", etag);
            }
            let hot = measured_body(request, encoding).await;
            if route == "/" {
                assert!(validator.is_none());
                assert_eq!(hot, cold, "the no-store shell must be fetched again");
            } else {
                assert!(validator.is_some());
                assert_eq!(hot["status"], 304, "{route}");
                assert_eq!(hot["bytes"], 0, "{route}");
                assert_eq!(hot["etag"], cold["etag"], "{route}");
                if encoding == "gzip" {
                    assert_eq!(hot["vary"], cold["vary"], "{route}");
                }
            }
            receipts.push(json!({"route":route,"cold":cold,"if_none_match":validator,"hot":hot}));
        }
        println!("{marker}={}", json!(receipts));
    }
}

#[tokio::test]
async fn embedded_assets_headers_and_auth_recovery_work_in_a_foreign_directory() {
    let root = tempfile::tempdir().unwrap();
    let sentinel = "private-state-sentinel-do-not-serve";
    std::fs::write(root.path().join("state.sqlite"), sentinel).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_webui"));
    command
        .current_dir(root.path())
        .env_clear()
        .env("PA_DEBUG_UI_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
        if let Some(val) = std::env::var_os(key) {
            command.env(key, val);
        }
    }
    let mut child = command.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let init = json!({"jsonrpc":"2.0", "id":1, "method":"plugin.initialize", "params":{
        "plugin_instance":"00000000-0000-4000-8000-000000000001",
        "max_clients":2, "core_version":"host-version-fixture",
        "config":{"port":0,"trusted_proxies":["127.0.0.1"]}
    }});
    input
        .write_all(format!("{init}\n").as_bytes())
        .await
        .unwrap();
    let ready = next_frame(&mut output).await;
    let endpoint = ready["result"]["endpoint"].as_str().unwrap().to_owned();
    let origin = endpoint.clone();
    let client = reqwest::Client::builder()
        .no_proxy()
        .no_gzip()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    if std::env::var_os("PA_MEASURE_WEBUI_ASSETS").is_some() {
        record_asset_body_passes(&client, &endpoint).await;
    }
    let mut asset_csp = None;
    for asset in assets::ASSETS {
        let response = client
            .get(format!("{endpoint}{}", asset.path))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{}", asset.path);
        assert_eq!(response.headers()["content-type"], asset.content_type);
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        // WDA-001/WEBUI-B-02: compiled assets are revalidated (no-cache) while
        // the HTML shell keeps no-store.
        let cache_control = if asset.path == "/" {
            "no-store"
        } else {
            "no-cache"
        };
        assert_eq!(
            response.headers()["cache-control"],
            cache_control,
            "{}",
            asset.path
        );
        let etag = response
            .headers()
            .get("etag")
            .map(|value| value.to_str().unwrap().to_owned());
        assert_eq!(
            etag.is_some(),
            asset.path != "/",
            "{} must {} carry an ETag",
            asset.path,
            if asset.path == "/" { "not" } else { "" }
        );
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        assert_eq!(
            header(&response, "x-frame-options"),
            "DENY",
            "{}",
            asset.path
        );
        assert_eq!(
            response.headers()["cross-origin-opener-policy"],
            "same-origin",
            "{}",
            asset.path
        );
        let csp = header(&response, "content-security-policy");
        asset_csp.get_or_insert_with(|| csp.clone());
        for expected in [
            "default-src 'none'",
            "script-src 'self'",
            "style-src 'self'",
            "connect-src 'self'",
            "worker-src 'self'",
            "frame-ancestors 'none'",
            "base-uri 'none'",
            "form-action 'self'",
        ] {
            assert!(
                csp.contains(expected),
                "{} misses {expected}: {csp}",
                asset.path
            );
        }
        assert_eq!(response.text().await.unwrap(), asset.body);
        if let Some(etag) = etag {
            for (label, validator, expected) in [
                ("strong", etag.clone(), 304u16),
                ("weak", format!("W/{etag}"), 304),
                ("stale", "\"stale-validator\"".to_owned(), 200),
            ] {
                let conditional = client
                    .get(format!("{endpoint}{}", asset.path))
                    .header("If-None-Match", validator)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    conditional.status().as_u16(),
                    expected,
                    "{} {label} validator",
                    asset.path
                );
                assert_eq!(
                    header(&conditional, "etag"),
                    etag,
                    "{} {label} must echo the validator",
                    asset.path
                );
                assert_eq!(
                    conditional.headers()["cache-control"],
                    "no-cache",
                    "{} {label}",
                    asset.path
                );
                assert_eq!(
                    conditional.headers()["x-frame-options"],
                    "DENY",
                    "{} {label} keeps the security headers",
                    asset.path
                );
                assert!(
                    header(&conditional, "content-security-policy")
                        .contains("frame-ancestors 'none'"),
                    "{} {label} keeps the CSP",
                    asset.path
                );
                if expected == 304 {
                    assert_eq!(
                        conditional.bytes().await.unwrap().len(),
                        0,
                        "{} {label} 304 has no body",
                        asset.path
                    );
                } else {
                    assert_eq!(
                        conditional.text().await.unwrap(),
                        asset.body,
                        "{} {label} stale validator revalidates the full body",
                        asset.path
                    );
                }
            }
        }
    }
    let cmap_ok = client
        .get(format!(
            "{endpoint}/static/vendor/pdfjs/cmaps/Adobe-GB1-UCS2.bcmap"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cmap_ok.status(), 200);
    assert_eq!(
        cmap_ok.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(cmap_ok.headers()["cache-control"], "no-cache");
    assert!(cmap_ok.headers().get("etag").is_some());
    assert!(
        header(&cmap_ok, "content-security-policy").contains("worker-src 'self'"),
        "CMap asset must keep CSP"
    );
    assert!(!cmap_ok.bytes().await.unwrap().is_empty());
    let cmap_missing = client
        .get(format!(
            "{endpoint}/static/vendor/pdfjs/cmaps/nonexistent.bcmap"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cmap_missing.status(), 404);
    let font_ok = client
        .get(format!("{endpoint}/static/fonts/NotoSansMono-Regular.ttf"))
        .send()
        .await
        .unwrap();
    assert_eq!(font_ok.status(), 200);
    assert_eq!(font_ok.headers()["content-type"], "font/ttf");
    assert_eq!(font_ok.headers()["cache-control"], "public, max-age=604800");
    assert!(font_ok.headers().get("etag").is_some());
    assert!(
        header(&font_ok, "content-security-policy").contains("font-src 'self'"),
        "font asset must keep font-src 'self' CSP"
    );
    assert_eq!(&font_ok.bytes().await.unwrap()[..4], b"\x00\x01\x00\x00");
    let font_missing = client
        .get(format!("{endpoint}/static/fonts/nonexistent.ttf"))
        .send()
        .await
        .unwrap();
    assert_eq!(font_missing.status(), 404);
    let version_response = client
        .get(format!("{endpoint}/version"))
        .header("Accept-Encoding", "gzip, identity;q=0")
        .header("If-None-Match", "*")
        .send()
        .await
        .unwrap();
    assert_eq!(version_response.status(), 200);
    assert_eq!(
        version_response.headers()["x-content-type-options"],
        "nosniff"
    );
    assert_eq!(version_response.headers()["x-frame-options"], "DENY");
    assert_eq!(
        version_response.headers()["cache-control"],
        "no-store",
        "API responses keep the no-store semantics"
    );
    assert!(
        !version_response.headers().contains_key("etag"),
        "API responses never gain a static-asset validator"
    );
    assert!(!version_response.headers().contains_key("content-encoding"));
    assert!(!version_response.headers().contains_key("vary"));
    assert_eq!(
        header(&version_response, "content-security-policy"),
        asset_csp.unwrap()
    );
    let version: Value = version_response.json().await.unwrap();
    assert_eq!(version["version"], "host-version-fixture");
    for path in [
        "/state.sqlite",
        "/static/state.sqlite",
        "/static/%2e%2e/state.sqlite",
        "/static/missing.mjs",
        "/static/views/workspace-settings.mjs",
    ] {
        let response = client
            .get(format!("{endpoint}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{path}");
        assert_eq!(
            response.headers()["cache-control"],
            "no-store",
            "unknown paths keep the defensive no-store"
        );
        assert!(!response.text().await.unwrap().contains(sentinel));
    }
    let login = format!("{endpoint}/api/login");
    let response = client
        .post(&login)
        .json(&json!({"token":"wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let response = client
        .post(&login)
        .header("Origin", "http://evil.invalid")
        .json(&json!({"token":TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    // WEBUI-003: the session cookie is HttpOnly, so a malformed leftover value
    // cannot be removed by the page. It must degrade to "not signed in" instead
    // of blocking login and logout forever.
    let response = client
        .post(format!("{endpoint}/rpc"))
        .header("Cookie", COOKIE)
        .header("Origin", &origin)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"system.info","params":{}}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        401,
        "a malformed cookie is unauthenticated, not a header error"
    );
    let response = client
        .post(format!("{endpoint}/api/logout"))
        .header("Cookie", COOKIE)
        .header("Origin", &origin)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204, "logout always clears the cookie");
    let clear = header(&response, "set-cookie");
    assert!(clear.starts_with("pa_session=;"), "{clear}");
    assert!(clear.contains("Max-Age=0"), "{clear}");
    assert!(
        !clear.contains("Secure"),
        "loopback HTTP must keep the clearing cookie usable: {clear}"
    );
    // A valid token now signs in despite the malformed leftover cookie, and the
    // response replaces it with a fresh identifier.
    let request = login_request(&client, &endpoint, &origin, Some(COOKIE));
    let open = next_frame(&mut output).await;
    assert_eq!(open["method"], "client.open");
    reply(&mut input, &open, json!({"client_ref": CLIENT_A})).await;
    let response = complete(request).await;
    assert_eq!(response.status(), 200);
    let cookie = header(&response, "set-cookie");
    let session = cookie.split(';').next().unwrap().to_owned();
    assert!(session.starts_with("pa_session="), "{cookie}");
    assert_eq!(session.len(), "pa_session=".len() + 36, "{cookie}");
    assert_ne!(session, COOKIE);
    assert!(
        cookie.contains("HttpOnly; SameSite=Strict; Path=/"),
        "{cookie}"
    );
    assert!(
        !cookie.contains("Secure"),
        "loopback HTTP must not mark the cookie Secure: {cookie}"
    );
    // The replaced cookie authenticates with the registered client reference.
    let request = dispatch_request(&client, &endpoint, &origin, &session);
    let dispatch = next_frame(&mut output).await;
    assert_eq!(dispatch["method"], "rpc.dispatch");
    assert_eq!(dispatch["params"]["client_ref"], CLIENT_A);
    reply(
        &mut input,
        &dispatch,
        json!({"response":{"jsonrpc":"2.0","id":1,"result":{"fixture":true}}}),
    )
    .await;
    let response = complete(request).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["result"]["fixture"],
        true
    );
    // Logout releases the client and clears the browser cookie.
    let request = logout_request(&client, &endpoint, &origin, &session);
    let close = next_frame(&mut output).await;
    assert_eq!(close["method"], "client.close");
    assert_eq!(close["params"]["client_ref"], CLIENT_A);
    reply(&mut input, &close, json!({"released":true})).await;
    let response = complete(request).await;
    assert_eq!(response.status(), 204);
    let clear = header(&response, "set-cookie");
    assert!(clear.starts_with("pa_session=;"), "{clear}");
    assert!(clear.contains("Max-Age=0"), "{clear}");
    // The released cookie no longer authenticates.
    let response = client
        .post(format!("{endpoint}/rpc"))
        .header("Cookie", &session)
        .header("Origin", &origin)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"system.info","params":{}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    // A page actually served over HTTPS gets a Secure cookie, so the same host
    // cannot replay it onto a plain-HTTP port. The default loopback case above
    // must stay non-Secure or the browser would never send it back.
    let https_origin = origin.replacen("http://", "https://", 1);
    let request = login_request(&client, &endpoint, &https_origin, None);
    let open = next_frame(&mut output).await;
    assert_eq!(open["method"], "client.open");
    reply(&mut input, &open, json!({"client_ref": CLIENT_B})).await;
    let response = complete(request).await;
    assert_eq!(response.status(), 200);
    let cookie = header(&response, "set-cookie");
    assert!(
        cookie.contains("; Secure"),
        "an HTTPS page must get a Secure cookie: {cookie}"
    );
    let secure_session = cookie.split(';').next().unwrap().to_owned();
    let request = logout_request(&client, &endpoint, &https_origin, &secure_session);
    let close = next_frame(&mut output).await;
    assert_eq!(close["method"], "client.close");
    assert_eq!(close["params"]["client_ref"], CLIENT_B);
    reply(&mut input, &close, json!({"released":true})).await;
    let response = complete(request).await;
    assert_eq!(response.status(), 204);
    let clear = header(&response, "set-cookie");
    assert!(clear.contains("Max-Age=0"), "{clear}");
    assert!(
        clear.contains("; Secure"),
        "the clearing header mirrors the Secure attribute: {clear}"
    );
    // A configured proxy can carry independent login budgets over one peer.
    let forwarded_attempt = |source: &str, token: &str| {
        client
            .post(&login)
            .header("Origin", &origin)
            .header("X-Forwarded-For", source)
            .json(&json!({"token":token}))
    };
    let first = "192.0.2.20";
    let second = "192.0.2.21";
    for _ in 0..5 {
        let response = forwarded_attempt(first, "wrong").send().await.unwrap();
        assert_eq!(response.status(), 401);
    }
    let response = forwarded_attempt(first, "wrong-again")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert!(
        response.headers().contains_key("retry-after"),
        "a throttled login carries Retry-After"
    );
    let throttled = response.text().await.unwrap();
    assert!(
        !throttled.contains(TOKEN) && !throttled.contains("wrong-again"),
        "a throttled login must not echo the submitted value: {throttled}"
    );
    let response = forwarded_attempt(second, "wrong").send().await.unwrap();
    assert_eq!(response.status(), 401, "the second source is not throttled");
    let request = forwarded_attempt(second, TOKEN);
    let request = tokio::spawn(async move { request.send().await.unwrap() });
    let open = next_frame(&mut output).await;
    assert_eq!(open["method"], "client.open");
    reply(&mut input, &open, json!({"client_ref": CLIENT_B})).await;
    let response = complete(request).await;
    assert_eq!(response.status(), 200);
    let cookie = header(&response, "set-cookie");
    let session = cookie.split(';').next().unwrap();
    assert!(session.starts_with("pa_session="));

    let response = forwarded_attempt(first, TOKEN).send().await.unwrap();
    assert_eq!(
        response.status(),
        429,
        "a successful login by another source must not clear the first lock"
    );
    for _ in 0..5 {
        let response = forwarded_attempt(second, "wrong").send().await.unwrap();
        assert_eq!(response.status(), 401, "success reset this source's budget");
    }
    let request = logout_request(&client, &endpoint, &origin, session);
    let close = next_frame(&mut output).await;
    assert_eq!(close["method"], "client.close");
    assert_eq!(close["params"]["client_ref"], CLIENT_B);
    reply(&mut input, &close, json!({"released":true})).await;
    assert_eq!(complete(request).await.status(), 204);

    // Only the explicit logins reached client.open: no unauthenticated request
    // may allocate a core client.
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"plugin.shutdown\",\"params\":{}}\n")
        .await
        .unwrap();
    let reply = next_frame(&mut output).await;
    assert_eq!(reply["id"], 2);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("state.sqlite")).unwrap(),
        sentinel
    );
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}
