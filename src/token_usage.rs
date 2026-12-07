// Native MCP pauses a prompt before ACP returns its final usage. Read only
// numeric counters from the CLI's own per-session transcript at each pause.
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncSeekExt, BufReader, SeekFrom};

use crate::acp::AcpUsage;

#[derive(Default, Clone, Copy)]
struct Counts {
    uncached: u64,
    cached: u64,
    output: u64,
}

impl Counts {
    fn add(self, rhs: Self) -> Self {
        Self {
            uncached: self.uncached.saturating_add(rhs.uncached),
            cached: self.cached.saturating_add(rhs.cached),
            output: self.output.saturating_add(rhs.output),
        }
    }

    fn max(self, rhs: Self) -> Self {
        Self {
            uncached: self.uncached.max(rhs.uncached),
            cached: self.cached.max(rhs.cached),
            output: self.output.max(rhs.output),
        }
    }
}

#[derive(Deserialize)]
struct Step {
    step_index: u64,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

#[derive(Default)]
pub struct SessionUsage {
    path: Option<PathBuf>,
    offset: u64,
    last_step: Option<u64>,
    transcript: Counts,
    reported: Counts,
    before_prompt: Counts,
}

impl SessionUsage {
    pub fn new(cli_home: Option<&Path>, id: &str) -> Self {
        let path = cli_home
            .filter(|_| {
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            .map(|home| {
                home.join(".gemini/antigravity-cli/brain")
                    .join(id)
                    .join(".system_generated/logs/transcript.jsonl")
            });
        Self {
            path,
            ..Self::default()
        }
    }

    async fn read_steps(&mut self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut file = tokio::fs::File::open(path).await?;
        if file.metadata().await?.len() < self.offset {
            self.offset = 0;
        }
        file.seek(SeekFrom::Start(self.offset)).await?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            reader.read_until(b'\n', &mut line).await?;
            if line.last() != Some(&b'\n') {
                return Ok(());
            }
            self.offset += line.len() as u64;
            let Ok(step) = serde_json::from_slice::<Step>(&line) else {
                continue;
            };
            if step.kind != "PLANNER_RESPONSE"
                || step.status != "DONE"
                || self.last_step.is_some_and(|idx| step.step_index <= idx)
            {
                continue;
            }
            let (Some(uncached), Some(output)) = (step.input_tokens, step.output_tokens) else {
                continue;
            };
            self.last_step = Some(step.step_index);
            self.transcript = self.transcript.add(Counts {
                uncached,
                cached: step.cache_read_tokens.unwrap_or(0),
                output,
            });
        }
    }

    pub async fn boundary(&mut self, completed: Option<&AcpUsage>) -> AcpUsage {
        // A missing file is normal for CLI versions without transcripts. The
        // official prompt result remains available when the native turn ends.
        let _ = self.read_steps().await;
        let mut total = self.reported.max(self.transcript);
        let mut thoughts = None;
        if let Some(usage) = completed {
            total = total.max(
                self.before_prompt.add(Counts {
                    uncached: usage
                        .prompt_tokens()
                        .saturating_sub(usage.cached_read_tokens),
                    cached: usage.cached_read_tokens,
                    output: usage.output_tokens,
                }),
            );
            if self.reported.output == self.before_prompt.output || usage.thought_tokens == Some(0)
            {
                thoughts = usage.thought_tokens;
            }
            self.before_prompt = total;
        }
        let uncached = total.uncached - self.reported.uncached;
        let cached = total.cached - self.reported.cached;
        let output = total.output - self.reported.output;
        self.reported = total;
        AcpUsage {
            input_tokens: uncached,
            cached_read_tokens: cached,
            output_tokens: output,
            total_tokens: uncached.saturating_add(cached).saturating_add(output),
            thought_tokens: thoughts,
        }
    }
}
