//! The owner API refuses requests other web sites can make from the owner's browser:
//! DNS rebinding (a foreign host name pointed at 127.0.0.1) and cross-origin writes.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use rooftop::llm::LlmConfig;
use rooftop::server::{self, ServerOptions};
use rooftop::state::AppState;
use rooftop::store::Paths;
use serde_json::json;
use tower::ServiceExt;

fn app(password: Option<&str>) -> (Router, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    let db = paths.load().unwrap();
    let llm = LlmConfig { base_url: "http://127.0.0.1:9/v1".into(), api_key: String::new(), model: "m".into(), temperature: None };
    let opts = ServerOptions { password: password.map(str::to_string), ..Default::default() };
    (server::router(AppState::new(paths, db, llm), opts), tmp)
}

async fn status(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)]) -> StatusCode {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let body = if method == "PUT" {
        b = b.header(header::CONTENT_TYPE, "application/json");
        Body::from(json!({"model": "m2"}).to_string())
    } else {
        Body::empty()
    };
    app.clone().oneshot(b.body(body).unwrap()).await.unwrap().status()
}

#[tokio::test]
async fn without_password_only_local_names_and_ips_reach_the_owner_api() {
    let (app, _tmp) = app(None);
    for host in ["127.0.0.1:8080", "localhost:8080", "LOCALHOST", "app.localhost:1", "[::1]:8080", "192.168.1.5:8080"] {
        assert_eq!(status(&app, "GET", "/api/settings", &[("host", host)]).await, StatusCode::OK, "{host}");
    }
    // A rebound name: neither reads nor writes (settings can start MCP commands).
    for host in ["evil.example:8080", "evil.example", "127.0.0.1.nip.io"] {
        assert_eq!(status(&app, "GET", "/api/settings", &[("host", host)]).await, StatusCode::FORBIDDEN, "{host}");
        assert_eq!(status(&app, "PUT", "/api/settings", &[("host", host)]).await, StatusCode::FORBIDDEN, "{host}");
    }
    // Visitor pages and health checks don't depend on the host name.
    assert_eq!(status(&app, "GET", "/healthz", &[("host", "evil.example")]).await, StatusCode::OK);
    assert_eq!(status(&app, "GET", "/app.css", &[("host", "evil.example")]).await, StatusCode::OK);
}

#[tokio::test]
async fn writes_from_another_origin_are_refused() {
    let (app, _tmp) = app(None);
    let local = ("host", "127.0.0.1:8080");
    assert_eq!(status(&app, "PUT", "/api/settings", &[local, ("origin", "http://127.0.0.1:8080")]).await, StatusCode::OK);
    assert_eq!(status(&app, "PUT", "/api/settings", &[local]).await, StatusCode::OK);
    for origin in ["https://evil.example", "http://127.0.0.1:9999", "null"] {
        assert_eq!(status(&app, "PUT", "/api/settings", &[local, ("origin", origin)]).await, StatusCode::FORBIDDEN, "{origin}");
        assert_eq!(status(&app, "POST", "/api/uploads", &[local, ("origin", origin)]).await, StatusCode::FORBIDDEN, "{origin}");
    }
    // Reads are left to CORS (the browser doesn't hand the response to the other site).
    assert_eq!(status(&app, "GET", "/api/settings", &[local, ("origin", "https://evil.example")]).await, StatusCode::OK);
}

#[tokio::test]
async fn with_a_password_any_host_name_works_but_cross_origin_writes_dont() {
    let (app, _tmp) = app(Some("pw"));
    // "u:pw"
    let auth = ("authorization", "Basic dTpwdw==");
    let host = ("host", "chat.example.com");
    assert_eq!(status(&app, "GET", "/api/settings", &[host]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&app, "GET", "/api/settings", &[host, auth]).await, StatusCode::OK);
    assert_eq!(status(&app, "PUT", "/api/settings", &[host, auth, ("origin", "https://chat.example.com")]).await, StatusCode::OK);
    assert_eq!(status(&app, "PUT", "/api/settings", &[host, auth, ("origin", "https://evil.example")]).await, StatusCode::FORBIDDEN);
}
