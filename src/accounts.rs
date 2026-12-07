use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc};
use tracing::{info, warn};

use crate::acp::{AcpContentBlock, AcpPool, AcpStreamEvent, CatalogSnapshot};
use crate::config::ServeArgs;
use crate::error::ApiError;
use crate::quota::{QuotaSnapshot, QuotaStore};
use crate::translate::unix_timestamp;

const RETRY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountConfig {
    cli_home: Option<PathBuf>,
    name: String,
    agy_bin: String,
    #[serde(default)]
    runtime_dir: Option<PathBuf>,
    #[serde(default)]
    disabled_reason: Option<String>,
}

struct Account {
    cli_home: Option<PathBuf>,
    name: String,
    pool: Arc<AcpPool>,
    quota: QuotaStore,
    catalog_error: tokio::sync::Mutex<Option<(Instant, ApiError)>>,
    cooldowns: Mutex<HashMap<bool, Instant>>,
    disabled_reason: Mutex<Option<String>>,
}

impl Account {
    fn disabled_error(&self) -> Option<ApiError> {
        self.disabled_reason.lock().unwrap().as_ref().map(|reason| {
            ApiError::account_disabled(format!("Account {} unavailable: {reason}", self.name))
        })
    }

    async fn catalog(&self) -> Result<CatalogSnapshot, ApiError> {
        if let Some(error) = self.disabled_error() {
            return Err(error);
        }
        let mut cached_error = self.catalog_error.lock().await;
        if let Some((at, error)) = cached_error.as_ref()
            && at.elapsed() < RETRY_INTERVAL
        {
            return Err(error.clone());
        }
        match self.pool.catalog_snapshot().await {
            Ok(catalog) => {
                *cached_error = None;
                Ok(catalog)
            }
            Err(error) => {
                *cached_error = Some((Instant::now(), error.clone()));
                Err(error)
            }
        }
    }
}

#[derive(Clone, Serialize, PartialEq)]
pub struct AccountStatus {
    pub name: String,
    pub quota: Option<QuotaSnapshot>,
    pub error: Option<String>,
    pub last_models: Vec<String>,
}

#[derive(Clone, Serialize, PartialEq)]
pub struct UsageSnapshot {
    // Preserve the original single-account usage fields for existing clients.
    #[serde(flatten)]
    pub primary: QuotaSnapshot,
    pub accounts: Vec<AccountStatus>,
}

pub struct AccountPool {
    accounts: Vec<Arc<Account>>,
    concurrency: Arc<Semaphore>,
    last_accounts: Mutex<HashMap<String, String>>,
    request_timeout: Option<Duration>,
    retry_before_output: bool,
}

impl AccountPool {
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout.unwrap_or(Duration::from_secs(600))
    }

    pub async fn open_client_session(
        &self,
        model: &str,
        system: Option<String>,
        mcp: serde_json::Value,
    ) -> Result<
        (
            crate::acp::AcpClientSession,
            String,
            crate::token_usage::SessionUsage,
        ),
        ApiError,
    > {
        let partner = is_partner_model(model);
        let mut last_error = None;
        for account in &self.accounts {
            if account
                .cooldowns
                .lock()
                .unwrap()
                .get(&partner)
                .is_some_and(|at| at.elapsed() < RETRY_INTERVAL)
            {
                continue;
            }
            let catalog = match account.catalog().await {
                Ok(catalog) => catalog,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            if !catalog
                .available_models
                .iter()
                .any(|m| m.model_id.eq_ignore_ascii_case(model))
            {
                continue;
            }
            if self.accounts.len() > 1 {
                match account.quota.get(false).await {
                    Ok(quota) if quota_available(&quota, partner) == Some(true) => {}
                    Ok(_) => continue,
                    Err(error) => {
                        last_error = Some(error);
                        continue;
                    }
                }
            }
            let session = account
                .pool
                .open_client_session(model, system, mcp, self.concurrency.clone())
                .await?;
            self.last_accounts
                .lock()
                .unwrap()
                .insert(model.to_string(), account.name.clone());
            info!(account = %account.name, model, "Opened native client conversation");
            let usage =
                crate::token_usage::SessionUsage::new(account.cli_home.as_deref(), session.id());
            return Ok((session, account.name.clone(), usage));
        }
        Err(last_error.unwrap_or_else(|| {
            ApiError::overloaded(format!("No account has available quota for {model}"))
        }))
    }

    pub async fn report_native_error(&self, account_name: &str, model: &str, error: &ApiError) {
        if let Some(account) = self.accounts.iter().find(|a| a.name == account_name) {
            if error.code == Some("antigravity_account_disabled") {
                *account.disabled_reason.lock().unwrap() = Some(error.message.clone());
                warn!(
                    account = account_name,
                    "Antigravity account disabled by provider"
                );
            } else if error.status == StatusCode::TOO_MANY_REQUESTS
                && error.code != Some("proxy_concurrency_limit")
            {
                account
                    .cooldowns
                    .lock()
                    .unwrap()
                    .insert(is_partner_model(model), Instant::now());
                account.quota.invalidate().await;
            }
        }
    }

    pub async fn load(args: &ServeArgs) -> Result<Arc<Self>, String> {
        let configs = match &args.accounts_file {
            Some(path) => {
                let contents = tokio::fs::read(path).await.map_err(|error| {
                    format!("Cannot read accounts file {}: {error}", path.display())
                })?;
                serde_json::from_slice::<Vec<AccountConfig>>(&contents)
                    .map_err(|error| format!("Invalid accounts file: {error}"))?
            }
            None => vec![AccountConfig {
                cli_home: None,
                name: "default".into(),
                agy_bin: args.agy_bin.clone(),
                runtime_dir: args.runtime_dir.clone(),
                disabled_reason: None,
            }],
        };
        let mut names = HashSet::new();
        if configs.is_empty()
            || configs.iter().any(|account| {
                account.name.trim().is_empty()
                    || account.agy_bin.trim().is_empty()
                    || !names.insert(account.name.clone())
            })
        {
            return Err("Accounts must have unique, nonempty names and CLI executables".into());
        }
        let accounts = configs
            .into_iter()
            .enumerate()
            .map(|(index, account)| {
                let runtime = account.runtime_dir.or_else(|| {
                    args.runtime_dir
                        .as_ref()
                        .map(|path| path.join(index.to_string()))
                });
                Arc::new(Account {
                    cli_home: account.cli_home.or_else(std::env::home_dir),
                    name: account.name,
                    pool: AcpPool::new(
                        account.agy_bin.clone(),
                        runtime,
                        args.workers,
                        args.max_concurrent,
                        args.request_timeout(),
                        args.enable_agent_tools,
                    ),
                    quota: QuotaStore::new(account.agy_bin),
                    catalog_error: tokio::sync::Mutex::new(None),
                    cooldowns: Mutex::new(HashMap::new()),
                    disabled_reason: Mutex::new(account.disabled_reason),
                })
            })
            .collect();
        Ok(Arc::new(Self {
            accounts,
            concurrency: Arc::new(Semaphore::new(args.max_concurrent.max(1))),
            last_accounts: Mutex::new(HashMap::new()),
            request_timeout: args.request_timeout(),
            retry_before_output: !args.enable_agent_tools,
        }))
    }

    pub fn active_requests(&self) -> usize {
        self.accounts
            .iter()
            .map(|account| account.pool.active_requests())
            .sum()
    }

    pub async fn catalog_snapshot(&self) -> Result<CatalogSnapshot, ApiError> {
        let mut combined: Option<CatalogSnapshot> = None;
        let mut last_error = ApiError::internal("No authenticated Antigravity accounts");
        for account in &self.accounts {
            match account.catalog().await {
                Ok(catalog) => match combined.as_mut() {
                    None => combined = Some(catalog),
                    Some(result) => {
                        for model in catalog.available_models {
                            if !result
                                .available_models
                                .iter()
                                .any(|existing| existing.model_id == model.model_id)
                            {
                                result.available_models.push(model);
                            }
                        }
                        for family in catalog.base_families {
                            if !result
                                .base_families
                                .iter()
                                .any(|existing| existing.model_id == family.model_id)
                            {
                                result.base_families.push(family);
                            }
                        }
                    }
                },
                Err(error) => last_error = error,
            }
        }
        combined.ok_or(last_error)
    }

    pub async fn usage(&self, refresh: bool) -> Result<UsageSnapshot, ApiError> {
        let mut tasks = tokio::task::JoinSet::new();
        for (index, account) in self.accounts.iter().enumerate() {
            let account = Arc::clone(account);
            tasks.spawn(async move {
                let result = match account.disabled_error() {
                    Some(error) => Err(error),
                    None => account.quota.get(refresh).await,
                };
                (index, result)
            });
        }
        let mut results = Vec::new();
        while let Some(result) = tasks.join_next().await {
            results.push(result.map_err(|error| ApiError::internal(error.to_string()))?);
        }
        results.sort_by_key(|(index, _)| *index);
        let last_accounts = self.last_accounts.lock().unwrap();
        let accounts: Vec<AccountStatus> = results
            .into_iter()
            .map(|(index, result)| {
                let name = &self.accounts[index].name;
                let (quota, error) = match result {
                    Ok(quota) => (Some(quota), None),
                    Err(error) => (None, Some(error.message)),
                };
                let mut last_models: Vec<_> = last_accounts
                    .iter()
                    .filter(|(_, account)| *account == name)
                    .map(|(model, _)| model.clone())
                    .collect();
                last_models.sort();
                AccountStatus {
                    name: name.clone(),
                    quota,
                    error,
                    last_models,
                }
            })
            .collect();
        let primary = accounts
            .first()
            .and_then(|account| account.quota.clone())
            .unwrap_or(QuotaSnapshot {
                fetched_at: unix_timestamp(),
                description: None,
                groups: vec![],
                remaining_credits: None,
            });
        Ok(UsageSnapshot { primary, accounts })
    }

    pub async fn start_prompt_stream(
        self: &Arc<Self>,
        model: String,
        system: Option<String>,
        blocks: Vec<AcpContentBlock>,
    ) -> Result<mpsc::Receiver<AcpStreamEvent>, ApiError> {
        let permit = Arc::clone(&self.concurrency)
            .try_acquire_owned()
            .map_err(|_| {
                let mut error = ApiError::overloaded(
                    "Maximum concurrent requests reached on agyproxy; retry shortly.",
                );
                error.code = Some("proxy_concurrency_limit");
                error
            })?;
        let pool = Arc::clone(self);
        let (tx, rx) = mpsc::channel(128);
        tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                _ = tx.closed() => {},
                _ = async {
                    match pool.request_timeout {
                        Some(timeout) => tokio::time::sleep(timeout).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let _ = tx.send(AcpStreamEvent::Error(ApiError::timeout("Antigravity request timed out across account attempts"))).await;
                },
                result = pool.route(&model, system, blocks, &tx) => {
                    if let Err(error) = result {
                        let _ = tx.send(AcpStreamEvent::Error(error)).await;
                    }
                }
            }
        });
        Ok(rx)
    }

    async fn route(
        &self,
        model: &str,
        system: Option<String>,
        blocks: Vec<AcpContentBlock>,
        tx: &mpsc::Sender<AcpStreamEvent>,
    ) -> Result<(), ApiError> {
        let partner = is_partner_model(model);
        let mut last_error = None;
        for account in &self.accounts {
            if account
                .cooldowns
                .lock()
                .unwrap()
                .get(&partner)
                .is_some_and(|at| at.elapsed() < RETRY_INTERVAL)
            {
                continue;
            }
            let catalog = match account.catalog().await {
                Ok(catalog) => catalog,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            if !catalog
                .available_models
                .iter()
                .any(|available| available.model_id.eq_ignore_ascii_case(model))
            {
                continue;
            }
            if self.accounts.len() > 1 {
                match account.quota.get(false).await {
                    Ok(quota) => match quota_available(&quota, partner) {
                        Some(true) => {}
                        Some(false) => continue,
                        None => {
                            last_error = Some(ApiError::internal(format!(
                                "Quota data unavailable for {} on account {}",
                                model, account.name
                            )));
                            continue;
                        }
                    },
                    Err(error) => {
                        last_error = Some(error);
                        continue;
                    }
                }
            }
            info!(account = %account.name, model, "Routing Antigravity request");
            let attempt = account
                .pool
                .start_prompt_stream(model.to_string(), system.clone(), blocks.clone())
                .await;
            let mut emitted = false;
            // The CLI can report provider suspension as ordinary assistant text.
            let mut first_text = Some(String::new());
            let error = match attempt {
                Err(error) => error,
                Ok(mut stream) => loop {
                    match stream.recv().await {
                        Some(AcpStreamEvent::Error(error)) => break error,
                        Some(mut event) => {
                            if let AcpStreamEvent::TextDelta(text) = &event
                                && let Some(pending) = first_text.as_mut()
                            {
                                pending.push_str(text);
                                let candidate = pending
                                    .trim_start_matches([' ', '\n', '\r', '\t', '⚠', '\u{fe0f}']);
                                let denial = "This service has been disabled in this account";
                                if candidate.starts_with(denial) {
                                    break ApiError::account_disabled(pending.trim().to_string());
                                }
                                if denial.starts_with(candidate) && pending.len() < 256 {
                                    continue;
                                }
                                event = AcpStreamEvent::TextDelta(first_text.take().unwrap());
                            }
                            let complete = matches!(event, AcpStreamEvent::Completed { .. });
                            if complete
                                && let Some(pending) = first_text.take()
                                && !pending.is_empty()
                                && tx.send(AcpStreamEvent::TextDelta(pending)).await.is_err()
                            {
                                return Ok(());
                            }
                            emitted |= matches!(&event, AcpStreamEvent::TextDelta(text) | AcpStreamEvent::ThoughtDelta(text) if !text.is_empty());
                            self.last_accounts
                                .lock()
                                .unwrap()
                                .insert(model.to_string(), account.name.clone());
                            if tx.send(event).await.is_err() || complete {
                                return Ok(());
                            }
                        }
                        None => {
                            return Err(ApiError::internal(
                                "Antigravity stream closed without a completion",
                            ));
                        }
                    }
                },
            };
            if error.code == Some("antigravity_account_disabled") {
                *account.disabled_reason.lock().unwrap() = Some(error.message.clone());
                warn!(account = %account.name, "Antigravity account disabled by provider");
                return Err(error);
            }
            if error.status == StatusCode::TOO_MANY_REQUESTS
                && error.code != Some("proxy_concurrency_limit")
            {
                account
                    .cooldowns
                    .lock()
                    .unwrap()
                    .insert(partner, Instant::now());
                account.quota.invalidate().await;
                warn!(account = %account.name, model, "Account quota exhausted");
                if !emitted && self.retry_before_output {
                    continue;
                }
            }
            return Err(error);
        }
        Err(last_error.unwrap_or_else(|| ApiError::overloaded(format!(
            "No account has available quota for {model}. Both 5-hour and weekly windows must have capacity; exhausted accounts are checked again after reset."
        ))))
    }
}

fn is_partner_model(model: &str) -> bool {
    model.starts_with("claude-") || model.starts_with("gpt-")
}

fn quota_available(quota: &QuotaSnapshot, partner: bool) -> Option<bool> {
    let group = quota.groups.iter().find(|group| {
        let name = group.name.to_ascii_lowercase();
        if partner {
            name.contains("claude") || name.contains("gpt")
        } else {
            name.contains("gemini")
        }
    })?;
    let windows: Vec<_> = group
        .buckets
        .iter()
        .filter(|bucket| matches!(bucket.window.as_str(), "5h" | "weekly"))
        .collect();
    if !["5h", "weekly"]
        .iter()
        .all(|window| windows.iter().any(|bucket| bucket.window == *window))
    {
        return None;
    }
    Some(
        windows
            .iter()
            .all(|bucket| bucket.remaining_fraction.is_finite() && bucket.remaining_fraction > 0.0),
    )
}

#[cfg(all(test, unix))]
mod tests;
