//! HTTP/WS access adapter for the Core's private workspace service.
use super::*;
use axum::extract::RawQuery;
use std::{ffi::OsString, path::PathBuf};

#[path = "workbench_bridge.rs"]
mod socket;
use socket::Connection;
pub(super) use socket::Endpoint;

const SCOPE_HEADER: &str = "x-pa-workspace";
// The legacy UI and the workspace UI can coexist on different ports.
const HOST_COOKIE: &str = "pa_workbench_session";
const MAX_BROWSER_SESSIONS: usize = 32;

struct BrowserSession {
    last_seen: Mutex<Instant>,
    closed: CancellationToken,
    viewer: Arc<document_viewer::Client>,
    connection: tokio::sync::Mutex<Option<Arc<Connection>>>,
}

impl BrowserSession {
    fn alive(&self, ttl: Duration, touch: bool) -> bool {
        let mut seen = self.last_seen.lock().unwrap();
        if self.closed.is_cancelled() || seen.elapsed() >= ttl {
            return false;
        }
        if touch {
            *seen = Instant::now();
        }
        true
    }

    async fn connection(&self, host: &Host) -> Result<Arc<Connection>, RpcError> {
        let mut connected = self.connection.lock().await;
        if !self.alive(host.ttl, false) {
            return Err(offline());
        }
        if let Some(connection) = connected.as_ref()
            && !connection.stop().is_cancelled()
        {
            return Ok(connection.clone());
        }
        // A subsequent call can reconnect after Core restart. Never transparently
        // retry a dispatched request (its side effects may already have happened).
        if let Some(old) = connected.take() {
            old.done.cancelled().await;
        }
        let connection = Arc::new(host.endpoint.connect(&self.closed).await?);
        *connected = Some(connection.clone());
        Ok(connection)
    }

    async fn close(self: Arc<Self>) {
        self.closed.cancel();
        let conn = self.connection.lock().await.take();
        if let Some(conn) = conn {
            conn.done.cancelled().await;
        }
    }
}

struct Host {
    token_hash: [u8; 32],
    version: String,
    endpoint: Endpoint,
    ttl: Duration,
    max_clients: usize,
    sessions: Mutex<HashMap<String, Arc<BrowserSession>>>,
    login_lock: tokio::sync::Mutex<()>,
    login_limiter: Mutex<LoginLimiter>,
    trusted_proxies: Vec<IpAddr>,
    operations: Arc<Semaphore>,
    stop: CancellationToken,
}

impl Host {
    fn authenticated(&self, headers: &HeaderMap) -> Option<Arc<BrowserSession>> {
        let cookie = named_session_cookie(headers, HOST_COOKIE).ok()??;
        let session = self.sessions.lock().unwrap().get(&cookie)?.clone();
        session.alive(self.ttl, true).then_some(session)
    }

    async fn reap(&self) {
        let expired = {
            let mut sessions = self.sessions.lock().unwrap();
            let keys: Vec<_> = sessions
                .iter()
                .filter_map(|(key, s)| (!s.alive(self.ttl, false)).then_some(key.clone()))
                .collect();
            keys.into_iter()
                .filter_map(|key| sessions.remove(&key))
                .inspect(|session| session.closed.cancel())
                .collect::<Vec<_>>()
        };
        futures_util::future::join_all(expired.into_iter().map(BrowserSession::close)).await;
    }

    async fn shutdown(&self) {
        self.stop.cancel();
        let sessions = std::mem::take(&mut *self.sessions.lock().unwrap());
        futures_util::future::join_all(sessions.into_values().map(BrowserSession::close)).await;
    }
}

fn uuid(text: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(text).ok()?;
    (!id.is_nil() && id.to_string() == text).then_some(id)
}

fn workspace_header(headers: &HeaderMap) -> Result<Option<Uuid>, ()> {
    let mut values = headers.get_all(SCOPE_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    uuid(value.to_str().map_err(|_| ())?).map(Some).ok_or(())
}

fn rpc_reply(value: Value) -> Response {
    if value.is_null() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        Json(value).into_response()
    }
}

async fn dispatch(
    connection: Arc<Connection>,
    session: Arc<BrowserSession>,
    ttl: Duration,
    workspace: Option<Uuid>,
    request: Value,
) -> Result<Value, RpcError> {
    if workspace.is_none() {
        return forward(connection, session, ttl, workspace, request).await;
    }
    document_viewer::dispatch(
        session.viewer.clone(),
        workspace,
        session.closed.clone(),
        request,
        move |request| forward(connection.clone(), session.clone(), ttl, workspace, request),
    )
    .await
}

async fn forward(
    connection: Arc<Connection>,
    session: Arc<BrowserSession>,
    ttl: Duration,
    workspace: Option<Uuid>,
    request: Value,
) -> Result<Value, RpcError> {
    if !session.alive(ttl, false) {
        return Err(offline());
    }
    let request_id = request
        .get("id")
        .filter(|id| wire::valid_id(id))
        .cloned()
        .unwrap_or(Value::Null);
    let result = connection.request(workspace, request).await;
    if !session.alive(ttl, false) {
        return Err(offline());
    }
    match result {
        Ok(value) if value.is_null() || value.is_object() || value.is_array() => Ok(value),
        Ok(_) => {
            connection.stop().cancel();
            Err(offline())
        }
        Err(error)
            if matches!(
                error.code,
                BRIDGE_OFFLINE | BRIDGE_TIMEOUT | wire::CAPACITY_FULL | wire::BUSY
            ) =>
        {
            Err(error)
        }
        Err(error) => Ok(wire::failure(request_id, error)),
    }
}

async fn version(State(host): State<Arc<Host>>) -> Json<Value> {
    Json(json!({"version":host.version,"protocol":ProtocolVersion::default(),"workbench":true}))
}
async fn health(State(host): State<Arc<Host>>) -> Json<Value> {
    Json(
        json!({"ready":!host.stop.is_cancelled() && host.endpoint.available(),"version":host.version}),
    )
}
async fn login(
    State(host): State<Arc<Host>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // A leftover malformed cookie must not block a fresh login: ignore it and
    // replace it with the new Set-Cookie below.
    if let Some(error) = check_origin(&headers) {
        return error;
    }
    let source = login_source(remote.ip(), &headers, &host.trusted_proxies);
    if let Some(retry_after) = host
        .login_limiter
        .lock()
        .unwrap()
        .begin(source, Instant::now())
    {
        return rate_limited(retry_after);
    }
    if let Err(error) = validate_login(&body, &host.token_hash) {
        return error;
    }
    host.login_limiter.lock().unwrap().success(source);
    let secure = browser_https(&headers);
    let _login = host.login_lock.lock().await;
    host.reap().await;
    if host.stop.is_cancelled() {
        return bridge_error(offline());
    }
    if let Ok(Some(cookie)) = named_session_cookie(&headers, HOST_COOKIE)
        && host.authenticated(&headers).is_some()
    {
        return named_login_cookie(HOST_COOKIE, &cookie, secure);
    }
    if host.sessions.lock().unwrap().len() >= host.max_clients {
        return bridge_error(RpcError::new(wire::CAPACITY_FULL, "client capacity full"));
    }
    let cookie = Uuid::new_v4().to_string();
    let closed = host.stop.child_token();
    let connection = match host.endpoint.connect(&closed).await {
        Ok(connection) => Arc::new(connection),
        Err(error) => return bridge_error(error),
    };
    let session = Arc::new(BrowserSession {
        last_seen: Mutex::new(Instant::now()),
        closed,
        viewer: Arc::default(),
        connection: tokio::sync::Mutex::new(Some(connection)),
    });
    let mut sessions = host.sessions.lock().unwrap();
    if host.stop.is_cancelled() {
        session.closed.cancel();
        return bridge_error(offline());
    }
    sessions.insert(cookie.clone(), session);
    named_login_cookie(HOST_COOKIE, &cookie, secure)
}
async fn logout(State(host): State<Arc<Host>>, headers: HeaderMap) -> Response {
    if let Some(error) = check_origin(&headers) {
        return error;
    }
    // Signing out never depends on a well-formed cookie: the HttpOnly value may
    // be malformed or already released, and the page still needs the clear
    // header to escape a login deadlock (WEBUI-003).
    let session = named_session_cookie(&headers, HOST_COOKIE)
        .ok()
        .flatten()
        .and_then(|cookie| host.sessions.lock().unwrap().remove(&cookie));
    if let Some(session) = session {
        session.close().await;
    }
    named_logout_cookie(StatusCode::NO_CONTENT, HOST_COOKIE, browser_https(&headers))
}
async fn rpc(State(host): State<Arc<Host>>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(error) = check_origin(&headers) {
        return error;
    }
    let Some(session) = host.authenticated(&headers) else {
        return http_error(StatusCode::UNAUTHORIZED, "authentication required");
    };
    let scope = match workspace_header(&headers) {
        Ok(scope) => scope,
        Err(()) => return http_error(StatusCode::BAD_REQUEST, "invalid workspace scope"),
    };
    let request = match parse_business_request(&body) {
        Ok(request) => request,
        Err(error) => return rpc_reply(error),
    };
    // Retain the browser HTTP distinction for a missing scope. The Core still
    // owns method validation/allowlisting and validates every dispatched frame.
    let is_venv = crate::venv::is_venv_method(&request);
    if scope.is_none()
        && ((is_venv && crate::venv::requires_workspace_scope(&request))
            || (!is_venv
                && request
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.starts_with("workbench."))))
    {
        return http_error(StatusCode::BAD_REQUEST, "workspace scope required");
    }
    let Ok(_permit) = host.operations.clone().try_acquire_owned() else {
        return bridge_error(RpcError::new(wire::BUSY, "workbench adapter busy"));
    };
    if is_venv && !crate::venv::requires_workspace_scope(&request) {
        let reply = crate::venv::handle(request, scope.is_some(), |_| async {
            Err(RpcError::invalid_params("workspace scope required"))
        })
        .await;
        return rpc_reply(reply);
    }
    let connection = match session.connection(&host).await {
        Ok(connection) => connection,
        Err(error) => return bridge_error(error),
    };
    if is_venv {
        let ttl = host.ttl;
        let reply = crate::venv::handle(request, scope.is_some(), move |req| {
            forward(connection.clone(), session.clone(), ttl, scope, req)
        })
        .await;
        return rpc_reply(reply);
    }
    match dispatch(connection, session, host.ttl, scope, request).await {
        Ok(value) => rpc_reply(value),
        Err(error) => bridge_error(error),
    }
}
async fn ws(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    upgrade: WebSocketUpgrade,
) -> Response {
    if let Some(error) = check_origin(&headers) {
        return error;
    }
    let Some(session) = host.authenticated(&headers) else {
        return http_error(StatusCode::UNAUTHORIZED, "authentication required");
    };
    let Some(id) = query
        .as_deref()
        .and_then(|query| query.strip_prefix("workspace_id="))
        .and_then(uuid)
    else {
        return http_error(StatusCode::BAD_REQUEST, "valid workspace scope required");
    };
    let Ok(_permit) = host.operations.clone().try_acquire_owned() else {
        return bridge_error(offline());
    };
    let connection = match session.connection(&host).await {
        Ok(connection) => connection,
        Err(error) => return bridge_error(error),
    };
    let mut events = match connection.subscribe(id).await {
        Ok(events) => events,
        Err(error) => return bridge_error(error),
    };
    let ttl = host.ttl;
    upgrade
        .max_message_size(wire::MAX_FRAME_BYTES)
        .max_frame_size(wire::MAX_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let context = SocketContext {
                stop: connection.stop().clone(),
                closed: session.closed.clone(),
                ttl,
                touch: || session.alive(ttl, true),
                dispatch: |request| {
                    dispatch(connection.clone(), session.clone(), ttl, Some(id), request)
                },
            };
            websocket_scoped(socket, events.receiver(), context).await;
        })
}

pub(super) fn checked_endpoint(path: PathBuf) -> anyhow::Result<Endpoint> {
    startup_stage(
        Endpoint::new(path),
        "Core workspace socket is unavailable or not private",
    )
}

// Startup dependencies are distinct values assembled once per caller; bundling
// them into a one-use struct would not make the signature clearer.
#[allow(clippy::too_many_arguments)]
pub(super) async fn serve(
    assets: &'static [StaticAsset],
    listener: TcpListener,
    endpoint: Endpoint,
    core_version: String,
    token_hash: [u8; 32],
    config: IngressConfig,
    max_clients: usize,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    let host = Arc::new(Host {
        token_hash,
        endpoint,
        version: core_version,
        ttl: Duration::from_secs(config.idle_timeout_seconds),
        max_clients: max_clients.min(MAX_BROWSER_SESSIONS),
        sessions: Mutex::new(HashMap::new()),
        login_lock: tokio::sync::Mutex::new(()),
        login_limiter: Mutex::new(LoginLimiter::standard()),
        trusted_proxies: config.trusted_proxies,
        operations: Arc::new(Semaphore::new(64)),
        stop: stop.clone(),
    });
    let router = public_router(
        Router::new()
            .route("/version", get(version))
            .route("/healthz", get(health))
            .route("/api/login", post(login))
            .route("/api/logout", post(logout))
            .route("/rpc", post(rpc))
            .route("/ws", get(ws)),
        assets,
    )
    .with_state(host.clone());
    let reap_host = host.clone();
    let reaper = tokio::spawn(async move {
        let period = (reap_host.ttl / 2)
            .min(Duration::from_secs(30))
            .max(Duration::from_millis(100));
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {biased; _=reap_host.stop.cancelled()=>break,_=interval.tick()=>{}}
            reap_host.reap().await;
        }
    });
    let mut server = tokio::spawn(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(stop.clone().cancelled_owned())
        .into_future(),
    );
    let completed = tokio::select! { _=stop.cancelled()=>false,_=&mut server=>true };
    host.shutdown().await;
    if !completed
        && tokio::time::timeout(Duration::from_secs(2), &mut server)
            .await
            .is_err()
    {
        server.abort();
        let _ = server.await;
    }
    finish_task(reaper).await;
    Ok(())
}

fn startup_stage<T, E>(result: Result<T, E>, message: &'static str) -> anyhow::Result<T> {
    // Do not emit operator-supplied paths, environment values or OS diagnostics.
    result.map_err(|_| {
        eprintln!("webui: workbench startup rejected: {message}");
        anyhow::anyhow!("workbench startup rejected: {message}")
    })
}

pub(super) async fn run(
    assets: &'static [StaticAsset],
    mut args: impl Iterator<Item = OsString>,
) -> anyhow::Result<()> {
    let invalid = || {
        anyhow::anyhow!(
            "expected --workbench-connect PATH --port N [--bind IP] [--token-env NAME] [--trusted-proxy IP]..."
        )
    };
    let endpoint = checked_endpoint(PathBuf::from(args.next().ok_or_else(invalid)?))?;
    let (mut port, mut bind, mut token_env) = (None, None, None);
    let mut trusted_proxies = Vec::new();
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .ok_or_else(invalid)?;
        match flag.to_str() {
            Some("--port") if port.is_none() => {
                port = Some(value.parse::<u16>().map_err(|_| invalid())?)
            }
            Some("--bind") if bind.is_none() => {
                bind = Some(
                    value
                        .parse::<std::net::IpAddr>()
                        .map_err(|_| invalid())?
                        .to_string(),
                )
            }
            Some("--token-env") if token_env.is_none() => token_env = Some(value),
            Some("--trusted-proxy") => trusted_proxies.push(value),
            _ => return Err(invalid()),
        }
    }
    let defaults = IngressConfig::default();
    let config = startup_stage(
        IngressConfig::parse(json!({
            "bind":bind.unwrap_or(defaults.bind),"port":port.ok_or_else(invalid)?,
            "token_env":token_env.unwrap_or(defaults.token_env),
            "trusted_proxies":trusted_proxies,
        })),
        "invalid arguments",
    )?;
    let token_hash = startup_stage(
        std::env::var(&config.token_env)
            .ok()
            .and_then(|s| token_digest(&s))
            .ok_or(()),
        "HTTP token unavailable or below the minimum strength (32 printable ASCII characters)",
    )?;
    let listener = startup_stage(
        TcpListener::bind((config.bind.as_str(), config.port)).await,
        "HTTP listener could not bind",
    )?;
    let actual = listener.local_addr()?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let stop = CancellationToken::new();
    let stop_signal = stop.clone();
    let signal = tokio::spawn(async move {
        tokio::select! { _=term.recv()=>{},_=tokio::signal::ctrl_c()=>{},_=stop_signal.cancelled()=>{} }
        stop_signal.cancel();
    });
    eprintln!("endpoint=http://{actual}");
    let result = serve(
        assets,
        listener,
        endpoint,
        env!("CARGO_PKG_VERSION").into(),
        token_hash,
        config,
        MAX_BROWSER_SESSIONS,
        stop.clone(),
    )
    .await;
    stop.cancel();
    finish_task(signal).await;
    result
}
