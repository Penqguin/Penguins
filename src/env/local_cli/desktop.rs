//! Typed desktop operations and Hub-resolved read-only git (L5, ADR-0016).
//!
//! Installed `t3 v0.1.18-nightly.20261222.6640`:
//! - `browser open [--base-dir] <url>`: side effect, http/https only, confirmed; no `browser setup`.
//! - `status --json [--base-dir]`: read-only, allowlisted and sanitized.
//! - `theme show|set [--id <id>] <theme>|clear [--base-dir]`: `set`/`clear` require confirmation.
//! - No `settings`/`config` subcommand (`LocalCliError::Unsupported`).
//! - Local read-only git resolves `project_id` via trusted Hub only, disables pager/ext-diff/
//!   textconv/fsmonitor/hooks/color, and bounds/sanitizes all output.

use super::super::remote::sanitize_diagnostic;
pub mod git;
pub(crate) mod git_config;
pub use git::*;

use super::{CliServiceStatus, CliStatusInfo, LocalCliError, LocalCliOpKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path};
use std::time::Duration;

pub const DEFAULT_MAX_DIAGNOSTIC_BYTES: usize = 4 * 1024;
pub const DEFAULT_MAX_DIFF_BYTES: usize = 256 * 1024;
pub const DEFAULT_MAX_DIFF_LINES: usize = 1_000;
pub const DEFAULT_MAX_GIT_ENTRIES: usize = 500;
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(10);

const TRUNC: &str = "\n... [truncated]";
const REDACTED: &str = "[REDACTED]";
const SECRET_KEYS: &[&str] = &[
    "accesstoken",
    "apikey",
    "authorization",
    "authtoken",
    "bootstraptoken",
    "clientsecret",
    "cookie",
    "credential",
    "pairingtoken",
    "password",
    "privatekey",
    "refreshtoken",
    "secret",
    "sessiontoken",
    "token",
];

fn err_in(m: impl Into<String>) -> LocalCliError {
    LocalCliError::InvalidInput { reason: m.into() }
}
fn err_rej(m: impl Into<String>) -> LocalCliError {
    LocalCliError::Rejected {
        exit_code: None,
        reason: m.into(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedText {
    pub text: String,
    pub truncated: bool,
}

pub fn truncate_utf8_bytes(s: &str, max: usize) -> (&str, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let mut e = max;
    while e > 0 && !s.is_char_boundary(e) {
        e -= 1;
    }
    (&s[..e], true)
}

pub fn strip_ansi_and_controls(s: &str, keep_nl: bool) -> String {
    let (mut out, mut it) = (String::with_capacity(s.len()), s.chars().peekable());
    while let Some(c) = it.next() {
        match c {
            '\x1b' => match it.next() {
                Some('[') => while it.next().is_some_and(|x| !('@'..='~').contains(&x)) {},
                Some(']') => {
                    let mut e = false;
                    for x in it.by_ref() {
                        if x == '\x07' || (e && x == '\\') {
                            break;
                        }
                        e = x == '\x1b';
                    }
                }
                _ => {}
            },
            '\r' if it.peek() == Some(&'\n') => {}
            '\r' | '\n' | '\t' if !keep_nl => out.push(' '),
            '\r' => out.push('\n'),
            c if !c.is_control() || matches!(c, '\n' | '\t') => out.push(c),
            _ => {}
        }
    }
    out
}

pub fn redact_sensitive_text(input: &str, secret: Option<&str>) -> String {
    let clean = strip_ansi_and_controls(input, true);
    let src = sanitize_diagnostic(&clean, secret);
    let mut out = String::with_capacity(src.len());
    let mut r = src.as_str();
    while let Some(i) = r.find("://") {
        out.push_str(&r[..i + 3]);
        r = &r[i + 3..];
        let e = r
            .find(|c: char| "/?# \t\n\r\"'".contains(c))
            .unwrap_or(r.len());
        match r[..e].rfind('@') {
            Some(at) => out.extend([REDACTED, "@", &r[at + 1..e]]),
            None => out.push_str(&r[..e]),
        }
        r = &r[e..];
    }
    out.push_str(r);
    out.split('\n')
        .map(redact_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn redact_line(line: &str) -> String {
    let (mut out, mut r) = (String::with_capacity(line.len()), line);
    while !r.is_empty() {
        let low = r.to_ascii_lowercase();
        if let Some((p, kl)) = ["bearer ", "basic "]
            .into_iter()
            .filter_map(|k| low.find(k).map(|i| (i, k.len())))
            .min()
            && (p == 0 || !r.as_bytes()[p - 1].is_ascii_alphanumeric())
        {
            out.push_str(&r[..p + kl]);
            r = &r[p + kl..];
            let e = r
                .find(|c: char| c.is_whitespace() || "\"',;)}".contains(c))
                .unwrap_or(r.len());
            if e > 0 {
                out.push_str(REDACTED);
                r = &r[e..];
            }
            continue;
        }
        let Some(pos) = r.find(['=', ':']) else {
            out.push_str(r);
            break;
        };
        let ks = r[..pos].trim_end_matches([' ', '"', '\'']);
        let st = ks
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
            .map_or(0, |(x, c)| x + c.len_utf8());
        let key: String = ks[st..]
            .bytes()
            .filter(|x| !matches!(x, b'_' | b'-'))
            .map(|x| x.to_ascii_lowercase() as char)
            .collect();
        out.push_str(&r[..pos + 1]);
        r = &r[pos + 1..];
        if !SECRET_KEYS.contains(&key.as_str()) {
            continue;
        }
        let ws = r.len() - r.trim_start_matches(' ').len();
        out.push_str(&r[..ws]);
        r = &r[ws..];
        let q = r
            .as_bytes()
            .first()
            .copied()
            .filter(|&b| b == b'"' || b == b'\'');
        let e = if let Some(qc) = q {
            let qs = if qc == b'"' { "\"" } else { "'" };
            let n = r[1..].find(qc as char).map_or(r.len(), |x| x + 2);
            out.push_str(qs);
            out.push_str(REDACTED);
            if n <= r.len() && r.as_bytes().get(n - 1) == Some(&qc) {
                out.push_str(qs);
            }
            n
        } else {
            let n = r.find(|c: char| " \t,;&)}]".contains(c)).unwrap_or(r.len());
            if n > 0 {
                out.push_str(REDACTED);
            }
            n
        };
        r = &r[e..];
    }
    out
}

fn sanitize_full_line(input: &str, secret: Option<&str>) -> String {
    redact_sensitive_text(&strip_ansi_and_controls(input, false), secret)
        .trim()
        .to_owned()
}

pub fn sanitize_bounded_line(input: &str, max: usize, secret: Option<&str>) -> String {
    if max == 0 {
        return String::new();
    }
    let c = sanitize_full_line(input, secret);
    let (s, tr) = truncate_utf8_bytes(&c, max);
    if tr {
        format!("{}...", truncate_utf8_bytes(&c, max.saturating_sub(3)).0)
    } else {
        s.to_owned()
    }
}

pub fn sanitize_bounded_text(
    input: &str,
    max_b: usize,
    max_l: usize,
    secret: Option<&str>,
) -> SanitizedText {
    let c = redact_sensitive_text(&strip_ansi_and_controls(input, true), secret);
    let mut ls: Vec<&str> = c.split('\n').collect();
    let mut tr = max_l > 0 && ls.len() > max_l;
    if tr {
        ls.truncate(max_l);
    }
    let j = ls.join("\n");
    let (s, bt) = truncate_utf8_bytes(&j, max_b);
    tr |= bt;
    let text = if tr {
        format!(
            "{}{TRUNC}",
            truncate_utf8_bytes(s, max_b.saturating_sub(TRUNC.len())).0
        )
    } else {
        s.to_owned()
    };
    SanitizedText {
        text,
        truncated: tr,
    }
}

pub fn validate_browser_url(raw: &str) -> Result<String, LocalCliError> {
    let bad = raw.is_empty()
        || raw.len() > 4_096
        || raw.starts_with('-')
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\');
    let (scheme, rest) = (!bad)
        .then(|| raw.split_once("://"))
        .flatten()
        .ok_or_else(|| err_in("Invalid browser URL."))?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return Err(err_in("Only http:// and https:// URLs are allowed."));
    }
    let auth = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if auth.is_empty() || auth.contains('@') || auth.chars().any(|c| "<>\"'`{}|^".contains(c)) {
        return Err(err_in("Invalid URL host or credentials."));
    }
    let (host, port, is_ipv6) = if let Some(a) = auth.strip_prefix('[') {
        let (v6, t) = a
            .split_once(']')
            .filter(|(v, _)| v.parse::<Ipv6Addr>().is_ok())
            .ok_or_else(|| err_in("Invalid IPv6 host."))?;
        (
            v6,
            (!t.is_empty())
                .then(|| {
                    t.strip_prefix(':')
                        .ok_or_else(|| err_in("Invalid IPv6 port."))
                })
                .transpose()?,
            true,
        )
    } else if let Some((h, p)) = auth.rsplit_once(':') {
        if h.contains(':') {
            return Err(err_in("Bracket IPv6 hosts."));
        }
        (h, Some(p), false)
    } else {
        (auth, None, false)
    };
    let host_ok = is_ipv6 || is_valid_host_or_ipv4(host);
    let port_ok = port.is_none_or(|p| {
        !p.is_empty()
            && !p.starts_with('0')
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u16>().is_ok_and(|n| n > 0)
    });
    if !host_ok || !port_ok {
        return Err(err_in("Invalid URL host or port."));
    }
    Ok(raw.to_owned())
}

fn is_valid_host_or_ipv4(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.is_empty() || name.len() > 253 {
        return false;
    }
    let mut last_label = "";
    for label in name.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
        last_label = label;
    }
    !last_label.bytes().all(|b| b.is_ascii_digit())
}

pub fn validate_theme_id(raw: &str) -> Result<String, LocalCliError> {
    let ok = !raw.is_empty()
        && raw.len() <= 128
        && !raw.starts_with(['-', '.'])
        && !raw.contains("..")
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    ok.then(|| raw.to_owned())
        .ok_or_else(|| err_in(format!("Invalid theme id `{raw}`.")))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThemeTarget {
    Id {
        id: String,
    },
    File {
        path: String,
        #[serde(default)]
        id: Option<String>,
    },
}

impl ThemeTarget {
    fn summary(&self) -> String {
        match self {
            Self::Id { id } => id.clone(),
            Self::File { path, id: Some(id) } => format!("{path} ({id})"),
            Self::File { path, id: None } => path.clone(),
        }
    }
}

pub fn validate_theme_target(t: &ThemeTarget) -> Result<(), LocalCliError> {
    match t {
        ThemeTarget::Id { id } => validate_theme_id(id).map(|_| ()),
        ThemeTarget::File { path, id } => {
            let ok = !path.is_empty()
                && path.len() <= 512
                && !path.starts_with('-')
                && !path.chars().any(char::is_control)
                && Path::new(path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"));
            if !ok {
                return Err(err_in("Theme file must be a safe `.json` path."));
            }
            id.as_deref()
                .map_or(Ok(()), |tid| validate_theme_id(tid).map(|_| ()))
        }
    }
}

pub fn validate_git_relative_path(raw: &str) -> Result<String, LocalCliError> {
    let p = Path::new(raw);
    if raw.is_empty()
        || raw.starts_with(['-', ':'])
        || raw.chars().any(char::is_control)
        || raw.contains('\\')
        || p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(err_in("Git path must be relative to project root."));
    }
    Ok(raw.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopConfirmation {
    pub action: String,
    pub target: String,
    pub summary: String,
    #[serde(default)]
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "args", rename_all = "snake_case")]
pub enum DesktopOperation {
    BrowserOpen {
        url: String,
        #[serde(default)]
        confirmed: bool,
    },
    Status,
    ThemeShow,
    ThemeSet {
        target: ThemeTarget,
        #[serde(default)]
        confirmed: bool,
    },
    ThemeClear {
        #[serde(default)]
        confirmed: bool,
    },
}

impl DesktopOperation {
    pub fn parse_browser_open(url: &str) -> Result<Self, LocalCliError> {
        Ok(Self::BrowserOpen {
            url: validate_browser_url(url.trim())?,
            confirmed: false,
        })
    }
    pub fn parse_theme_cli_args(raw: &str) -> Result<Self, LocalCliError> {
        let mut it = raw.split_whitespace();
        match it.next() {
            None | Some("show") if it.next().is_none() => Ok(Self::ThemeShow),
            Some("clear") if it.next().is_none() => Ok(Self::ThemeClear { confirmed: false }),
            Some("set") => {
                let (mut th, mut id) = (None, None);
                while let Some(t) = it.next() {
                    if t == "--id" || t.starts_with("--id=") {
                        let v = t
                            .strip_prefix("--id=")
                            .or_else(|| it.next())
                            .ok_or_else(|| err_in("Missing `--id`."))?;
                        if id.replace(v.to_owned()).is_some() {
                            return Err(err_in("Duplicate `--id`."));
                        }
                    } else if t.starts_with('-') || th.replace(t.to_owned()).is_some() {
                        return Err(err_in("Invalid `theme set` args."));
                    }
                }
                let r = th.ok_or_else(|| err_in("Missing theme arg."))?;
                let target = if r.contains(['/', '\\'])
                    || r.to_ascii_lowercase().ends_with(".json")
                    || id.is_some()
                {
                    ThemeTarget::File { path: r, id }
                } else {
                    ThemeTarget::Id { id: r }
                };
                validate_theme_target(&target)?;
                Ok(Self::ThemeSet {
                    target,
                    confirmed: false,
                })
            }
            _ => Err(err_in(
                "Usage: /theme [show|set <theme> [--id <id>]|clear].",
            )),
        }
    }
    pub fn reject_browser_setup() -> LocalCliError {
        LocalCliError::Unsupported {
            reason: "`t3 browser setup` excluded; run `penguins browser setup`.".into(),
        }
    }
    pub fn reject_settings_mutation() -> LocalCliError {
        LocalCliError::Unsupported {
            reason:
                "No `t3 settings` subcommand; use `status --json`, `theme`, or `penguins t3 ...`."
                    .into(),
        }
    }
    pub fn include_base_dir(&self) -> bool {
        true
    }
    pub fn requires_confirmation(&self) -> bool {
        !matches!(self, Self::Status | Self::ThemeShow)
    }
    pub fn kind(&self) -> LocalCliOpKind {
        match self {
            Self::Status | Self::ThemeShow => LocalCliOpKind::ReadOnly,
            Self::BrowserOpen { .. } => LocalCliOpKind::Mutating {
                idempotency_key: None,
                reconcile_target: "browser".into(),
            },
            _ => LocalCliOpKind::Mutating {
                idempotency_key: None,
                reconcile_target: "theme".into(),
            },
        }
    }
    pub fn is_confirmed(&self) -> bool {
        match self {
            Self::BrowserOpen { confirmed: c, .. }
            | Self::ThemeSet { confirmed: c, .. }
            | Self::ThemeClear { confirmed: c } => *c,
            _ => true,
        }
    }
    pub fn confirm(self) -> Self {
        match self {
            Self::BrowserOpen { url, .. } => Self::BrowserOpen {
                url,
                confirmed: true,
            },
            Self::ThemeSet { target, .. } => Self::ThemeSet {
                target,
                confirmed: true,
            },
            Self::ThemeClear { .. } => Self::ThemeClear { confirmed: true },
            o => o,
        }
    }
    pub fn confirmation(&self) -> Option<DesktopConfirmation> {
        let (a, t, s) = match self {
            Self::BrowserOpen { url, .. } => {
                ("browser open", url.clone(), "Open URL in local browser.")
            }
            Self::ThemeSet { target, .. } => {
                ("theme set", target.summary(), "Set local theme default.")
            }
            Self::ThemeClear { .. } => (
                "theme clear",
                "local environment theme".into(),
                "Remove local theme default.",
            ),
            _ => return None,
        };
        Some(DesktopConfirmation {
            action: a.into(),
            target: sanitize_full_line(&t, None),
            summary: s.into(),
            warning: Some("Side-effecting local operation.".into()),
        })
    }
    pub fn validate_inputs(&self) -> Result<(), LocalCliError> {
        match self {
            Self::BrowserOpen { url, .. } => validate_browser_url(url).map(|_| ()),
            Self::ThemeSet { target, .. } => validate_theme_target(target),
            _ => Ok(()),
        }
    }
    pub fn validate(&self) -> Result<(), LocalCliError> {
        self.validate_inputs()?;
        if self.requires_confirmation() && !self.is_confirmed() {
            return Err(err_rej(format!(
                "`{}` requires confirmation.",
                self.label()
            )));
        }
        Ok(())
    }
    pub fn args(&self) -> Result<Vec<String>, LocalCliError> {
        self.validate()?;
        Ok(match self {
            Self::BrowserOpen { url, .. } => vec!["browser", "open", url],
            Self::Status => vec!["status", "--json"],
            Self::ThemeShow => vec!["theme", "show"],
            Self::ThemeSet {
                target: ThemeTarget::Id { id },
                ..
            } => vec!["theme", "set", id],
            Self::ThemeSet {
                target: ThemeTarget::File { path, id: Some(id) },
                ..
            } => vec!["theme", "set", "--id", id, path],
            Self::ThemeSet {
                target: ThemeTarget::File { path, id: None },
                ..
            } => vec!["theme", "set", path],
            Self::ThemeClear { .. } => vec!["theme", "clear"],
        }
        .into_iter()
        .map(str::to_owned)
        .collect())
    }
    pub fn label(&self) -> String {
        match self {
            Self::BrowserOpen { .. } => "t3 browser open",
            Self::Status => "t3 status --json",
            Self::ThemeShow => "t3 theme show",
            Self::ThemeSet { .. } => "t3 theme set",
            Self::ThemeClear { .. } => "t3 theme clear",
        }
        .into()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopStatusReport {
    pub status: CliStatusInfo,
    #[serde(default)]
    pub notes: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopThemeShowReport {
    pub text: String,
    pub truncated: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum DesktopOperationResult {
    Status(DesktopStatusReport),
    ThemeShow(DesktopThemeShowReport),
    Accepted {
        action: String,
        target: String,
        message: String,
        #[serde(default)]
        reconcile_target: Option<String>,
    },
}

pub fn decode_desktop_status_output(
    out: &[u8],
    max_b: usize,
    secret: Option<&str>,
) -> Result<DesktopStatusReport, LocalCliError> {
    if out.len() > max_b {
        return Err(LocalCliError::OutputTooLarge { limit_bytes: max_b });
    }
    let v: Value = serde_json::from_slice(out).map_err(|e| LocalCliError::ParseError {
        reason: sanitize_bounded_line(&e.to_string(), 256, secret),
    })?;
    let service = v.get("service").and_then(Value::as_object).map(|s| {
        let sf = |k, m| {
            s.get(k)
                .and_then(Value::as_str)
                .map(|x| sanitize_bounded_line(x, m, secret))
                .filter(|x| !x.is_empty())
        };
        CliServiceStatus {
            supported: s.get("supported").and_then(Value::as_bool).unwrap_or(false),
            installed: s.get("installed").and_then(Value::as_bool).unwrap_or(false),
            installed_version: sf("installedVersion", 128),
            other_base_dir: sf("otherBaseDir", 512),
        }
    });
    let flag = |k| {
        v.get(k)
            .and_then(|o| o.get("enabled"))
            .and_then(Value::as_bool)
    };
    Ok(DesktopStatusReport {
        status: CliStatusInfo {
            service,
            connect_enabled: flag("connect"),
            lan_enabled: flag("lan"),
        },
        notes: vec!["Read-only snapshot; does not test connections.".into()],
    })
}

pub fn decode_theme_show_output(
    out: &[u8],
    max_b: usize,
    max_l: usize,
    secret: Option<&str>,
) -> DesktopThemeShowReport {
    let s = sanitize_bounded_text(
        String::from_utf8_lossy(out).trim_end(),
        max_b,
        max_l,
        secret,
    );
    DesktopThemeShowReport {
        text: s.text,
        truncated: s.truncated,
    }
}

pub fn decode_desktop_operation_output(
    op: &DesktopOperation,
    out: &[u8],
    max_b: usize,
    secret: Option<&str>,
) -> Result<DesktopOperationResult, LocalCliError> {
    let acc = |a: &str, t: &str, r: Option<&str>| {
        Ok(DesktopOperationResult::Accepted {
            action: a.into(),
            target: sanitize_full_line(t, secret),
            message: "Accepted.".into(),
            reconcile_target: r.map(str::to_owned),
        })
    };
    match op {
        DesktopOperation::Status => {
            decode_desktop_status_output(out, max_b, secret).map(DesktopOperationResult::Status)
        }
        DesktopOperation::ThemeShow => Ok(DesktopOperationResult::ThemeShow(
            decode_theme_show_output(out, max_b, DEFAULT_MAX_DIFF_LINES, secret),
        )),
        DesktopOperation::BrowserOpen { url, .. } => acc("browser open", url, None),
        DesktopOperation::ThemeSet { target, .. } => {
            acc("theme set", &target.summary(), Some("theme"))
        }
        DesktopOperation::ThemeClear { .. } => {
            acc("theme clear", "local environment theme", Some("theme"))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopHelpProbe {
    pub status_read: bool,
    pub browser_open: bool,
    pub theme_show: bool,
    pub theme_set: bool,
    pub theme_clear: bool,
    pub settings_cli: bool,
}

pub fn probe_desktop_help(
    top: &str,
    browser: Option<&str>,
    theme: Option<&str>,
) -> DesktopHelpProbe {
    let has = |h: &str, n: &str| h.lines().any(|l| l.split_whitespace().next() == Some(n));
    DesktopHelpProbe {
        status_read: has(top, "status"),
        browser_open: browser.is_some_and(|h| has(h, "open")),
        theme_show: theme.is_some_and(|h| has(h, "show")),
        theme_set: theme.is_some_and(|h| has(h, "set")),
        theme_clear: theme.is_some_and(|h| has(h, "clear")),
        settings_cli: has(top, "settings"),
    }
}
