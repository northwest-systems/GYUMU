use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Serialize)]
pub(super) struct ProviderLimit {
    provider: String,
    window: &'static str,
    remaining_percent: f64,
    used_percent: f64,
    resets_at: Option<DateTime<Utc>>,
    source: &'static str,
    observed_at: DateTime<Utc>,
}

impl ProviderLimit {
    fn new(
        provider: &str,
        window: &'static str,
        used: f64,
        source: &'static str,
        observed_at: DateTime<Utc>,
        resets_at: Option<DateTime<Utc>>,
    ) -> Self {
        let used = used.clamp(0.0, 100.0);
        Self {
            provider: provider.into(),
            window,
            remaining_percent: 100.0 - used,
            used_percent: used,
            resets_at,
            source,
            observed_at,
        }
    }
}

type Limits = BTreeMap<(String, &'static str), ProviderLimit>;

fn record(limits: &mut Limits, value: ProviderLimit) {
    let key = (value.provider.clone(), value.window);
    if limits
        .get(&key)
        .is_none_or(|old| old.observed_at <= value.observed_at)
    {
        limits.insert(key, value);
    }
}

#[derive(Default)]
pub(super) struct UsageHub(Mutex<Limits>);

impl UsageHub {
    pub(super) fn report(&self, context_budgets: Vec<ContextBudget>) -> Value {
        let mut limits = self.0.lock().unwrap().clone();
        let codex = std::env::var_os("GYUMU_CODEX_SESSIONS_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".codex/sessions")));
        if let Some(dir) = codex {
            read_session(&dir, &mut limits);
        }
        json!({"provider_limits": limits.into_values().collect::<Vec<_>>(),
            "context_budgets": context_budgets, "updated_at": Utc::now()})
    }
}

#[derive(Default)]
pub(super) struct PtyObserver {
    line: String,
    escape: Escape,
    last: BTreeMap<&'static str, f64>,
}

#[derive(Default)]
enum Escape {
    #[default]
    None,
    Start,
    Csi,
    String,
    StringEnd,
}

impl PtyObserver {
    pub(super) fn feed(&mut self, hub: &UsageHub, provider: &str, text: &str) {
        for ch in text.chars() {
            self.escape = match self.escape {
                Escape::Start => match ch {
                    '[' => Escape::Csi,
                    ']' | 'P' | '_' | '^' | 'X' => Escape::String,
                    _ => Escape::None,
                },
                Escape::Csi if ('\u{40}'..='\u{7e}').contains(&ch) => Escape::None,
                Escape::Csi => Escape::Csi,
                Escape::String if ch == '\x1b' => Escape::StringEnd,
                Escape::String | Escape::StringEnd
                    if matches!(ch, '\x07' | '\u{9c}')
                        || matches!(self.escape, Escape::StringEnd) && ch == '\\' =>
                {
                    Escape::None
                }
                Escape::String | Escape::StringEnd => Escape::String,
                Escape::None => match ch {
                    '\x1b' => Escape::Start,
                    '\u{9b}' => Escape::Csi,
                    '\u{9d}' | '\u{90}' => Escape::String,
                    '\n' | '\r' => {
                        self.observe(hub, provider);
                        self.line.clear();
                        self.last.clear();
                        Escape::None
                    }
                    _ => {
                        if !ch.is_control() && self.line.len() < 4096 {
                            self.line.push(ch);
                        }
                        Escape::None
                    }
                },
            };
        }
        self.observe(hub, provider);
    }

    fn observe(&mut self, hub: &UsageHub, provider: &str) {
        for limit in parse_pty(provider, &self.line) {
            if self.last.insert(limit.window, limit.used_percent) != Some(limit.used_percent) {
                record(&mut hub.0.lock().unwrap(), limit);
            }
        }
    }
}

fn parse_pty(provider: &str, line: &str) -> Vec<ProviderLimit> {
    let line = line.to_ascii_lowercase();
    let percentages: Vec<_> = line
        .match_indices('%')
        .filter_map(|(index, _)| {
            let before = line[..index].trim_end();
            let start = before
                .trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
                .len();
            let value: f64 = before[start..].parse().ok()?;
            (0.0..=100.0)
                .contains(&value)
                .then_some((start, index, value))
        })
        .collect();
    let mut limits = Vec::new();
    for (offset, &(start, end, value)) in percentages.iter().enumerate() {
        let before = &line[offset.checked_sub(1).map_or(0, |i| percentages[i].1 + 1)..start];
        let after = &line[end + 1
            ..percentages
                .get(offset + 1)
                .map_or(line.len(), |next| next.0)];
        let words = |part: &str| {
            if part.contains("weekly") {
                Some("weekly")
            } else if part.contains("5h") || part.contains("5-hour") || part.contains("5 hour") {
                Some("5h")
            } else if part.contains("context") {
                Some("context")
            } else {
                None
            }
        };
        let usage = after
            .split(|c: char| !c.is_ascii_alphabetic())
            .find(|word| matches!(*word, "left" | "remaining" | "used"));
        let qualifier = before
            .trim_end_matches(|c: char| !c.is_ascii_alphanumeric())
            .split(|c: char| !c.is_ascii_alphabetic())
            .next_back();
        let Some(usage) =
            usage.or(qualifier.filter(|word| matches!(*word, "left" | "remaining" | "used")))
        else {
            continue;
        };
        let prefix_left = after.trim_start().starts_with("of your");
        let window = if prefix_left {
            words(after).or_else(|| words(before))
        } else {
            words(before).or_else(|| words(after))
        };
        if let Some(window) = window {
            limits.push(ProviderLimit::new(
                provider,
                window,
                if usage == "used" {
                    value
                } else {
                    100.0 - value
                },
                "pty",
                Utc::now(),
                None,
            ));
        }
    }
    limits
}

const SESSION_TAIL: u64 = 64 * 1024;

fn latest_session(dir: &Path) -> Option<(SystemTime, PathBuf)> {
    let mut pending = vec![(dir.to_owned(), 0)];
    let (mut seen, mut latest) = (0, None);
    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > 20_000 {
                return latest;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() && depth < 8 {
                pending.push((path, depth + 1));
            } else if kind.is_file()
                && path.extension().is_some_and(|ext| ext == "jsonl")
                && let Ok(modified) = entry.metadata().and_then(|meta| meta.modified())
                && latest.as_ref().is_none_or(|(time, _)| modified > *time)
            {
                latest = Some((modified, path));
            }
        }
    }
    latest
}

fn read_session(dir: &Path, limits: &mut Limits) {
    let Some((modified, path)) = latest_session(dir) else {
        return;
    };
    let Ok(mut file) = File::open(path) else {
        return;
    };
    let Ok(size) = file.metadata().map(|meta| meta.len()) else {
        return;
    };
    let offset = size.saturating_sub(SESSION_TAIL);
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return;
    }
    let mut bytes = Vec::new();
    if file.take(SESSION_TAIL).read_to_end(&mut bytes).is_err() {
        return;
    }
    let mut found = std::collections::HashSet::new();
    for line in bytes.split(|byte| *byte == b'\n').rev() {
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if event["type"] != "token_count"
            && event["type"] != "rate_limits"
            && event["payload"]["type"] != "token_count"
            && event["payload"]["type"] != "rate_limits"
            && event["rate_limits"].is_null()
        {
            continue;
        }
        let observed = event["timestamp"]
            .as_str()
            .and_then(|ts| ts.parse().ok())
            .unwrap_or_else(|| DateTime::<Utc>::from(modified));
        let payload = event.get("payload").unwrap_or(&event);
        let rate = payload.get("rate_limits").unwrap_or(payload);
        for (key, window) in [("primary", "5h"), ("secondary", "weekly")] {
            if let Some(used) = rate[key]["used_percent"].as_f64()
                && found.insert(window)
            {
                let resets = &rate[key]["resets_at"];
                let resets = resets
                    .as_i64()
                    .and_then(|ts| DateTime::from_timestamp(ts, 0))
                    .or_else(|| resets.as_str().and_then(|ts| ts.parse().ok()));
                record(
                    limits,
                    ProviderLimit::new("codex", window, used, "session", observed, resets),
                );
            }
        }
        let info = payload.get("info").unwrap_or(payload);
        if let (Some(total), Some(window)) = (
            info["total_token_usage"]["total_tokens"].as_f64(),
            info["model_context_window"].as_f64(),
        ) && window > 0.0
            && found.insert("context")
        {
            record(
                limits,
                ProviderLimit::new(
                    "codex",
                    "context",
                    total / window * 100.0,
                    "session",
                    observed,
                    None,
                ),
            );
        }
        if found.len() == 3 {
            break;
        }
    }
}

#[derive(Serialize)]
pub(super) struct ContextBudget {
    team_id: Option<String>,
    target: String,
    profile: String,
    generation: u32,
    estimated_tokens: Option<usize>,
    context_pack_tokens_estimated: usize,
    context_rebirth_ratio: f64,
    rebirth_threshold_tokens: usize,
    remaining_percent: Option<f64>,
}

impl ContextBudget {
    pub(super) fn new(
        team: Option<&str>,
        target: &str,
        profile: &str,
        generation: u32,
        path: Option<&Path>,
        budget: usize,
        ratio: f64,
    ) -> Self {
        let estimated_tokens = path
            .and_then(|path| fs::read_to_string(path).ok())
            .map(|text| text.chars().count().div_ceil(4));
        let remaining_percent = estimated_tokens
            .filter(|_| budget > 0)
            .map(|tokens| (100.0 - 100.0 * tokens as f64 / budget as f64).max(0.0));
        Self {
            team_id: team.map(str::to_owned),
            target: target.into(),
            profile: profile.into(),
            generation,
            estimated_tokens,
            context_pack_tokens_estimated: budget,
            context_rebirth_ratio: ratio,
            rebirth_threshold_tokens: (budget as f64 * ratio).ceil() as usize,
            remaining_percent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observes_split_and_ansi_decorated_warnings() {
        let hub = UsageHub::default();
        let mut observer = PtyObserver::default();
        for part in [
            "\x1b[32mweekly limit: 2",
            "5% left\x1b[0m\r\nless than 50%",
            " of your 5h limit left\n85% context left",
        ] {
            observer.feed(&hub, "codex", part);
        }
        let limits = hub.0.lock().unwrap();
        for (window, remaining) in [("weekly", 25.0), ("5h", 50.0), ("context", 85.0)] {
            assert_eq!(
                limits[&("codex".into(), window)].remaining_percent,
                remaining
            );
        }
        assert_eq!(
            parse_pty("codex", "context left: 63%")[0].remaining_percent,
            63.0
        );
    }

    #[test]
    fn reads_bounded_session_tail_and_estimates_context_budget() {
        use std::io::Write;
        let fixture = tempfile::tempdir().unwrap();
        let mut session = File::create(fixture.path().join("session.jsonl")).unwrap();
        session
            .write_all(&vec![b' '; SESSION_TAIL as usize])
            .unwrap();
        writeln!(
            session,
            "\n{}",
            json!({"type":"event_msg", "payload":{"type":"token_count",
            "info":{"total_token_usage":{"total_tokens":20},"model_context_window":100},
            "rate_limits":{"primary":{"used_percent":50,"resets_at":1_800_000_000},
                "secondary":{"used_percent":75}}}})
        )
        .unwrap();
        writeln!(session, "{{\"truncated\":").unwrap();
        let mut limits = Limits::new();
        read_session(fixture.path(), &mut limits);
        assert_eq!(limits[&("codex".into(), "5h")].remaining_percent, 50.0);
        assert_eq!(limits[&("codex".into(), "weekly")].remaining_percent, 25.0);
        assert_eq!(limits[&("codex".into(), "context")].remaining_percent, 80.0);
        let context = fixture.path().join("context.md");
        fs::write(&context, "東京 work").unwrap();
        let budget = ContextBudget::new(None, "target", "profile", 1, Some(&context), 10, 0.8);
        assert_eq!(budget.estimated_tokens, Some(2));
        assert_eq!(budget.remaining_percent, Some(80.0));
        assert_eq!(budget.rebirth_threshold_tokens, 8);
    }
}
