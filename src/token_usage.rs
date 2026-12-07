// ACP reports usage at the end of a prompt, but a client tool call pauses it.
// The CLI commits a gen_metadata row per model generation, including internal
// MCP reads. Decode only numeric usage and reconcile at each HTTP boundary.
use std::path::{Path, PathBuf};
use std::time::Duration;

use prost::Message;
use rusqlite::{Connection, OpenFlags};

use crate::acp::{AcpUsage, TurnUsage};

#[derive(Message)]
struct Generation {
    #[prost(message, optional, tag = "1")]
    model: Option<Model>,
}

#[derive(Message)]
struct Model {
    #[prost(message, optional, tag = "4")]
    usage: Option<ModelUsage>,
}

// Verified against CLI 1.5.25's ACP totals, including thoughtTokens.
#[derive(Message)]
struct ModelUsage {
    #[prost(uint64, tag = "2")]
    uncached: u64,
    #[prost(uint64, tag = "3")]
    output: u64,
    #[prost(uint64, tag = "5")]
    cached: u64,
    #[prost(uint64, tag = "9")]
    thoughts: u64,
    #[prost(uint64, tag = "10")]
    visible: u64,
}

#[derive(Default, Clone, Copy)]
struct Counts {
    uncached: u64,
    cached: u64,
    output: u64,
    thoughts: u64,
    classified_output: u64,
}

impl Counts {
    fn add(self, rhs: Self) -> Self {
        Self {
            uncached: self.uncached.saturating_add(rhs.uncached),
            cached: self.cached.saturating_add(rhs.cached),
            output: self.output.saturating_add(rhs.output),
            thoughts: self.thoughts.saturating_add(rhs.thoughts),
            classified_output: self.classified_output.saturating_add(rhs.classified_output),
        }
    }

    fn max(self, rhs: Self) -> Self {
        Self {
            uncached: self.uncached.max(rhs.uncached),
            cached: self.cached.max(rhs.cached),
            output: self.output.max(rhs.output),
            thoughts: self.thoughts.max(rhs.thoughts),
            classified_output: self.classified_output.max(rhs.classified_output),
        }
    }
}

fn new_generations(path: &Path, after: i64) -> rusqlite::Result<(i64, Counts, Option<AcpUsage>)> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(100))?;
    let mut statement =
        db.prepare("SELECT idx, data FROM gen_metadata WHERE idx > ? ORDER BY idx")?;
    let mut rows = statement.query([after])?;
    let mut last = after;
    let mut delta = Counts::default();
    let mut latest = None;
    while let Some(row) = rows.next()? {
        let bytes = row.get_ref(1)?.as_blob()?;
        let usage = Generation::decode(bytes).ok().and_then(|g| g.model?.usage);
        let Some(u) = usage else { break };
        if u.uncached == 0 && u.cached == 0 && u.output == 0 {
            break;
        }
        let classified = u.thoughts.checked_add(u.visible) == Some(u.output);
        delta = delta.add(Counts {
            uncached: u.uncached,
            cached: u.cached,
            output: u.output,
            thoughts: if classified { u.thoughts } else { 0 },
            classified_output: if classified { u.output } else { 0 },
        });
        latest = Some(AcpUsage {
            input_tokens: u.uncached,
            cached_read_tokens: u.cached,
            output_tokens: u.output,
            total_tokens: u.uncached.saturating_add(u.cached).saturating_add(u.output),
            thought_tokens: classified.then_some(u.thoughts),
        });
        last = row.get(0)?;
    }
    Ok((last, delta, latest))
}

pub struct SessionUsage {
    database: Option<PathBuf>,
    last_row: i64,
    from_steps: Counts,
    reported: Counts,
    before_prompt: Counts,
}

impl SessionUsage {
    pub fn new(cli_home: Option<&Path>, id: &str) -> Self {
        let database = cli_home
            .filter(|_| {
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            .map(|home| {
                home.join(".gemini/antigravity-cli/conversations")
                    .join(format!("{id}.db"))
            });
        Self {
            database,
            last_row: -1,
            from_steps: Counts::default(),
            reported: Counts::default(),
            before_prompt: Counts::default(),
        }
    }

    pub async fn boundary(&mut self, completed: Option<&AcpUsage>) -> TurnUsage {
        let mut last_generation = None;
        if let Some(path) = self.database.clone() {
            let after = self.last_row;
            if let Ok(Ok((last, delta, latest))) =
                tokio::task::spawn_blocking(move || new_generations(&path, after)).await
            {
                last_generation = latest;
                self.last_row = last;
                self.from_steps = self.from_steps.add(delta);
            }
        }
        let mut total = self.reported.max(self.from_steps);
        if let Some(u) = completed {
            total = total.max(self.before_prompt.add(Counts {
                uncached: u.prompt_tokens().saturating_sub(u.cached_read_tokens),
                cached: u.cached_read_tokens,
                output: u.output_tokens,
                thoughts: u.thought_tokens.unwrap_or(0),
                classified_output: if u.thought_tokens.is_some() {
                    u.output_tokens
                } else {
                    0
                },
            }));
            self.before_prompt = total;
        }
        let uncached = total.uncached - self.reported.uncached;
        let cached = total.cached - self.reported.cached;
        let output = total.output - self.reported.output;
        let thoughts = total.thoughts - self.reported.thoughts;
        let breakdown_known = total.classified_output - self.reported.classified_output == output
            && thoughts <= output;
        // ACP can finish before SQLite exposes the last generation. In that case
        // use the reconciled HTTP delta rather than a stale generation.
        if self.from_steps.uncached != total.uncached
            || self.from_steps.cached != total.cached
            || self.from_steps.output != total.output
            || (uncached == 0 && cached == 0 && output == 0)
        {
            last_generation = None;
        }
        self.reported = total;
        let aggregate = AcpUsage {
            input_tokens: uncached,
            cached_read_tokens: cached,
            output_tokens: output,
            total_tokens: uncached.saturating_add(cached).saturating_add(output),
            thought_tokens: breakdown_known.then_some(thoughts),
        };
        TurnUsage {
            aggregate,
            last_generation,
        }
    }
}
