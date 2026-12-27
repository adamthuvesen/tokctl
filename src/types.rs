use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Claude,
    Codex,
    Cursor,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Claude => "claude",
            Source::Codex => "codex",
            Source::Cursor => "cursor",
        }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Source {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "claude" => Ok(Source::Claude),
            "codex" => Ok(Source::Codex),
            "cursor" => Ok(Source::Cursor),
            other => Err(format!("unknown source: {other}")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UsageEvent {
    pub source: Source,
    pub timestamp: DateTime<Utc>,
    pub session_id: String,
    pub project_path: Option<String>,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// The part of `cache_write_tokens` written to Claude's 1-hour cache.
    pub cache_write_1h_tokens: u64,
    /// Prompt size of the latest request when the event may cover several requests.
    /// `None` means the event is one request, so its own tokens are the prompt.
    pub request_prompt_tokens: Option<u64>,
    pub explicit_cost_usd: Option<f64>,
}

impl UsageEvent {
    pub fn total_tokens(&self) -> Option<u64> {
        self.input_tokens
            .checked_add(self.output_tokens)?
            .checked_add(self.cache_read_tokens)?
            .checked_add(self.cache_write_tokens)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let total = self
            .total_tokens()
            .ok_or_else(|| anyhow::anyhow!("token total exceeds supported range"))?;
        anyhow::ensure!(
            total <= i64::MAX as u64,
            "token total exceeds SQLite integer range"
        );
        anyhow::ensure!(
            self.cache_write_1h_tokens <= self.cache_write_tokens,
            "1-hour cache writes exceed all cache writes"
        );
        anyhow::ensure!(
            self.request_prompt_tokens
                .is_none_or(|prompt| prompt <= i64::MAX as u64),
            "request prompt exceeds SQLite integer range"
        );
        if let Some(cost) = self.explicit_cost_usd {
            anyhow::ensure!(
                cost.is_finite() && cost >= 0.0,
                "cost must be finite and non-negative"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct IngestStats {
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub files_full_parsed: usize,
    pub files_purged: usize,
    pub files_marked_missing: usize,
    pub file_errors: usize,
    pub events_inserted: usize,
    pub skipped_lines: usize,
    /// Distinct repo keys upserted during the run.
    pub repos_resolved: usize,
    /// Events inserted with `repo IS NULL` (no resolvable git ancestor).
    pub events_no_repo: usize,
}

/// Label used on aggregate rows. `All` means "combined across sources".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLabel {
    All,
    Source(Source),
}

impl SourceLabel {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceLabel::All => "all",
            SourceLabel::Source(s) => s.as_str(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AggregateRow {
    pub key: String,
    pub source: SourceLabel,
    pub project_path: Option<String>,
    pub latest_timestamp: Option<DateTime<Utc>>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportKind {
    Daily,
    Monthly,
    Session,
}
