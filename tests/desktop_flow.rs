//! Isolated process: drive the real desktop command queue, not the owner's
//! window. Ephemeral loopback port, generated dummy values, no provider I/O.
use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use clover::{
    api::desktop::{self, Command},
    config::{CLEWDR_CONFIG, ClewdrConfig},
    providers::grok::{config::GrokAccount, models::GrokTier},
};
use serde_json::{Value, json};
use uuid::Uuid;

async fn result() -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(state) = desktop::take() {
                return state;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("desktop queue did not return a result")
}

async fn command(cmd: Command) -> Value {
    assert!(desktop::submit(cmd));
    result().await
}

async fn login(value: &str, name: Option<&str>, ok: bool) -> Value {
    let (reply, rx) = mpsc::channel();
    let state = command(Command::Add {
        provider: "grok".into(),
        cookie: value.to_owned(),
        label: name.map(str::to_owned),
        replace_id: None,
        first_proxy: None,
        reply,
    })
    .await;
    assert_eq!(rx.try_recv().unwrap().is_ok(), ok);
    assert_eq!(state["action"]["ok"], ok);
    assert!(!state.to_string().contains(value));
    state
}

async fn protected_first_account(address: &str) {
    command(Command::Kill("gemini".into(), true)).await;
    for (proxy, ok) in [
        (None, false),
        (Some("bad"), false),
        (Some(address), true),
        (Some(address), false),
    ] {
        let (reply, result) = mpsc::channel();
        let state = command(Command::Add {
            provider: "gemini".into(),
            cookie: format!(
                "__Secure-1PSID={}; SAPISID={}",
                Uuid::new_v4(),
                Uuid::new_v4()
            ),
            label: None,
            replace_id: None,
            first_proxy: proxy.map(str::to_owned),
            reply,
        })
        .await;
        assert_eq!(result.try_recv().unwrap().is_ok(), ok);
        assert_eq!(state["action"]["ok"], ok);
        assert!(CLEWDR_CONFIG.load().kill_switch_on("gemini"));
    }
    let cfg = CLEWDR_CONFIG.load();
    assert_eq!(cfg.gemini_accounts.len(), 1);
    assert_eq!(cfg.gemini_accounts[0].egress.as_deref(), Some(address));
}

#[tokio::test]
async fn desktop_add_relogin_and_proxy_ownership() {
    let mut raw = serde_json::to_value(ClewdrConfig::default()).unwrap();
    raw["ip"] = json!("127.0.0.1");
    raw["port"] = json!(0);
    let mut config: ClewdrConfig = serde_json::from_value(raw).unwrap();
    config.no_fs = true;
    let address = "http://127.0.0.1:12345";
    let first = Uuid::new_v4().to_string();
    config.grok_accounts = vec![GrokAccount {
        label: Some("grok1".into()),
        cookie: first.clone(),
        profile: Some("chrome145".into()),
        tier: GrokTier::Super,
        egress: Some(address.into()),
    }];
    CLEWDR_CONFIG.store(Arc::new(config.validate()));
    let task = tokio::spawn(clover::serve());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !desktop::submit(Command::Refresh) {
            assert!(!task.is_finished());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(result().await["routes"]["grok"], address);
    let second = Uuid::new_v4().to_string();
    let added = login(&second, None, true).await;
    assert_eq!(added["accounts"]["grok"].as_array().unwrap().len(), 2);
    assert_eq!(added["routes"]["grok"], address);
    assert_eq!(added["accounts"]["grok"][1]["label"], "grok2");
    assert!(added["accounts"]["grok"][1].get("egress").is_none());
    login(&second, None, true).await;
    login(&Uuid::new_v4().to_string(), Some("gone"), false).await;
    let updated = Uuid::new_v4().to_string();
    login(&updated, Some("grok1"), true).await;
    {
        let rows = &CLEWDR_CONFIG.load().grok_accounts;
        assert_eq!(rows.len(), 2);
        assert!(rows[0].cookie == updated && rows[1].cookie == second);
        assert_eq!(rows[0].tier, GrokTier::Super);
        assert_eq!(rows[0].profile.as_deref(), Some("chrome145"));
        assert!(rows.iter().all(|r| r.egress.as_deref() == Some(address)));
    }
    login(&second, Some("grok1"), false).await;
    let mut mixed = (*CLEWDR_CONFIG.load_full()).clone();
    mixed.grok_accounts[0].egress = None;
    CLEWDR_CONFIG.store(Arc::new(mixed));
    login(&first, None, false).await;
    let refused = command(Command::Proxy("grok".into(), None)).await;
    assert_eq!(refused["action"]["ok"], false);
    assert_eq!(refused["routes"]["grok"], "mixed");
    login(&first, Some("grok1"), true).await;
    let mut same = (*CLEWDR_CONFIG.load_full()).clone();
    assert!(same.grok_accounts[0].egress.is_none());
    assert_eq!(same.grok_accounts[1].egress.as_deref(), Some(address));
    same.grok_accounts[1].egress = None;
    CLEWDR_CONFIG.store(Arc::new(same));
    let route = command(Command::Proxy("grok".into(), Some(address.into()))).await;
    assert_eq!(route["routes"]["grok"], address);
    let invalid = command(Command::Proxy(
        "grok".into(),
        Some("http://localhost:0".into()),
    ))
    .await;
    assert_eq!(invalid["action"]["ok"], false);
    assert_eq!(invalid["routes"]["grok"], address);
    assert!(command(Command::Proxy("grok".into(), None)).await["routes"]["grok"].is_null());
    assert_eq!(
        command(Command::Kill("grok".into(), true)).await["action"]["ok"],
        true
    );
    assert_eq!(
        command(Command::Check("grok".into())).await["action"]["ok"],
        false
    );
    protected_first_account(address).await;
    task.abort();
}
