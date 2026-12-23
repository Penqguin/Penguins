//! Typed `/usage` query validation, argv construction, and JSON decoders (L2, ADR-0016).
//!
//! # Verified Live Contract (`t3 v0.1.18-nightly.20261222.6640`)
//! - `t3 usage limits`, `t3 usage tokens`, and `t3 usage cost` emit **JSON by default**
//!   and must **NOT** be passed `--json`.
//! - Unknown future JSON fields are tolerated; missing required top-level structures
//!   produce [`LocalCliError::ParseError`].
//! - All date flags (`--since`, `--until`) are strictly validated as real `YYYY-MM-DD`
//!   calendar dates with `since <= until` before spawning any subprocess.

use super::LocalCliError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageKind {
    #[default]
    Limits,
    Tokens,
    Cost,
}

impl UsageKind {
    pub const ALL: [Self; 3] = [Self::Limits, Self::Tokens, Self::Cost];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Limits => "limits",
            Self::Tokens => "tokens",
            Self::Cost => "cost",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Limits => "Limits",
            Self::Tokens => "Tokens",
            Self::Cost => "Cost",
        }
    }

    pub fn disclaimer(self) -> &'static str {
        match self {
            Self::Limits => "Cached subscription limits · never consumes resets",
            Self::Tokens => "Token totals and per-model daily buckets",
            Self::Cost => "Estimated API-equivalent cost · not subscription charges",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Limits => Self::Tokens,
            Self::Tokens => Self::Cost,
            Self::Cost => Self::Limits,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Limits => Self::Cost,
            Self::Tokens => Self::Limits,
            Self::Cost => Self::Tokens,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageQuery {
    pub kind: UsageKind,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub until: Option<String>,
}

impl UsageQuery {
    pub fn new(kind: UsageKind, since: Option<String>, until: Option<String>) -> Self {
        Self { kind, since, until }
    }

    pub fn limits() -> Self {
        Self::new(UsageKind::Limits, None, None)
    }

    pub fn tokens(since: Option<String>, until: Option<String>) -> Self {
        Self::new(UsageKind::Tokens, since, until)
    }

    pub fn cost(since: Option<String>, until: Option<String>) -> Self {
        Self::new(UsageKind::Cost, since, until)
    }

    /// Parses `/usage [limits|tokens|cost] [--since YYYY-MM-DD] [--until YYYY-MM-DD]`.
    pub fn parse_cli_args(raw: &str) -> Result<Self, String> {
        let mut tokens = raw.split_whitespace().peekable();
        let kind = match tokens.peek().copied() {
            None => UsageKind::Limits,
            Some("limits") => {
                tokens.next();
                UsageKind::Limits
            }
            Some("tokens") => {
                tokens.next();
                UsageKind::Tokens
            }
            Some("cost") => {
                tokens.next();
                UsageKind::Cost
            }
            Some(tok) if tok.starts_with("--since") || tok.starts_with("--until") => {
                UsageKind::Limits
            }
            Some(other) => {
                return Err(format!(
                    "Unknown /usage subcommand `{other}`. Expected limits, tokens, or cost."
                ));
            }
        };

        let mut since: Option<String> = None;
        let mut until: Option<String> = None;
        while let Some(tok) = tokens.next() {
            if tok == "--since" {
                let value = tokens
                    .next()
                    .ok_or_else(|| "Missing YYYY-MM-DD value after --since.".to_owned())?;
                if since.replace(value.to_owned()).is_some() {
                    return Err("Duplicate --since flag.".to_owned());
                }
            } else if let Some(value) = tok.strip_prefix("--since=") {
                if since.replace(value.to_owned()).is_some() {
                    return Err("Duplicate --since flag.".to_owned());
                }
            } else if tok == "--until" {
                let value = tokens
                    .next()
                    .ok_or_else(|| "Missing YYYY-MM-DD value after --until.".to_owned())?;
                if until.replace(value.to_owned()).is_some() {
                    return Err("Duplicate --until flag.".to_owned());
                }
            } else if let Some(value) = tok.strip_prefix("--until=") {
                if until.replace(value.to_owned()).is_some() {
                    return Err("Duplicate --until flag.".to_owned());
                }
            } else {
                return Err(format!(
                    "Unexpected argument `{tok}`. Usage: /usage [limits|tokens|cost] [--since YYYY-MM-DD] [--until YYYY-MM-DD]"
                ));
            }
        }

        let query = Self { kind, since, until };
        query.validate().map_err(|err| err.to_string())?;
        Ok(query)
    }

    /// Validates date arguments before spawning any subprocess.
    pub fn validate(&self) -> Result<(), LocalCliError> {
        if self.kind == UsageKind::Limits && (self.since.is_some() || self.until.is_some()) {
            return Err(LocalCliError::InvalidInput {
                reason: "`t3 usage limits` does not accept --since or --until.".into(),
            });
        }
        let since_ymd = match self.since.as_deref() {
            Some(raw) => Some(
                parse_ymd(raw).map_err(|reason| LocalCliError::InvalidInput {
                    reason: format!("Invalid --since date `{raw}`: {reason}"),
                })?,
            ),
            None => None,
        };
        let until_ymd = match self.until.as_deref() {
            Some(raw) => Some(
                parse_ymd(raw).map_err(|reason| LocalCliError::InvalidInput {
                    reason: format!("Invalid --until date `{raw}`: {reason}"),
                })?,
            ),
            None => None,
        };
        if let (Some(since), Some(until)) = (since_ymd, until_ymd)
            && since > until
        {
            return Err(LocalCliError::InvalidInput {
                reason: "--since date cannot be after --until date.".into(),
            });
        }
        Ok(())
    }

    /// Builds raw argv tokens for `t3`. Intentionally never appends `--json`.
    pub fn args(&self) -> Vec<String> {
        let mut args = vec!["usage".to_owned(), self.kind.as_str().to_owned()];
        if let Some(since) = &self.since {
            args.push("--since".to_owned());
            args.push(since.clone());
        }
        if let Some(until) = &self.until {
            args.push("--until".to_owned());
            args.push(until.clone());
        }
        args
    }
}

fn parse_ymd(raw: &str) -> Result<(u32, u32, u32), &'static str> {
    if raw.len() != 10 {
        return Err("expected YYYY-MM-DD");
    }
    let bytes = raw.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return Err("expected YYYY-MM-DD");
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if idx != 4 && idx != 7 && !b.is_ascii_digit() {
            return Err("expected ASCII digits in YYYY-MM-DD");
        }
    }
    let year: u32 = raw[0..4].parse().map_err(|_| "invalid year")?;
    let month: u32 = raw[5..7].parse().map_err(|_| "invalid month")?;
    let day: u32 = raw[8..10].parse().map_err(|_| "invalid day")?;
    if !(1..=12).contains(&month) {
        return Err("month must be 01..=12");
    }
    let is_leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => unreachable!(),
    };
    if !(1..=max_day).contains(&day) {
        return Err("day is out of range for month");
    }
    Ok((year, month, day))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "report", rename_all = "snake_case")]
pub enum UsageReport {
    Limits(UsageLimitsReport),
    Tokens(UsageTokensReport),
    Cost(UsageCostReport),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimitsReport {
    #[serde(default)]
    pub read_at: Option<String>,
    #[serde(default)]
    pub cached: bool,
    pub accounts: Vec<UsageAccountLimits>,
    #[serde(default)]
    pub notices: Vec<Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAccountLimits {
    pub id: String,
    #[serde(default)]
    pub driver: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub source_label: Option<String>,
    #[serde(default)]
    pub limits: UsageLimitDetails,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimitDetails {
    #[serde(default)]
    pub checked_at: Option<String>,
    #[serde(default)]
    pub windows: Vec<UsageLimitWindow>,
    #[serde(default)]
    pub reset_credits: Option<UsageResetCredits>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimitWindow {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub used_percent: f64,
    #[serde(default)]
    pub remaining_percent: Option<f64>,
    #[serde(default)]
    pub resets_at: Option<String>,
    #[serde(default)]
    pub window_duration_mins: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageResetCredits {
    #[serde(default)]
    pub available_count: u64,
    #[serde(default)]
    pub next_expires_at: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTokenTotals {
    #[serde(default)]
    pub uncached_input_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBucket {
    #[serde(default)]
    pub day: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub totals: UsageTokenTotals,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub cache_savings_usd: Option<f64>,
    #[serde(default)]
    pub cost_source: Option<String>,
    #[serde(default)]
    pub records: Option<u64>,
    #[serde(default)]
    pub unpriced_records: Option<u64>,
    #[serde(default)]
    pub unpriced_tokens: Option<u64>,
    #[serde(default)]
    pub sessions: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSourceStatus {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub scanned_files: Option<u64>,
    #[serde(default)]
    pub skipped_files: Option<u64>,
    #[serde(default)]
    pub malformed_records: Option<u64>,
    #[serde(default)]
    pub distinct_sessions: Option<u64>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsagePricingInfo {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub fetched_at: Option<String>,
    #[serde(default)]
    pub known_models: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTokensReport {
    #[serde(default)]
    pub contract_version: Option<u32>,
    #[serde(default)]
    pub read_at: Option<String>,
    #[serde(default)]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub since_day: Option<String>,
    #[serde(default)]
    pub until_day: Option<String>,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub totals: UsageTokenTotals,
    pub buckets: Vec<UsageBucket>,
    #[serde(default)]
    pub sources: Vec<UsageSourceStatus>,
    #[serde(default)]
    pub scan_duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCostReport {
    #[serde(default)]
    pub contract_version: Option<u32>,
    #[serde(default)]
    pub read_at: Option<String>,
    #[serde(default)]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub since_day: Option<String>,
    #[serde(default)]
    pub until_day: Option<String>,
    #[serde(default)]
    pub cost_kind: Option<String>,
    pub cost_usd: f64,
    #[serde(default)]
    pub cache_savings_usd: Option<f64>,
    #[serde(default)]
    pub cache_savings_status: Option<String>,
    #[serde(default)]
    pub unpriced_records: Option<u64>,
    pub buckets: Vec<UsageBucket>,
    #[serde(default)]
    pub sources: Vec<UsageSourceStatus>,
    #[serde(default)]
    pub pricing: Option<UsagePricingInfo>,
    #[serde(default)]
    pub scan_duration_ms: Option<u64>,
}

/// Decodes raw JSON stdout from `t3 usage <limits|tokens|cost>`.
pub fn decode_usage_output(kind: UsageKind, stdout: &[u8]) -> Result<UsageReport, LocalCliError> {
    let parse_err = |err: serde_json::Error| LocalCliError::ParseError {
        reason: format!("Invalid `t3 usage {}` JSON payload: {err}", kind.as_str()),
    };
    match kind {
        UsageKind::Limits => serde_json::from_slice::<UsageLimitsReport>(stdout)
            .map(UsageReport::Limits)
            .map_err(parse_err),
        UsageKind::Tokens => {
            let value: Value = serde_json::from_slice(stdout).map_err(parse_err)?;
            let has_totals = value.get("totals").is_some_and(Value::is_object)
                || value.get("totalTokens").is_some_and(Value::is_number);
            if !has_totals {
                return Err(LocalCliError::ParseError {
                    reason:
                        "Invalid `t3 usage tokens` JSON payload: missing `totals`/`totalTokens`."
                            .into(),
                });
            }
            serde_json::from_value::<UsageTokensReport>(value)
                .map(UsageReport::Tokens)
                .map_err(parse_err)
        }
        UsageKind::Cost => serde_json::from_slice::<UsageCostReport>(stdout)
            .map(UsageReport::Cost)
            .map_err(parse_err),
    }
}

/// Formats a compact human-readable token count (e.g. `1.2M`, `45.3k`, `812`).
pub fn format_token_count(count: u64) -> String {
    if count >= 1_000_000_000 {
        format!("{:.2}B", count as f64 / 1_000_000_000.0)
    } else if count >= 1_000_000 {
        format!("{:.2}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}
