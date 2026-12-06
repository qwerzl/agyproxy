use super::*;
use crate::config::Cli;
use clap::Parser;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::timeout;

static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new(configs: &[serde_json::Value]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "agyproxy-accounts-test-{}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let python = std::process::Command::new("python3")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("python3 is required for the fake ACP tests");
        assert!(python.status.success());
        let interpreter = String::from_utf8(python.stdout).unwrap();
        let mut accounts = Vec::new();
        for (index, config) in configs.iter().enumerate() {
            let name = format!("account-{index}");
            let dir = root.join(&name);
            std::fs::create_dir(&dir).unwrap();
            let binary = dir.join("agy");
            std::fs::write(
                &binary,
                format!(
                    "#!{}\n{}",
                    interpreter.trim(),
                    include_str!("../../tests/fixtures/fake_agy.py")
                ),
            )
            .unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
            accounts
                .push(json!({"name":name,"agy_bin":binary,"runtime_dir":dir.join("workspace")}));
        }
        std::fs::write(root.join("accounts.json"), json!(accounts).to_string()).unwrap();
        Self(root)
    }
    async fn pool(&self) -> Arc<AccountPool> {
        let cli = Cli::parse_from([
            "agyproxy",
            "--accounts-file",
            self.0.join("accounts.json").to_str().unwrap(),
        ]);
        AccountPool::load(&cli.serve).await.unwrap()
    }
    fn prompts(&self, index: usize) -> usize {
        std::fs::read_to_string(self.0.join(format!("account-{index}/prompts")))
            .unwrap_or_default()
            .lines()
            .count()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ready(behavior: &str) -> serde_json::Value {
    json!({"quota":[[1.0,1.0],[1.0,1.0]],"behavior":behavior})
}

async fn collect(pool: &Arc<AccountPool>, model: &str) -> Vec<AcpStreamEvent> {
    timeout(Duration::from_secs(5), async {
        let mut stream = pool
            .start_prompt_stream(model.into(), None, vec![])
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(event) = stream.recv().await {
            events.push(event);
        }
        events
    })
    .await
    .expect("mock stream timed out")
}

fn reply(events: &[AcpStreamEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            AcpStreamEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn provider_suspension_is_an_error_without_replaying_the_request() {
    for behavior in ["disabled", "disabled_rpc"] {
        let fixture = Fixture::new(&[ready(behavior), ready("ok")]);
        let pool = fixture.pool().await;
        let events = collect(&pool, "gemini-test").await;
        assert_eq!(reply(&events), "");
        assert!(matches!(events.as_slice(), [AcpStreamEvent::Error(error)]
            if error.code == Some("antigravity_account_disabled") && error.status == StatusCode::SERVICE_UNAVAILABLE));
        assert_eq!(fixture.prompts(1), 0);
        let status = pool.usage(false).await.unwrap();
        assert!(status.accounts[0].quota.is_none());
        assert!(
            status.accounts[0]
                .error
                .as_ref()
                .unwrap()
                .contains("disabled")
        );
        assert!(status.accounts[0].last_models.is_empty());
        assert!(pool.accounts[0].catalog().await.is_err());
    }
}

#[tokio::test]
async fn short_normal_text_matching_denial_prefix_is_preserved() {
    let fixture = Fixture::new(&[ready("prefix")]);
    assert_eq!(
        reply(&collect(&fixture.pool().await, "gemini-test").await),
        "This"
    );
}

#[tokio::test]
async fn configured_disabled_account_is_never_started_or_polled() {
    let fixture = Fixture::new(&[ready("ok"), ready("ok")]);
    let path = fixture.0.join("accounts.json");
    let mut accounts: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    accounts[0]["disabled_reason"] = json!("Provider suspension, awaiting appeal");
    accounts[0]["agy_bin"] = json!("/does/not/exist");
    std::fs::write(path, accounts.to_string()).unwrap();
    let pool = fixture.pool().await;
    assert_eq!(reply(&collect(&pool, "gemini-test").await), "account-1");
    let status = pool.usage(false).await.unwrap();
    assert!(status.accounts[0].quota.is_none());
    assert!(
        status.accounts[0]
            .error
            .as_ref()
            .unwrap()
            .contains("awaiting appeal")
    );
}

#[tokio::test]
async fn skips_either_exhausted_window_but_keeps_other_pool_on_primary() {
    for window in 0..2 {
        let mut primary = ready("ok");
        primary["quota"][0][window] = json!(0.0);
        let fixture = Fixture::new(&[primary, ready("ok")]);
        let pool = fixture.pool().await;
        assert_eq!(reply(&collect(&pool, "gemini-test").await), "account-1");
        assert_eq!(reply(&collect(&pool, "claude-test").await), "account-0");
        assert_eq!(fixture.prompts(0), 1);
        assert_eq!(fixture.prompts(1), 1);
        let usage = pool.usage(false).await.unwrap();
        assert_eq!(usage.accounts[1].last_models, ["gemini-test"]);
    }
}

#[tokio::test]
async fn retries_upstream_quota_before_output_and_remembers_pool_cooldown() {
    let fixture = Fixture::new(&[ready("quota"), ready("ok")]);
    let pool = fixture.pool().await;
    for _ in 0..2 {
        let events = collect(&pool, "gemini-test").await;
        assert_eq!(reply(&events), "account-1");
        assert!(matches!(
            events.last(),
            Some(AcpStreamEvent::Completed { .. })
        ));
    }
    assert_eq!(fixture.prompts(0), 1);
    assert_eq!(fixture.prompts(1), 2);
}

#[tokio::test]
async fn never_replays_partial_output_and_next_request_uses_next_account() {
    let fixture = Fixture::new(&[ready("partial"), ready("ok")]);
    let pool = fixture.pool().await;
    let events = collect(&pool, "gemini-test").await;
    assert_eq!(reply(&events), "account-0");
    assert!(
        matches!(events.last(), Some(AcpStreamEvent::Error(error)) if error.status == StatusCode::TOO_MANY_REQUESTS)
    );
    assert_eq!(fixture.prompts(1), 0);
    assert_eq!(reply(&collect(&pool, "gemini-test").await), "account-1");
}

#[tokio::test]
async fn all_exhausted_returns_429_without_prompting() {
    let exhausted = json!({"quota":[[1.0,0.0],[1.0,0.0]]});
    let fixture = Fixture::new(&[exhausted.clone(), exhausted]);
    let pool = fixture.pool().await;
    let events = collect(&pool, "gemini-test").await;
    assert_eq!(events.len(), 1);
    assert!(
        matches!(&events[0], AcpStreamEvent::Error(error) if error.status == StatusCode::TOO_MANY_REQUESTS)
    );
    assert_eq!(fixture.prompts(0) + fixture.prompts(1), 0);
}

#[tokio::test]
async fn refreshed_quota_makes_primary_eligible_again() {
    let mut primary = ready("ok");
    primary["quota"][0][1] = json!(0.0);
    let fixture = Fixture::new(&[primary, ready("ok")]);
    let pool = fixture.pool().await;
    assert_eq!(reply(&collect(&pool, "gemini-test").await), "account-1");
    std::fs::write(
        fixture.0.join("account-0/config.json"),
        ready("ok").to_string(),
    )
    .unwrap();
    pool.usage(true).await.unwrap();
    assert_eq!(reply(&collect(&pool, "gemini-test").await), "account-0");
}

#[tokio::test]
async fn client_disconnect_cancels_the_actual_upstream_session() {
    let fixture = Fixture::new(&[ready("hang"), ready("ok")]);
    let pool = fixture.pool().await;
    let mut stream = pool
        .start_prompt_stream("gemini-test".into(), None, vec![])
        .await
        .unwrap();
    timeout(Duration::from_secs(5), stream.recv())
        .await
        .unwrap()
        .unwrap();
    drop(stream);
    let cancelled = fixture.0.join("account-0/cancelled");
    timeout(Duration::from_secs(2), async {
        while !Path::new(&cancelled).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disconnect did not cancel upstream");
    assert_eq!(fixture.prompts(1), 0);
}

#[tokio::test]
async fn unknown_quota_and_missing_models_are_not_treated_as_available() {
    for quota in [json!([]), json!([[1.0], [1.0, 1.0]])] {
        let mut primary = ready("ok");
        primary["quota"] = quota;
        let fixture = Fixture::new(&[primary, ready("ok")]);
        let pool = fixture.pool().await;
        assert_eq!(reply(&collect(&pool, "gemini-test").await), "account-1");
        assert_eq!(fixture.prompts(0), 0);
    }
}

#[tokio::test]
async fn unions_catalogs_and_never_changes_the_requested_model() {
    let mut primary = ready("ok");
    primary["models"] = json!(["claude-test"]);
    let fixture = Fixture::new(&[primary, ready("ok")]);
    let pool = fixture.pool().await;
    let catalog = pool.catalog_snapshot().await.unwrap();
    assert!(
        catalog
            .available_models
            .iter()
            .any(|model| model.model_id == "gemini-test")
    );
    assert_eq!(reply(&collect(&pool, "gemini-test").await), "account-1");
    assert_eq!(fixture.prompts(0), 0);
}

#[tokio::test]
async fn rejects_empty_and_duplicate_account_configuration() {
    let fixture = Fixture::new(&[ready("ok")]);
    let path = fixture.0.join("accounts.json");
    let original: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for invalid in [
        json!([]),
        json!([original[0], original[0]]),
        json!([{"name":"","agy_bin":"agy"}]),
    ] {
        std::fs::write(&path, invalid.to_string()).unwrap();
        let cli = Cli::parse_from(["agyproxy", "--accounts-file", path.to_str().unwrap()]);
        assert!(AccountPool::load(&cli.serve).await.is_err());
    }
}

#[tokio::test]
async fn concurrency_limit_is_global_and_does_not_rotate_accounts() {
    let fixture = Fixture::new(&[ready("hang"), ready("ok")]);
    let cli = Cli::parse_from([
        "agyproxy",
        "--accounts-file",
        fixture.0.join("accounts.json").to_str().unwrap(),
        "--max-concurrent",
        "1",
    ]);
    let pool = AccountPool::load(&cli.serve).await.unwrap();
    let mut first = pool
        .start_prompt_stream("gemini-test".into(), None, vec![])
        .await
        .unwrap();
    timeout(Duration::from_secs(5), first.recv())
        .await
        .unwrap()
        .unwrap();
    let error = pool
        .start_prompt_stream("gemini-test".into(), None, vec![])
        .await
        .unwrap_err();
    assert_eq!(error.code, Some("proxy_concurrency_limit"));
    assert_eq!(fixture.prompts(1), 0);
    drop(first);
}

#[tokio::test]
async fn enabled_agent_tools_are_not_replayed_on_another_account() {
    let fixture = Fixture::new(&[ready("quota"), ready("ok")]);
    let cli = Cli::parse_from([
        "agyproxy",
        "--accounts-file",
        fixture.0.join("accounts.json").to_str().unwrap(),
        "--enable-agent-tools",
    ]);
    let pool = AccountPool::load(&cli.serve).await.unwrap();
    let events = collect(&pool, "gemini-test").await;
    assert!(
        matches!(events.last(), Some(AcpStreamEvent::Error(error)) if error.status == StatusCode::TOO_MANY_REQUESTS)
    );
    assert_eq!(fixture.prompts(1), 0);
}

#[tokio::test]
async fn timeout_bounds_the_entire_routing_attempt() {
    let fixture = Fixture::new(&[ready("hang"), ready("ok")]);
    let cli = Cli::parse_from([
        "agyproxy",
        "--accounts-file",
        fixture.0.join("accounts.json").to_str().unwrap(),
        "--request-timeout-secs",
        "1",
    ]);
    let pool = AccountPool::load(&cli.serve).await.unwrap();
    let events = collect(&pool, "gemini-test").await;
    assert!(
        matches!(events.last(), Some(AcpStreamEvent::Error(error)) if error.status == StatusCode::GATEWAY_TIMEOUT)
    );
    assert_eq!(fixture.prompts(1), 0);
}
