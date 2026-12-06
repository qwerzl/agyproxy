use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::RwLock;

use crate::error::ApiError;
use crate::translate::unix_timestamp;

const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaSnapshot {
    pub fetched_at: u64,
    pub description: Option<String>,
    pub groups: Vec<QuotaGroup>,
    pub remaining_credits: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaGroup {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub buckets: Vec<QuotaBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaBucket {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// `"5h"` or `"weekly"`
    pub window: String,
    /// `0.0..=1.0`
    pub remaining_fraction: f64,
    #[serde(default)]
    pub reset_time: Option<String>,
}

impl QuotaBucket {
    pub fn remaining_pct(&self) -> f64 {
        (self.remaining_fraction.clamp(0.0, 1.0) * 1000.0).round() / 10.0
    }

    pub fn used_pct(&self) -> f64 {
        (((1.0 - self.remaining_fraction.clamp(0.0, 1.0)) * 1000.0).round()) / 10.0
    }

    pub fn has_active_reset(&self) -> bool {
        match self.reset_time.as_deref() {
            Some(ts) => !ts.is_empty() && !ts.starts_with("1970-") && !ts.starts_with("1969-"),
            None => false,
        }
    }

    pub fn reset_summary(&self) -> String {
        if let Some(desc) = self.description.as_deref()
            && let Some(idx) = desc.find("refresh in ")
        {
            let rest = desc[idx + "refresh in ".len()..].trim_end_matches('.');
            return format!("Resets in {rest}");
        }
        if self.has_active_reset()
            && let Some(ts) = self.reset_time.as_deref()
        {
            let clean = ts.replace('T', " ").trim_end_matches('Z').to_string();
            return format!("Resets {clean} UTC");
        }
        "Full quota available (timer starts on first use)".to_string()
    }
}

#[derive(Debug, Deserialize)]
struct AgyPrintEnvelope<T> {
    status: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    command: Option<AgyCommandPayload<T>>,
}

#[derive(Debug, Deserialize)]
struct AgyCommandPayload<T> {
    data: T,
}

#[derive(Debug, Default, Deserialize)]
struct RawUsageData {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    groups: Vec<QuotaGroup>,
}

#[derive(Debug, Default, Deserialize)]
struct RawCreditsData {
    #[serde(default)]
    remaining_credits: Option<i64>,
}

struct CachedQuota {
    instant: Instant,
    snapshot: QuotaSnapshot,
}

pub struct QuotaStore {
    agy_bin: String,
    cache: RwLock<Option<CachedQuota>>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl QuotaStore {
    pub fn new(agy_bin: String) -> Self {
        Self {
            agy_bin,
            cache: RwLock::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub async fn invalidate(&self) {
        *self.cache.write().await = None;
    }

    pub async fn get(&self, force_refresh: bool) -> Result<QuotaSnapshot, ApiError> {
        if !force_refresh
            && let Some(cached) = self.cache.read().await.as_ref()
            && cached.instant.elapsed() < DEFAULT_CACHE_TTL
        {
            return Ok(cached.snapshot.clone());
        }

        let _guard = self.refresh_lock.lock().await;
        if !force_refresh
            && let Some(cached) = self.cache.read().await.as_ref()
            && cached.instant.elapsed() < DEFAULT_CACHE_TTL
        {
            return Ok(cached.snapshot.clone());
        }

        let (usage_res, credits_res) = tokio::join!(
            fetch_agy_usage(&self.agy_bin),
            fetch_agy_credits(&self.agy_bin)
        );

        let usage = usage_res?;
        let remaining_credits = credits_res.ok().flatten();

        let snapshot = QuotaSnapshot {
            fetched_at: unix_timestamp(),
            description: usage.description,
            groups: usage.groups,
            remaining_credits,
        };

        *self.cache.write().await = Some(CachedQuota {
            instant: Instant::now(),
            snapshot: snapshot.clone(),
        });

        Ok(snapshot)
    }
}

async fn fetch_agy_usage(agy_bin: &str) -> Result<RawUsageData, ApiError> {
    let output = tokio::time::timeout(
        Duration::from_secs(20),
        Command::new(agy_bin)
            .args(["-p", "/usage", "--output-format", "json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| ApiError::timeout("Timed out querying `agy -p /usage`"))?
    .map_err(|e| ApiError::internal(format!("Failed to execute `{agy_bin} -p /usage`: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let json_line = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| {
            let detail = if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            };
            if detail.to_ascii_lowercase().contains("authentication")
                || detail.to_ascii_lowercase().contains("keyring")
            {
                ApiError::upstream_auth_required(detail)
            } else {
                ApiError::internal(format!(
                    "`agy -p /usage` returned unexpected output: {detail}"
                ))
            }
        })?;

    let env: AgyPrintEnvelope<RawUsageData> = serde_json::from_str(json_line)
        .map_err(|e| ApiError::internal(format!("Failed to parse `/usage` JSON: {e}")))?;

    if env.status != "SUCCESS" {
        let msg = env
            .error
            .unwrap_or_else(|| format!("`/usage` exited with status {}", env.status));
        return Err(ApiError::internal(msg));
    }

    env.command
        .map(|c| c.data)
        .ok_or_else(|| ApiError::internal("`/usage` JSON did not include `command.data`"))
}

async fn fetch_agy_credits(agy_bin: &str) -> Result<Option<i64>, ApiError> {
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        Command::new(agy_bin)
            .args(["-p", "/credits", "--output-format", "json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| ApiError::timeout("Timed out querying `agy -p /credits`"))?
    .map_err(|e| ApiError::internal(format!("Failed to execute `{agy_bin} -p /credits`: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(json_line) = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
    else {
        return Ok(None);
    };

    let env: AgyPrintEnvelope<RawCreditsData> = serde_json::from_str(json_line)
        .map_err(|e| ApiError::internal(format!("Failed to parse `/credits` JSON: {e}")))?;

    Ok(env.command.and_then(|c| c.data.remaining_credits))
}
