//! Runs the router against a fake Xano that echoes what it received.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, Method, Request, StatusCode, Uri},
    response::IntoResponse,
    routing::any,
};
use design_modules::{AppState, Config, Dataverse, Route, Sap, SapAuth, Secret, router};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn fake_xano() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = Router::new().fallback(any(move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            if uri.path().ends_with("/missing") {
                return (StatusCode::NOT_FOUND, Json(json!({ "code": "ERROR_CODE_NOT_FOUND" })));
            }
            (
                StatusCode::OK,
                Json(json!({
                    "method": method.as_str(),
                    "path": uri.path(),
                    "query": uri.query(),
                    "auth": headers.get("authorization").and_then(|v| v.to_str().ok()),
                    "cookie": headers.get("cookie").and_then(|v| v.to_str().ok()),
                    "body": String::from_utf8_lossy(&body),
                })),
            )
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), hits)
}

/// Xano only, no SAP or Dataverse.
fn no_erp() -> Config {
    Config {
        base_url: String::new(),
        routes: vec![],
        sap: None,
        dataverse: None,
        proxy_key: None,
        disabled: vec![],
        allowed_origins: vec![],
        timeout: Duration::from_secs(5),
        cache_ttl: Duration::ZERO,
    }
}

fn app(base_url: String, cache_secs: u64) -> Router {
    router(AppState::new(Config {
        base_url,
        routes: ["GET web/contacts", "GET web/products", "GET web/missing", "POST web/contact", "GET web/news/*"]
            .iter()
            .map(|r| Route::parse(r).unwrap())
            .collect(),
        allowed_origins: vec!["https://site.example.com".into()],
        timeout: Duration::from_secs(5),
        cache_ttl: Duration::from_secs(cache_secs),
        ..no_erp()
    }))
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn get_is_forwarded_with_query_and_auth_but_not_cookies() {
    let (base, _) = fake_xano().await;
    let app = app(base, 0);
    let (status, _, body) = send(
        &app,
        Request::get("/xano/web/contacts?page=2&per_page=10")
            .header("authorization", "Bearer abc")
            .header("cookie", "session=secret")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["method"], "GET");
    assert_eq!(body["path"], "/api:web/contacts");
    assert_eq!(body["query"], "page=2&per_page=10");
    assert_eq!(body["auth"], "Bearer abc");
    assert_eq!(body["cookie"], Value::Null);
}

#[tokio::test]
async fn post_body_is_forwarded() {
    let (base, _) = fake_xano().await;
    let app = app(base, 0);
    let (status, _, body) = send(
        &app,
        Request::post("/xano/api:web/contact")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"email":"a@example.com"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["method"], "POST");
    assert_eq!(body["path"], "/api:web/contact");
    assert_eq!(body["body"], r#"{"email":"a@example.com"}"#);
}

#[tokio::test]
async fn xano_errors_pass_through() {
    let (base, _) = fake_xano().await;
    let (status, _, body) = send(&app(base, 0), Request::get("/xano/web/missing").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "ERROR_CODE_NOT_FOUND");
}

#[tokio::test]
async fn only_listed_endpoints_and_methods_are_allowed() {
    let (base, hits) = fake_xano().await;
    let app = app(base, 0);
    for (method, uri) in [
        ("GET", "/xano/other-group/contacts"),
        // A listed endpoint with another method, or a neighbouring endpoint in the
        // same group, stays closed (as Xano's public GET on a POST-only form would).
        ("GET", "/xano/web/contact"),
        ("POST", "/xano/web/contacts"),
        ("GET", "/xano/web/contacts/1"),
        ("GET", "/xano/web/newsletter"),
    ] {
        let request = Request::builder().method(method).uri(uri).body(Body::empty()).unwrap();
        let (status, _, _) = send(&app, request).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
    let (status, _, body) = send(&app, Request::get("/xano/web/news/2026/launch").body(Body::empty()).unwrap()).await;
    assert_eq!((status, body["path"].as_str()), (StatusCode::OK, Some("/api:web/news/2026/launch")), "prefix route");
    let (status, _, _) = send(&app, Request::delete("/xano/web/contacts").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _, _) = send(&app, Request::get("/xano/web/a/../../api:other/x").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 1, "only the prefix route reached Xano");
}

#[tokio::test]
async fn anonymous_gets_are_cached_and_signed_in_gets_are_not() {
    let (base, hits) = fake_xano().await;
    let app = app(base, 60);
    let get = |auth: Option<&str>| {
        let mut r = Request::get("/xano/web/products?limit=4");
        if let Some(a) = auth {
            r = r.header("authorization", a);
        }
        r.body(Body::empty()).unwrap()
    };
    let (_, h, _) = send(&app, get(None)).await;
    assert_eq!(h["x-cache"], "MISS");
    let (_, h, _) = send(&app, get(None)).await;
    assert_eq!(h["x-cache"], "HIT");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let (_, h, _) = send(&app, get(Some("Bearer abc"))).await;
    assert_eq!(h["x-cache"], "BYPASS");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cors_allows_the_site_origin_only() {
    let (base, _) = fake_xano().await;
    let app = app(base, 0);
    let preflight = |origin: &str| {
        Request::builder()
            .method(Method::OPTIONS)
            .uri("/xano/web/contact")
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap()
    };
    let (_, h, _) = send(&app, preflight("https://site.example.com")).await;
    assert_eq!(h["access-control-allow-origin"], "https://site.example.com");
    let (_, h, _) = send(&app, preflight("https://evil.example")).await;
    assert!(h.get("access-control-allow-origin").is_none());
}

#[test]
fn routes_parse_and_reject_bad_entries() {
    let r = Route::parse("post api:web/signup").unwrap();
    assert_eq!((r.method.as_str(), r.group.as_str(), r.path.as_str(), r.prefix), ("POST", "web", "signup", false));
    assert_eq!(r.base_url, None);
    let r = Route::parse("POST your-instance.xano.io/api:crm/contact").unwrap();
    assert_eq!((r.base_url.as_deref(), r.group.as_str(), r.path.as_str()), (Some("https://your-instance.xano.io"), "crm", "contact"));
    assert!(Route::parse("GET web/news/*").unwrap().prefix);
    for bad in ["DELETE web/x", "GET web", "web/x", "GET web/../x"] {
        assert!(Route::parse(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn health_reports_the_enabled_endpoints() {
    let (base, _) = fake_xano().await;
    let (status, _, body) = send(&app(base, 60), Request::get("/health").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["cache_seconds"], 60);
    assert!(body["started_at"].as_u64().unwrap() > 1_700_000_000);
    let routes: Vec<&str> = body["routes"].as_array().unwrap().iter().filter_map(|r| r.as_str()).collect();
    assert!(routes.contains(&"POST web/contact") && routes.contains(&"GET web/news/*"), "{routes:?}");
}

#[tokio::test]
async fn a_route_can_name_another_instance() {
    let (default_xano, default_hits) = fake_xano().await;
    let (other_xano, other_hits) = fake_xano().await;
    let other_host = other_xano.trim_start_matches("http://");
    let mut route = Route::parse(&format!("POST {other_host}/crm/contact")).unwrap();
    // The fake listens on plain http.
    route.base_url = Some(other_xano.clone());
    let app = router(AppState::new(Config {
        base_url: default_xano,
        routes: vec![route, Route::parse("POST web/contact").unwrap()],
        ..no_erp()
    }));
    let (status, _, body) = send(&app, Request::post("/xano/crm/contact").body(Body::from("{}")).unwrap()).await;
    assert_eq!((status, body["path"].as_str()), (StatusCode::OK, Some("/api:crm/contact")));
    assert_eq!((other_hits.load(Ordering::SeqCst), default_hits.load(Ordering::SeqCst)), (1, 0));
    send(&app, Request::post("/xano/web/contact").body(Body::from("{}")).unwrap()).await;
    assert_eq!(default_hits.load(Ordering::SeqCst), 1);
}

/// A fake SAP Gateway and Dataverse that echo what they received. It also plays
/// Entra ID (`…/token`) and hands out a CSRF token on `x-csrf-token: Fetch`.
async fn fake_erp() -> (String, Arc<AtomicUsize>) {
    let tokens = Arc::new(AtomicUsize::new(0));
    let counter = tokens.clone();
    let app = Router::new().fallback(any(move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
        let counter = counter.clone();
        async move {
            let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
            if uri.path().ends_with("/token") {
                counter.fetch_add(1, Ordering::SeqCst);
                let form = String::from_utf8_lossy(&body).to_string();
                return Json(json!({ "access_token": "entra-token", "expires_in": 3600, "form": form })).into_response();
            }
            if header("x-csrf-token").as_deref() == Some("Fetch") {
                let mut out = HeaderMap::new();
                out.insert("x-csrf-token", "csrf-1".parse().unwrap());
                out.append("set-cookie", "SAP_SESSIONID=s1; path=/; HttpOnly".parse().unwrap());
                out.append("set-cookie", "sap-usercontext=c1; path=/".parse().unwrap());
                return (out, Json(json!({}))).into_response();
            }
            let mut out = HeaderMap::new();
            out.insert("odata-entityid", "https://org.example/api/data/v9.2/contacts(1)".parse().unwrap());
            let echo = json!({
                "method": method.as_str(),
                "path": uri.path(),
                "query": uri.query(),
                "auth": header("authorization"),
                "apikey": header("apikey"),
                "csrf": header("x-csrf-token"),
                "cookie": header("cookie"),
                "odata": header("odata-version"),
                "idempotency": header("idempotency-key"),
                "proxy_key": header("x-proxy-key"),
                "accept": header("accept"),
                "body": String::from_utf8_lossy(&body),
            });
            (out, Json(echo)).into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), tokens)
}

const KEY: &str = "test-proxy-key-0123456789abcdef";

fn erp_app(erp: &str, sap_auth: SapAuth) -> Router {
    let odata = |specs: &[&str], var: &str| specs.iter().map(|s| Route::parse_odata(s, var).unwrap()).collect::<Vec<_>>();
    router(AppState::new(Config {
        base_url: "http://127.0.0.1:9".into(),
        routes: vec![Route::parse("POST web/contact").unwrap()],
        sap: Some(Sap {
            base_url: format!("{erp}/sap/opu/odata/sap"),
            routes: odata(&["GET API_BUSINESS_PARTNER/A_BusinessPartner/*", "POST API_SALES_ORDER_SRV/A_SalesOrder"], "SAP_ROUTES"),
            auth: sap_auth,
        }),
        dataverse: Some(Dataverse {
            base_url: erp.into(),
            routes: odata(&["GET contacts/*", "PATCH contacts/*"], "DATAVERSE_ROUTES"),
            token_url: format!("{erp}/tenant/oauth2/v2.0/token"),
            client_id: "client".into(),
            client_secret: Secret("shh".into()),
        }),
        proxy_key: Some(Secret(KEY.into())),
        cache_ttl: Duration::from_secs(60),
        ..no_erp()
    }))
}

fn erp(method: Method, uri: &str, key: Option<&str>) -> axum::http::request::Builder {
    let mut r = Request::builder().method(method).uri(uri);
    if let Some(k) = key {
        r = r.header("x-proxy-key", k);
    }
    r
}

#[tokio::test]
async fn sap_reads_are_signed_by_the_service() {
    let (base, _) = fake_erp().await;
    let app = erp_app(&base, SapAuth::ApiKey(Secret("hub-key".into())));
    let uri = "/sap/API_BUSINESS_PARTNER/A_BusinessPartner('1000')?$top=1";
    let request = erp(Method::GET, uri, Some(KEY)).header("authorization", "Bearer browser").body(Body::empty()).unwrap();
    let (status, headers, body) = send(&app, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["path"], "/sap/opu/odata/sap/API_BUSINESS_PARTNER/A_BusinessPartner('1000')");
    assert_eq!(body["query"], "$top=1");
    assert_eq!(body["apikey"], "hub-key");
    assert_eq!(body["auth"], Value::Null, "the caller's Authorization is not passed on");
    assert_eq!(body["proxy_key"], Value::Null, "the proxy key stays here");
    assert_eq!(body["accept"], "application/json");
    assert_eq!(headers["x-cache"], "MISS");
}

#[tokio::test]
async fn sap_writes_fetch_a_csrf_token_first() {
    let (base, _) = fake_erp().await;
    let app = erp_app(&base, SapAuth::Basic { user: "COMM_USER".into(), password: Secret("pw".into()) });
    let request = erp(Method::POST, "/sap/API_SALES_ORDER_SRV/A_SalesOrder", Some(KEY))
        .header("content-type", "application/json")
        .header("idempotency-key", "shopify:order:1001")
        .body(Body::from(r#"{"PurchaseOrderByCustomer":"SHOP-1001"}"#))
        .unwrap();
    let (status, _, body) = send(&app, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["csrf"], "csrf-1");
    assert_eq!(body["cookie"], "SAP_SESSIONID=s1; sap-usercontext=c1");
    assert_eq!(body["auth"], "Basic Q09NTV9VU0VSOnB3");
    assert_eq!(body["idempotency"], "shopify:order:1001");
    assert_eq!(body["body"], r#"{"PurchaseOrderByCustomer":"SHOP-1001"}"#);
}

#[tokio::test]
async fn erp_calls_need_the_proxy_key_and_a_listed_route() {
    let (base, _) = fake_erp().await;
    let app = erp_app(&base, SapAuth::ApiKey(Secret("hub-key".into())));
    for (method, uri, key, expected) in [
        (Method::GET, "/sap/API_BUSINESS_PARTNER/A_BusinessPartner", None, StatusCode::UNAUTHORIZED),
        (Method::GET, "/sap/API_BUSINESS_PARTNER/A_BusinessPartner", Some("wrong-key-0123456789abcdef!"), StatusCode::UNAUTHORIZED),
        (Method::GET, "/dataverse/contacts", None, StatusCode::UNAUTHORIZED),
        // Listed for GET only, or not listed at all.
        (Method::PATCH, "/sap/API_BUSINESS_PARTNER/A_BusinessPartner('1')", Some(KEY), StatusCode::NOT_FOUND),
        (Method::GET, "/sap/API_SALES_ORDER_SRV/A_SalesOrder", Some(KEY), StatusCode::NOT_FOUND),
        (Method::GET, "/dataverse/accounts", Some(KEY), StatusCode::NOT_FOUND),
        (Method::GET, "/dataverse/contactsX", Some(KEY), StatusCode::NOT_FOUND),
        (Method::GET, "/dataverse/contacts/../systemusers", Some(KEY), StatusCode::BAD_REQUEST),
        (Method::DELETE, "/dataverse/contacts(1)", Some(KEY), StatusCode::METHOD_NOT_ALLOWED),
    ] {
        let (status, _, _) = send(&app, erp(method.clone(), uri, key).body(Body::empty()).unwrap()).await;
        assert_eq!(status, expected, "{method} {uri}");
    }
}

#[tokio::test]
async fn dataverse_upserts_with_one_cached_entra_token() {
    let (base, tokens) = fake_erp().await;
    let app = erp_app(&base, SapAuth::ApiKey(Secret("hub-key".into())));
    let upsert = |customer: &str| {
        erp(Method::PATCH, &format!("/dataverse/contacts(new_shopifycustomerid='{customer}')"), Some(KEY))
            .header("content-type", "application/json")
            .header("idempotency-key", format!("shopify:customer:{customer}"))
            .body(Body::from(r#"{"emailaddress1":"a@example.com"}"#))
            .unwrap()
    };
    let (status, headers, body) = send(&app, upsert("42")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["method"], "PATCH");
    assert_eq!(body["path"], "/api/data/v9.2/contacts(new_shopifycustomerid='42')");
    assert_eq!(body["auth"], "Bearer entra-token");
    assert_eq!(body["odata"], "4.0");
    assert_eq!(body["idempotency"], "shopify:customer:42");
    assert_eq!(headers["odata-entityid"], "https://org.example/api/data/v9.2/contacts(1)");
    assert_eq!(headers["x-cache"], "BYPASS");
    send(&app, upsert("43")).await;
    assert_eq!(tokens.load(Ordering::SeqCst), 1, "the token is reused");
}

#[test]
fn odata_routes_parse_and_reject_bad_entries() {
    let r = Route::parse_odata("patch contacts/*", "DATAVERSE_ROUTES").unwrap();
    assert_eq!((r.method, r.path.as_str(), r.prefix, r.group.as_str()), (Method::PATCH, "contacts", true, ""));
    for bad in ["DELETE contacts", "GET", "GET https://evil.example/x", "GET a//b", "GET a/../b", "PUT contacts"] {
        assert!(Route::parse_odata(bad, "DATAVERSE_ROUTES").is_err(), "{bad}");
    }
}
