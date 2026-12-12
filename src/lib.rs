//! A small Axum service that forwards GET and POST requests to Xano endpoints,
//! and to SAP S/4HANA and Microsoft Dataverse (Dynamics 365) OData services.
//!
//! `GET|POST /xano/{group}/{*path}` is sent to `{XANO_BASE_URL}/api:{group}/{path}`
//! with the same query string, body, and `Authorization` header, and Xano's
//! status, content type, and body come back unchanged. Only the endpoints listed
//! in `XANO_ROUTES` (method plus path) are reachable, so the service is not an
//! open proxy: an endpoint that Xano leaves public is still closed here unless
//! it is listed.
//!
//! `/sap/{*path}` is sent to `{SAP_BASE_URL}/{path}` and `/dataverse/{*path}` to
//! `{DATAVERSE_URL}/api/data/v9.2/{path}`, limited to `SAP_ROUTES` and
//! `DATAVERSE_ROUTES`. These requests are signed with the service's own SAP and
//! Entra ID credentials, so callers must send `x-proxy-key: {PROXY_KEY}`.
//! Browsers can't (CORS doesn't allow that header); servers such as Xano can.
//!
//! Anonymous GET responses can be cached for `XANO_CACHE_SECONDS`.

// Handlers return a ready error `Response` as `Err`; it is built once per failed request.
#![allow(clippy::result_large_err)]

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, RawQuery, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use tokio::sync::{Mutex, RwLock};
use tower_http::{cors::CorsLayer, trace::TraceLayer};

const IDEMPOTENCY_KEY: HeaderName = HeaderName::from_static("idempotency-key");
const PROXY_KEY: HeaderName = HeaderName::from_static("x-proxy-key");
const ODATA_ENTITY_ID: HeaderName = HeaderName::from_static("odata-entityid");
/// Request headers passed on to Xano. Everything else (cookies, host, ...) is dropped.
const FORWARDED_HEADERS: [HeaderName; 5] =
    [header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT, header::ACCEPT_LANGUAGE, IDEMPOTENCY_KEY];
/// Request headers passed on to SAP and Dataverse. Not `Authorization`: the
/// service signs these requests itself.
const ERP_HEADERS: [HeaderName; 7] = [
    header::CONTENT_TYPE,
    header::ACCEPT,
    header::ACCEPT_LANGUAGE,
    header::IF_MATCH,
    header::IF_NONE_MATCH,
    IDEMPOTENCY_KEY,
    HeaderName::from_static("prefer"),
];
/// Response headers passed back. Dataverse answers a create with 204 and the
/// new record's URL in `OData-EntityId`; updates need the `ETag`; a throttled
/// call (429) says when to retry in `Retry-After`.
const RETURNED_HEADERS: [HeaderName; 5] =
    [header::CONTENT_TYPE, header::ETAG, header::LOCATION, header::RETRY_AFTER, ODATA_ENTITY_ID];
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 500;
const DATAVERSE_API: &str = "api/data/v9.2";

/// One allowed endpoint: `POST web/contact`, or `GET web/news/*`
/// for everything under a path. A Xano host in front
/// (`POST your-instance.xano.io/crm/contact`) sends that endpoint to
/// another instance instead of `XANO_BASE_URL`.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub method: Method,
    /// Instance origin for this endpoint; None means `XANO_BASE_URL`.
    pub base_url: Option<String>,
    /// Xano API group; empty for SAP and Dataverse routes.
    pub group: String,
    pub path: String,
    pub prefix: bool,
}

impl Route {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let bad = || format!("XANO_ROUTES entry {spec:?} must look like \"GET group/path\" or \"POST group/path\"");
        let (method, target) = spec.trim().split_once(char::is_whitespace).ok_or_else(bad)?;
        let method = match method.to_ascii_uppercase().as_str() {
            "GET" => Method::GET,
            "POST" => Method::POST,
            _ => return Err(bad()),
        };
        let target = target.trim().trim_start_matches("https://").trim_start_matches('/');
        let (base_url, target) = match target.split_once('/') {
            Some((host, rest)) if host.contains('.') => (Some(format!("https://{host}")), rest),
            _ => (None, target),
        };
        let target = target.trim_start_matches("api:");
        let (group, path) = target.split_once('/').ok_or_else(bad)?;
        let (path, prefix) = match path.strip_suffix("/*") {
            Some(p) => (p, true),
            None => (path, false),
        };
        if group.is_empty() || path.is_empty() || path.split('/').any(|s| s == "..") {
            return Err(bad());
        }
        Ok(Self { method, base_url, group: group.into(), path: path.trim_end_matches('/').into(), prefix })
    }

    /// An OData route for `SAP_ROUTES` or `DATAVERSE_ROUTES`: `GET accounts`,
    /// `POST API_SALES_ORDER_SRV/A_SalesOrder`, or `GET accounts/*`, which also
    /// covers keyed reads such as `accounts(…)`. PATCH is allowed for updates
    /// and Dataverse upserts by alternate key.
    pub fn parse_odata(spec: &str, var: &str) -> Result<Self, String> {
        let bad = || format!("{var} entry {spec:?} must look like \"GET EntitySet\" or \"POST Service/EntitySet\"");
        let (method, path) = spec.trim().split_once(char::is_whitespace).ok_or_else(bad)?;
        let method = match method.to_ascii_uppercase().as_str() {
            "GET" => Method::GET,
            "POST" => Method::POST,
            "PATCH" => Method::PATCH,
            _ => return Err(bad()),
        };
        let path = path.trim().trim_matches('/');
        let (path, prefix) = match path.strip_suffix("/*") {
            Some(p) => (p, true),
            None => (path, false),
        };
        if path.is_empty() || path.contains(':') || path.split('/').any(|s| s.is_empty() || s == "..") {
            return Err(bad());
        }
        Ok(Self { method, base_url: None, group: String::new(), path: path.into(), prefix })
    }

    fn allows(&self, method: &Method, group: &str, path: &str) -> bool {
        let path = path.trim_end_matches('/');
        // OData addresses a record as `Set(key)`, so `Set/*` also covers `Set(…)`.
        let below = |rest: &str| rest.starts_with('/') || (self.group.is_empty() && rest.starts_with('('));
        self.method == method
            && self.group == group
            && (path == self.path || (self.prefix && path.strip_prefix(&self.path).is_some_and(below)))
    }

    fn label(&self) -> String {
        let host = self.base_url.as_deref().map(|b| format!("{}/", b.trim_start_matches("https://"))).unwrap_or_default();
        let group = if self.group.is_empty() { String::new() } else { format!("{}/", self.group) };
        format!("{} {host}{group}{}{}", self.method, self.path, if self.prefix { "/*" } else { "" })
    }
}

/// A credential; never printed.
#[derive(Clone)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

#[derive(Clone, Debug)]
pub enum SapAuth {
    /// SAP Business Accelerator Hub sandbox key, sent as `APIKey`.
    ApiKey(Secret),
    /// A communication user (Communication Arrangement in S/4HANA Cloud).
    Basic { user: String, password: Secret },
}

impl SapAuth {
    fn apply(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self {
            SapAuth::ApiKey(key) => request.header("APIKey", &key.0),
            SapAuth::Basic { user, password } => request.basic_auth(user, Some(&password.0)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Sap {
    /// OData v2 root, e.g. `https://my-s4.example.com/sap/opu/odata/sap`.
    pub base_url: String,
    pub routes: Vec<Route>,
    pub auth: SapAuth,
}

#[derive(Clone, Debug)]
pub struct Dataverse {
    /// Environment URL, e.g. `https://contoso.crm.dynamics.com`.
    pub base_url: String,
    pub routes: Vec<Route>,
    /// Entra ID token endpoint for the client-credentials grant.
    pub token_url: String,
    pub client_id: String,
    pub client_secret: Secret,
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Xano instance origin, e.g. `https://your-instance.xano.io`.
    pub base_url: String,
    /// The endpoints that may be called.
    pub routes: Vec<Route>,
    pub sap: Option<Sap>,
    pub dataverse: Option<Dataverse>,
    /// Required in `x-proxy-key` for SAP and Dataverse calls.
    pub proxy_key: Option<Secret>,
    /// Backends left off because their settings are incomplete, with the reason.
    pub disabled: Vec<String>,
    /// Browser origins allowed by CORS. Empty means same-origin only.
    pub allowed_origins: Vec<String>,
    pub timeout: Duration,
    /// Zero turns the GET cache off.
    pub cache_ttl: Duration,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn odata_routes(name: &str) -> Result<Vec<Route>, String> {
    var(name)
        .unwrap_or_default()
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| Route::parse_odata(s, name))
        .collect()
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let secs = |name: &str, default: u64| -> Result<Duration, String> {
            match std::env::var(name) {
                Ok(v) => v.parse().map(Duration::from_secs).map_err(|_| format!("{name} must be a whole number of seconds")),
                Err(_) => Ok(Duration::from_secs(default)),
            }
        };
        let base_url = std::env::var("XANO_BASE_URL").map_err(|_| "XANO_BASE_URL is required".to_string())?;
        let routes = std::env::var("XANO_ROUTES")
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .map(Route::parse)
            .collect::<Result<Vec<_>, _>>()?;
        if routes.is_empty() {
            return Err("XANO_ROUTES must list at least one endpoint, e.g. \"POST web/contact\"".into());
        }

        // Incomplete SAP or Dataverse settings switch that backend off instead
        // of stopping the service, so the Xano routes keep working.
        let mut disabled = Vec::new();
        let proxy_key = var("PROXY_KEY").filter(|k| k.len() >= 24).map(Secret);
        let sap_routes = odata_routes("SAP_ROUTES")?;
        let sap = if sap_routes.is_empty() {
            None
        } else {
            let auth = match (var("SAP_API_KEY"), var("SAP_USER"), var("SAP_PASSWORD")) {
                (Some(key), _, _) => Some(SapAuth::ApiKey(Secret(key))),
                (None, Some(user), Some(password)) => Some(SapAuth::Basic { user, password: Secret(password) }),
                _ => None,
            };
            match (var("SAP_BASE_URL"), auth, &proxy_key) {
                (Some(base), Some(auth), Some(_)) => {
                    Some(Sap { base_url: base.trim_end_matches('/').into(), routes: sap_routes, auth })
                }
                _ => {
                    disabled.push("sap: needs SAP_BASE_URL, SAP_API_KEY or SAP_USER + SAP_PASSWORD, and PROXY_KEY (24+ characters)".into());
                    None
                }
            }
        };
        let dataverse_routes = odata_routes("DATAVERSE_ROUTES")?;
        let dataverse = if dataverse_routes.is_empty() {
            None
        } else {
            let token_url = var("DATAVERSE_TOKEN_URL")
                .or_else(|| var("DATAVERSE_TENANT_ID").map(|t| format!("https://login.microsoftonline.com/{t}/oauth2/v2.0/token")));
            match (var("DATAVERSE_URL"), token_url, var("DATAVERSE_CLIENT_ID"), var("DATAVERSE_CLIENT_SECRET"), &proxy_key) {
                (Some(base), Some(token_url), Some(client_id), Some(secret), Some(_)) => Some(Dataverse {
                    base_url: base.trim_end_matches('/').into(),
                    routes: dataverse_routes,
                    token_url,
                    client_id,
                    client_secret: Secret(secret),
                }),
                _ => {
                    disabled.push("dataverse: needs DATAVERSE_URL, DATAVERSE_TENANT_ID, DATAVERSE_CLIENT_ID, DATAVERSE_CLIENT_SECRET, and PROXY_KEY (24+ characters)".into());
                    None
                }
            }
        };

        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            routes,
            sap,
            dataverse,
            proxy_key,
            disabled,
            allowed_origins: std::env::var("ALLOWED_ORIGINS")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            timeout: secs("XANO_TIMEOUT_SECONDS", 15)?,
            cache_ttl: secs("XANO_CACHE_SECONDS", 0)?,
        })
    }
}

struct Cached {
    at: Instant,
    status: StatusCode,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Bytes,
}

#[derive(Clone)]
pub struct AppState {
    config: Arc<Config>,
    /// Unix seconds when this process started, i.e. when the container last started.
    started_at: u64,
    client: reqwest::Client,
    cache: Arc<RwLock<HashMap<String, Cached>>>,
    /// Dataverse access token and when to fetch a new one.
    dataverse_token: Arc<Mutex<Option<(String, Instant)>>>,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .user_agent(concat!("design-modules/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("HTTP client");
        let started_at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        Self { config: Arc::new(config), started_at, client, cache: Arc::default(), dataverse_token: Arc::default() }
    }
}

pub fn router(state: AppState) -> Router {
    let origins: Vec<HeaderValue> = state.config.allowed_origins.iter().filter_map(|o| o.parse().ok()).collect();
    let cors = CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT, IDEMPOTENCY_KEY]);
    Router::new()
        .route("/health", get(health))
        .route("/xano/{group}/{*path}", get(proxy).post(proxy))
        .route("/sap/{*path}", get(sap).post(sap).patch(sap))
        .route("/dataverse/{*path}", get(dataverse).post(dataverse).patch(dataverse))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Status for a site admin's Xano service page. Everything here is already
/// visible to anyone using the service (the endpoints are the public ones);
/// SAP and Dataverse hosts and credentials are left out.
async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let c = &state.config;
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "started_at": state.started_at,
        "xano": c.base_url,
        "routes": c.routes.iter().map(Route::label).collect::<Vec<_>>(),
        "sap": c.sap.as_ref().map(|s| s.routes.iter().map(Route::label).collect::<Vec<_>>()),
        "dataverse": c.dataverse.as_ref().map(|d| d.routes.iter().map(Route::label).collect::<Vec<_>>()),
        "disabled": c.disabled,
        "cache_seconds": c.cache_ttl.as_secs(),
        "timeout_seconds": c.timeout.as_secs(),
        "cached_responses": state.cache.read().await.len(),
    }))
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn with_query(mut url: String, query: Option<String>) -> String {
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        url.push('?');
        url.push_str(&q);
    }
    url
}

async fn proxy(
    State(state): State<AppState>,
    method: Method,
    Path((group, path)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let group = group.trim_start_matches("api:");
    if path.split('/').any(|segment| segment == "..") {
        return error(StatusCode::BAD_REQUEST, "invalid path");
    }
    let Some(route) = state.config.routes.iter().find(|r| r.allows(&method, group, &path)) else {
        return error(StatusCode::NOT_FOUND, format!("{method} {group}/{path} is not enabled"));
    };
    let base = route.base_url.as_deref().unwrap_or(&state.config.base_url);
    let url = with_query(format!("{base}/api:{group}/{path}"), query);

    // Only anonymous GETs are cached: a signed-in user's data must never be served to anyone else.
    let cacheable = method == Method::GET && !headers.contains_key(header::AUTHORIZATION);
    if cacheable && let Some(hit) = cached(&state, &url).await {
        return hit;
    }

    let mut request = state.client.request(method.clone(), &url);
    for name in FORWARDED_HEADERS.iter() {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    if method == Method::POST {
        request = request.body(body);
    }
    forward(&state, "Xano", cacheable, url, request).await
}

/// The shared checks for SAP and Dataverse: the caller's key, then the allowlist.
fn check_erp(state: &AppState, method: &Method, routes: &[Route], path: &str, headers: &HeaderMap) -> Result<(), Response> {
    let expected = state.config.proxy_key.as_ref().map(|k| k.0.as_bytes());
    let given = headers.get(&PROXY_KEY).map(|v| v.as_bytes());
    if !matches!((expected, given), (Some(e), Some(g)) if same(e, g)) {
        return Err(error(StatusCode::UNAUTHORIZED, "x-proxy-key is missing or wrong"));
    }
    if path.split('/').any(|segment| segment == "..") {
        return Err(error(StatusCode::BAD_REQUEST, "invalid path"));
    }
    if !routes.iter().any(|r| r.allows(method, "", path)) {
        return Err(error(StatusCode::NOT_FOUND, format!("{method} {path} is not enabled")));
    }
    Ok(())
}

/// Compares in constant time for equal lengths.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn erp_request(state: &AppState, method: &Method, url: &str, headers: &HeaderMap) -> reqwest::RequestBuilder {
    let mut request = state.client.request(method.clone(), url);
    for name in ERP_HEADERS.iter() {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    // SAP's OData v2 answers in XML unless asked for JSON.
    if !headers.contains_key(header::ACCEPT) {
        request = request.header(header::ACCEPT, "application/json");
    }
    request
}

async fn sap(
    State(state): State<AppState>,
    method: Method,
    Path(path): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(sap) = state.config.sap.as_ref() else {
        return error(StatusCode::NOT_FOUND, "SAP is not configured");
    };
    if let Err(response) = check_erp(&state, &method, &sap.routes, &path, &headers) {
        return response;
    }
    let url = with_query(format!("{}/{path}", sap.base_url), query);
    let cacheable = method == Method::GET;
    if cacheable && let Some(hit) = cached(&state, &url).await {
        return hit;
    }
    let mut request = sap.auth.apply(erp_request(&state, &method, &url, &headers));
    if method != Method::GET {
        // SAP Gateway rejects writes without a CSRF token from the same session.
        let service = path.split('/').next().unwrap_or_default();
        match sap_csrf(&state, sap, service).await {
            Ok((token, cookie)) => {
                request = request.header("x-csrf-token", token);
                if !cookie.is_empty() {
                    request = request.header(header::COOKIE, cookie);
                }
            }
            Err(response) => return response,
        }
        request = request.body(body);
    }
    forward(&state, "SAP", cacheable, url, request).await
}

/// Fetches a CSRF token and the session cookies it belongs to.
async fn sap_csrf(state: &AppState, sap: &Sap, service: &str) -> Result<(String, String), Response> {
    let request = sap.auth.apply(state.client.get(format!("{}/{service}/", sap.base_url)).header("x-csrf-token", "Fetch"));
    let response = request.send().await.map_err(|e| upstream_error("SAP", e))?;
    let token = response
        .headers()
        .get("x-csrf-token")
        .and_then(|v| v.to_str().ok())
        .filter(|t| !t.eq_ignore_ascii_case("required"))
        .map(str::to_string)
        .ok_or_else(|| error(StatusCode::BAD_GATEWAY, "SAP did not return a CSRF token"))?;
    let cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok()?.split(';').next())
        .collect::<Vec<_>>()
        .join("; ");
    Ok((token, cookie))
}

async fn dataverse(
    State(state): State<AppState>,
    method: Method,
    Path(path): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(dv) = state.config.dataverse.as_ref() else {
        return error(StatusCode::NOT_FOUND, "Dataverse is not configured");
    };
    if let Err(response) = check_erp(&state, &method, &dv.routes, &path, &headers) {
        return response;
    }
    let url = with_query(format!("{}/{DATAVERSE_API}/{path}", dv.base_url), query);
    let cacheable = method == Method::GET;
    if cacheable && let Some(hit) = cached(&state, &url).await {
        return hit;
    }
    let token = match dataverse_token(&state, dv).await {
        Ok(t) => t,
        Err(response) => return response,
    };
    let mut request = erp_request(&state, &method, &url, &headers)
        .bearer_auth(token)
        .header("OData-Version", "4.0")
        .header("OData-MaxVersion", "4.0");
    if method != Method::GET {
        request = request.body(body);
    }
    forward(&state, "Dataverse", cacheable, url, request).await
}

/// An Entra ID app token for Dataverse, reused until a minute before it expires.
async fn dataverse_token(state: &AppState, dv: &Dataverse) -> Result<String, Response> {
    let mut slot = state.dataverse_token.lock().await;
    if let Some((token, until)) = slot.as_ref()
        && Instant::now() < *until
    {
        return Ok(token.clone());
    }
    let scope = format!("{}/.default", dv.base_url);
    let form = [
        ("grant_type", "client_credentials"),
        ("client_id", dv.client_id.as_str()),
        ("client_secret", dv.client_secret.0.as_str()),
        ("scope", scope.as_str()),
    ];
    let response = state.client.post(&dv.token_url).form(&form).send().await.map_err(|e| upstream_error("Entra ID", e))?;
    if !response.status().is_success() {
        tracing::warn!(status = %response.status(), "Entra ID token request failed");
        return Err(error(StatusCode::BAD_GATEWAY, "Entra ID refused the Dataverse credentials"));
    }
    let body: serde_json::Value =
        response.json().await.map_err(|_| error(StatusCode::BAD_GATEWAY, "Entra ID returned an unreadable token"))?;
    let token = body["access_token"]
        .as_str()
        .ok_or_else(|| error(StatusCode::BAD_GATEWAY, "Entra ID returned no access token"))?
        .to_string();
    let lifetime = Duration::from_secs(body["expires_in"].as_u64().unwrap_or(300).saturating_sub(60));
    *slot = Some((token.clone(), Instant::now() + lifetime));
    Ok(token)
}

fn upstream_error(name: &str, e: reqwest::Error) -> Response {
    if e.is_timeout() {
        return error(StatusCode::GATEWAY_TIMEOUT, format!("{name} did not respond in time"));
    }
    tracing::warn!(error = %e, upstream = name, "upstream request failed");
    error(StatusCode::BAD_GATEWAY, format!("could not reach {name}"))
}

async fn cached(state: &AppState, url: &str) -> Option<Response> {
    if state.config.cache_ttl.is_zero() {
        return None;
    }
    let cache = state.cache.read().await;
    let hit = cache.get(url).filter(|c| c.at.elapsed() < state.config.cache_ttl)?;
    Some(respond(hit.status, &hit.headers, hit.body.clone(), "HIT"))
}

/// Sends the request and returns the upstream's status, headers, and body,
/// caching successful responses when `cacheable` and the cache is on.
async fn forward(state: &AppState, name: &str, cacheable: bool, url: String, request: reqwest::RequestBuilder) -> Response {
    let cacheable = cacheable && !state.config.cache_ttl.is_zero();
    let upstream = match request.send().await {
        Ok(r) => r,
        Err(e) => return upstream_error(name, e),
    };
    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers: Vec<(HeaderName, HeaderValue)> = RETURNED_HEADERS
        .iter()
        .filter_map(|n| Some((n.clone(), HeaderValue::from_bytes(upstream.headers().get(n)?.as_bytes()).ok()?)))
        .collect();
    let body = match upstream.bytes().await {
        Ok(b) => b,
        Err(_) => return error(StatusCode::BAD_GATEWAY, format!("{name} response was cut off")),
    };

    if cacheable && status.is_success() {
        let mut cache = state.cache.write().await;
        if cache.len() >= MAX_CACHE_ENTRIES {
            let ttl = state.config.cache_ttl;
            cache.retain(|_, c| c.at.elapsed() < ttl);
            if cache.len() >= MAX_CACHE_ENTRIES {
                cache.clear();
            }
        }
        cache.insert(url, Cached { at: Instant::now(), status, headers: headers.clone(), body: body.clone() });
    }
    respond(status, &headers, body, if cacheable { "MISS" } else { "BYPASS" })
}

fn respond(status: StatusCode, headers: &[(HeaderName, HeaderValue)], body: Bytes, cache: &'static str) -> Response {
    let mut response = Response::builder().status(status).header("x-cache", cache);
    for (name, value) in headers {
        response = response.header(name, value);
    }
    response.body(Body::from(body)).unwrap_or_else(|_| error(StatusCode::BAD_GATEWAY, "bad response"))
}
