//! Real HTTP sends against a loopback-only server. One test process owns the
//! configuration and shared Claude cooldown; no provider credentials or files.
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::to_bytes,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use clover::{
    claude_code_state::ClaudeCodeState,
    claude_web_state::ClaudeWebState,
    config::{CLEWDR_CONFIG, ClewdrConfig, CookieStatus, Organization, TokenInfo},
    services::cookie_pool::CookiePool,
};
use serde_json::json;

fn accounts() -> CookiePool {
    let pool = CookiePool::start();
    for tag in ["a", "b"] {
        let mut item = CookieStatus::new(&format!("{}-sampleAA", tag.repeat(86)), None).unwrap();
        item.add_token(TokenInfo {
            access_token: tag.to_owned(),
            refresh_token: String::new(),
            expires_in: Duration::from_secs(3600),
            expires_at: chrono::Utc::now() + Duration::from_secs(3600),
            organization: Organization {
                uuid: "test".into(),
            },
            scopes: vec![],
        });
        pool.submit(item);
    }
    assert_eq!(pool.status().valid.len(), 2);
    pool
}

fn upstream(method: &Method, uri: &Uri, case: &str, sends: &AtomicUsize) -> Response {
    let org = json!({"uuid":"test","capabilities":["chat","pro"]});
    match uri.path() {
        "/api/bootstrap" => {
            return Json(json!({"account":{"memberships":[{"organization":org}]}})).into_response();
        }
        "/api/organizations" => return Json(json!([org])).into_response(),
        p if p.ends_with("/chat_conversations") => return Json(json!({})).into_response(),
        p if p.ends_with("/completion") || p == "/v1/messages" => {
            sends.fetch_add(1, Ordering::SeqCst);
        }
        _ if method == Method::PUT && case == "settings" => {
            return StatusCode::FORBIDDEN.into_response();
        }
        _ if method == Method::PUT || method == Method::DELETE => {
            return StatusCode::OK.into_response();
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    }
    match case {
        "401" => (StatusCode::UNAUTHORIZED, "refused").into_response(),
        "verify" => (
            StatusCode::FORBIDDEN,
            Json(json!({"error":{
                "type":"permission_error", "message":"portal.anthropic.com/verify"
            }})),
        )
            .into_response(),
        "disabled" => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":{
                "type":"invalid_request_error", "message":"This organization has been disabled."
            }})),
        )
            .into_response(),
        "limit" => (
            StatusCode::TOO_MANY_REQUESTS,
            [
                ("retry-after", "120"),
                ("anthropic-ratelimit-unified-reset", "2000000000"),
            ],
            "{}",
        )
            .into_response(),
        "stream-limit" => (
            [("content-type", "text/event-stream")],
            concat!(
                "event: completion\ndata: {\"completion\":\"partial\"}\n\n",
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"retry_after\":180}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            ),
        ).into_response(),
        "partial" => (
            [("content-type", "text/event-stream")],
            concat!(
                "event: completion\ndata: {\"completion\":\"partial\"}\n\n",
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"permission_error\",",
                "\"message\":\"private-verification-link\"}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            ),
        )
            .into_response(),
        _ => (StatusCode::FORBIDDEN, "refused").into_response(),
    }
}

async fn turn(pool: &CookiePool, code: bool, stream: bool) -> Response {
    let p = serde_json::from_value(json!({
        "model":"claude-haiku-4-5-20251001", "max_tokens":32,
        "messages":[{"role":"user","content":"hello"}], "stream":stream
    }))
    .unwrap();
    let result = if code {
        let mut state = ClaudeCodeState::new(pool.clone());
        state.stream = stream;
        state.try_chat(p).await
    } else {
        let mut state = ClaudeWebState::new(pool.clone());
        state.stream = stream;
        state.try_chat(p).await
    };
    result.into_response()
}

#[tokio::test]
async fn web_and_code_never_replay_a_refused_turn() {
    // Fresh process for each route: the quota clock is shared and the
    // lazy config loader must see no_fs before its first initialization.
    let Ok(route) = std::env::var("TEST_CLAUDE_ROUTE") else {
        for route in [
            "web",
            "code",
            "web-buffered",
            "web-sse",
            "code-sse",
            "web-buffered-sse",
        ] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .env("CLOVER_NO_FS", "true")
                .env("TEST_CLAUDE_ROUTE", route)
                .arg("--exact")
                .arg("web_and_code_never_replay_a_refused_turn")
                .status()
                .unwrap();
            assert!(status.success(), "{route}");
        }
        return;
    };
    assert!(CLEWDR_CONFIG.load().no_fs);
    let code = route.starts_with("code");
    let stream = !route.contains("buffered");
    for case in [
        "verify", "403", "401", "disabled", "settings", "partial", "limit",
    ] {
        let case = if route.ends_with("-sse") {
            if case != "limit" {
                continue;
            }
            "stream-limit"
        } else {
            case
        };
        if code && case == "settings" {
            continue;
        }
        check_case(case, code, stream).await;
    }
}

async fn check_case(case: &'static str, code: bool, stream: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = ClewdrConfig::default().validate();
    cfg.rproxy = Some(
        format!("http://{}/", listener.local_addr().unwrap())
            .parse()
            .unwrap(),
    );
    cfg.no_fs = true;
    cfg.enable_web_count_tokens = false;
    CLEWDR_CONFIG.store(Arc::new(cfg));
    let pool = accounts();
    let count = Arc::new(AtomicUsize::new(0));
    let sends = count.clone();
    let app = Router::new().fallback(move |method: Method, uri: Uri| {
        let sends = sends.clone();
        async move { upstream(&method, &uri, case, &sends) }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let resp = tokio::time::timeout(Duration::from_secs(8), turn(&pool, code, stream))
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let wait = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    let body = to_bytes(resp.into_body(), 65536).await.unwrap();
    let sent = count.load(Ordering::SeqCst);
    let expected = usize::from(case != "settings");
    assert_eq!(sent, expected, "case={case}, code={code}, HTTP {status}");
    match case {
        "stream-limit" => {
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains("rate_limit_error") && !text.contains("message_stop"));
            assert_eq!(text.contains("partial"), stream);
            assert_eq!(status, if stream { 200 } else { 429 });
            let blocked = turn(&pool, !code, true).await;
            assert_eq!(blocked.status(), 429);
            assert!(
                blocked.headers()["retry-after"]
                    .to_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
                    >= 178
            );
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
        "partial" if !stream => {
            // A buffered client must not mistake partial text for a complete answer.
            assert_eq!(status, 403);
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains("partial") && !text.contains("private-verification-link"));
            assert_eq!(pool.status().valid.len(), 1);
        }
        "partial" => {
            assert_eq!(status, 200);
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains("partial") && text.contains("permission_error"));
            assert!(!text.contains("private-verification-link") && !text.contains("message_stop"));
            assert_eq!(pool.status().valid.len(), 1);
        }
        "limit" => {
            assert_eq!(status, 429);
            assert!(wait.is_some_and(|s| s >= 120));
            assert_eq!(turn(&pool, !code, true).await.status(), 429);
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
        _ => {
            assert_eq!(status, if case == "401" { 401 } else { 403 });
            let remaining = pool.status().valid;
            assert_eq!(remaining.len(), 1);
            if case == "verify" {
                assert_eq!(turn(&pool, code, stream).await.status(), 403);
                assert_eq!(count.load(Ordering::SeqCst), 2);
                assert!(pool.status().valid.is_empty());
            }
        }
    }
    server.abort();
}
