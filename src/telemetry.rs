use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::acp::AcpUsage;
use crate::translate::unix_timestamp;

const MAX_RECENT_LOGS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestLogEntry {
    pub id: String,
    pub timestamp: u64,
    pub endpoint: &'static str,
    pub requested_model: String,
    pub resolved_model: String,
    pub stream: bool,
    pub status: &'static str,
    pub duration_ms: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub error_preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetrySnapshot {
    pub uptime_secs: u64,
    pub total_requests: u64,
    pub completed_requests: u64,
    pub failed_requests: u64,
    pub cancelled_requests: u64,
    pub streaming_requests: u64,
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_reasoning_tokens: u64,
    pub recent_logs: Vec<RequestLogEntry>,
}

pub struct TelemetryStore {
    started_at: Instant,
    total_requests: AtomicU64,
    completed_requests: AtomicU64,
    failed_requests: AtomicU64,
    cancelled_requests: AtomicU64,
    streaming_requests: AtomicU64,
    total_prompt_tokens: AtomicU64,
    total_completion_tokens: AtomicU64,
    total_cached_tokens: AtomicU64,
    total_reasoning_tokens: AtomicU64,
    recent_logs: Mutex<VecDeque<RequestLogEntry>>,
}

impl Default for TelemetryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryStore {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            total_requests: AtomicU64::new(0),
            completed_requests: AtomicU64::new(0),
            failed_requests: AtomicU64::new(0),
            cancelled_requests: AtomicU64::new(0),
            streaming_requests: AtomicU64::new(0),
            total_prompt_tokens: AtomicU64::new(0),
            total_completion_tokens: AtomicU64::new(0),
            total_cached_tokens: AtomicU64::new(0),
            total_reasoning_tokens: AtomicU64::new(0),
            recent_logs: Mutex::new(VecDeque::with_capacity(MAX_RECENT_LOGS)),
        }
    }

    pub fn record_start(&self, stream: bool) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        if stream {
            self.streaming_requests.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_finish(
        &self,
        id: String,
        endpoint: &'static str,
        requested_model: String,
        resolved_model: String,
        stream: bool,
        status: &'static str,
        started_at: Instant,
        usage: &AcpUsage,
        error_preview: Option<String>,
    ) {
        match status {
            "ok" => {
                self.completed_requests.fetch_add(1, Ordering::Relaxed);
            }
            "cancelled" => {
                self.cancelled_requests.fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                self.failed_requests.fetch_add(1, Ordering::Relaxed);
            }
        }

        self.total_prompt_tokens
            .fetch_add(usage.prompt_tokens(), Ordering::Relaxed);
        self.total_completion_tokens
            .fetch_add(usage.output_tokens, Ordering::Relaxed);
        self.total_cached_tokens
            .fetch_add(usage.cached_read_tokens, Ordering::Relaxed);
        self.total_reasoning_tokens
            .fetch_add(usage.thought_tokens.unwrap_or(0), Ordering::Relaxed);

        let entry = RequestLogEntry {
            id,
            timestamp: unix_timestamp(),
            endpoint,
            requested_model,
            resolved_model,
            stream,
            status,
            duration_ms: started_at.elapsed().as_millis() as u64,
            prompt_tokens: usage.prompt_tokens(),
            completion_tokens: usage.output_tokens,
            reasoning_tokens: usage.thought_tokens.unwrap_or(0),
            error_preview,
        };

        let mut logs = self.recent_logs.lock().unwrap();
        if logs.len() >= MAX_RECENT_LOGS {
            logs.pop_back();
        }
        logs.push_front(entry);
    }

    pub fn clear_logs(&self) {
        self.recent_logs.lock().unwrap().clear();
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        let recent_logs = self.recent_logs.lock().unwrap().iter().cloned().collect();
        TelemetrySnapshot {
            uptime_secs: self.started_at.elapsed().as_secs(),
            total_requests: self.total_requests.load(Ordering::Relaxed),
            completed_requests: self.completed_requests.load(Ordering::Relaxed),
            failed_requests: self.failed_requests.load(Ordering::Relaxed),
            cancelled_requests: self.cancelled_requests.load(Ordering::Relaxed),
            streaming_requests: self.streaming_requests.load(Ordering::Relaxed),
            total_prompt_tokens: self.total_prompt_tokens.load(Ordering::Relaxed),
            total_completion_tokens: self.total_completion_tokens.load(Ordering::Relaxed),
            total_cached_tokens: self.total_cached_tokens.load(Ordering::Relaxed),
            total_reasoning_tokens: self.total_reasoning_tokens.load(Ordering::Relaxed),
            recent_logs,
        }
    }
}

pub fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    let rem_secs = secs % 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m {rem_secs}s")
    } else if mins > 0 {
        format!("{mins}m {rem_secs}s")
    } else {
        format!("{rem_secs}s")
    }
}

pub fn format_compact_int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

pub fn format_utc_hms(unix_secs: u64) -> String {
    let day_secs = unix_secs % 86_400;
    let hh = day_secs / 3_600;
    let mm = (day_secs % 3_600) / 60;
    let ss = day_secs % 60;
    format!("{hh:02}:{mm:02}:{ss:02} UTC")
}
