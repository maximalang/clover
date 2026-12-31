//! Exercise the real Axum paths in their own test process. Temporary in-memory
//! settings only. All POSTs are refused locally before any upstream connection.
use std::sync::Arc;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use clover::{
    config::{CLEWDR_CONFIG, ClewdrConfig},
    providers::chatgpt::config::ChatgptAccount,
    router::RouterBuilder,
};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn call(
    router: &axum::Router,
    uri: &str,
    key: Option<&str>,
    model: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().uri(uri);
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let body = if let Some(model) = model {
        request = request
            .method("POST")
            .header("content-type", "application/json");
        Body::from(json!({"model":model,"messages":[{"role":"user","content":"test"}]}).to_string())
    } else {
        Body::empty()
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

async fn assert_plan_scope(router: &axum::Router, key: &str, config: &ClewdrConfig) {
    let candidates = "/v1/models?candidates=true";
    let chat = "/v1/chat/completions";
    // A paid account cannot make an unavailable free model routable, even
    // when it is the only one with a route permitted by the kill-switch.
    let mut scoped = config.clone();
    scoped.chatgpt_accounts.remove(0);
    CLEWDR_CONFIG.store(Arc::new(scoped));
    for url in ["/v1/models", candidates] {
        assert_eq!(
            call(router, url, Some(key), None).await.1["data"],
            json!([])
        );
    }
    assert_eq!(
        call(router, chat, Some(key), Some("gpt-6")).await.0,
        StatusCode::BAD_REQUEST
    );
    let mut scoped = config.clone();
    scoped.kill_switch.push("chatgpt".into());
    scoped.chatgpt_accounts[1].egress = Some("http://127.0.0.1:8080".into());
    CLEWDR_CONFIG.store(Arc::new(scoped));
    assert_eq!(
        call(router, candidates, Some(key), None).await.1["data"],
        json!([])
    );
    let mut scoped = config.clone();
    scoped.chatgpt_accounts.truncate(1);
    CLEWDR_CONFIG.store(Arc::new(scoped));
    assert_eq!(
        call(router, candidates, Some(key), None).await.1["data"][0]["id"],
        "gpt-6"
    );
}

#[tokio::test]
async fn distinct_catalogues_and_denials_use_the_same_account_scope() {
    let mut config = ClewdrConfig::default().validate();
    config.no_fs = true;
    config.chatgpt_accounts = vec![
        ChatgptAccount {
            label: Some("fixture-free".into()),
            cookie: uuid::Uuid::new_v4().to_string(),
            ..Default::default()
        },
        ChatgptAccount {
            label: Some("fixture-paid".into()),
            cookie: uuid::Uuid::new_v4().to_string(),
            advanced: true,
            ..Default::default()
        },
    ];
    let key = config.password().to_string();
    CLEWDR_CONFIG.store(Arc::new(config.clone()));
    let router = RouterBuilder::new().with_default_setup().build();
    assert!(
        call(&router, "/v1/models", None, None)
            .await
            .0
            .is_client_error()
    );
    let candidates = "/v1/models?candidates=true";
    let (status, response) = call(&router, candidates, Some(&key), None).await;
    assert_eq!(status, StatusCode::OK);
    let ids = response["data"].as_array().unwrap();
    assert!(ids.iter().any(|m| {
        m["id"] == "gpt-6"
            && m["pricing"]["tier"] == "free"
            && m["pricing"]["label"] == "Free"
            && m["recommended"] == true
    }));
    assert!(!ids.iter().any(|m| m["id"] == "gpt-5-auto"));
    assert!(!ids.iter().any(|m| m["id"] == "gpt-6-t-mini"));
    // A connected leaf advertises one best free model, never the paid shelf.
    assert_eq!(ids.len(), 1);
    assert!(!ids.iter().any(|m| m["id"] == "gpt-6-2"));
    assert!(!ids.iter().any(|m| m["id"] == "gpt-5.6-terra"));
    for url in ["/v1/models", "/code/v1/models?candidates=true"] {
        let (status, body) = call(&router, url, Some(&key), None).await;
        assert_eq!(status, StatusCode::OK);
        if url.starts_with("/code/") {
            assert_eq!(body["data"], json!([]));
        } else {
            assert_eq!(body["data"][0]["id"], "gpt-6");
        }
    }
    let chat = "/v1/chat/completions";
    assert_eq!(
        call(&router, chat, Some(&key), Some("gpt-5.6-terra"))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_plan_scope(&router, &key, &config).await;
    config.kill_switch.push("chatgpt".into());
    CLEWDR_CONFIG.store(Arc::new(config.clone()));
    assert_eq!(
        call(&router, candidates, Some(&key), None).await.1["data"],
        json!([])
    );
    assert_eq!(
        call(&router, chat, Some(&key), Some("gpt-5-auto")).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    config.disabled.push("chatgpt".into());
    CLEWDR_CONFIG.store(Arc::new(config));
    let (status, health) = call(&router, "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["leaves"]["chatgpt"]["ready"], false);
    assert!(!health.to_string().contains("fixture"));
    assert_eq!(
        call(&router, chat, Some(&key), Some("gpt-5-auto")).await.1["error"]["code"],
        "leaf_disabled"
    );
}
