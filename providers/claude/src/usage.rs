//! Pure, I/O-free parsing of Claude Code plan limits and per-model token usage
//! (`kumikit:usage@0.1.0`, ADR 0035).

use std::collections::HashMap;

use serde_json::Value;

/// Web page where a Claude subscriber can view their account usage.
pub const CLAUDE_ACCOUNT_URL: &str = "https://claude.ai/settings/usage";

/// One plan limit window in Kumikit's vocabulary.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct LimitWindow {
    /// Stable id within the provider (`five-hour`, `weekly`, `weekly-opus`, …).
    pub id: String,
    /// Display label ("5 hours", "Weekly", "Weekly · Opus").
    pub label: String,
    /// Optional group heading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Share used, 0–100.
    pub used_percent: f32,
    /// RFC 3339 reset timestamp, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// Optional model scope (`opus`, `sonnet`, `haiku`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Snapshot of the account's plan limits.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Limits {
    /// Plan name ("Pro", "Max", "Team", "Enterprise"), if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Account identifier (e.g. email), if reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Account usage web page (`https` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_url: Option<String>,
    /// Windows in display order.
    pub windows: Vec<LimitWindow>,
}

/// Per-model token usage for a turn.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ModelUsage {
    /// Model id.
    pub model: String,
    /// Input tokens, including cache creation and cache read tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Portion of `input_tokens` read from cache.
    pub cached_input_tokens: u64,
    /// Cost in US dollars, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
}

/// Account metadata optionally discovered during `initialize` or `get_usage`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountInfo {
    /// Plan display name ("Pro", "Max", …).
    pub plan: Option<String>,
    /// Account email or identifier.
    pub account: Option<String>,
}

/// Outcome of parsing the fallback `claude -p /usage --output-format json` output.
#[derive(Debug, Clone, PartialEq)]
pub enum CliUsageOutcome {
    /// Parsed at least one plan limit window.
    Found(Limits),
    /// The CLI ran cleanly and reported a non-subscription / API-key cost summary.
    NoSubscription,
    /// The output was invalid, errored, or ran a model turn.
    Unavailable,
}

/// Formats a non-negative Unix timestamp in seconds as RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn unix_secs_to_iso(secs: i64) -> Option<String> {
    if secs < 0 {
        return None;
    }
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    Some(format!(
        "{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z"
    ))
}

fn clean_text(v: &Value, max: usize) -> Option<String> {
    let s = v.as_str()?.trim();
    if s.is_empty() || s.chars().any(char::is_control) {
        return None;
    }
    Some(s.chars().take(max).collect())
}

/// Normalizes a Claude subscription plan identifier (`pro`, `max`, `claude_max`, …).
pub fn normalize_plan(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    let stripped = lower
        .strip_prefix("claude_")
        .or_else(|| lower.strip_prefix("claude "))
        .unwrap_or(&lower);
    let head = stripped
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|s| !s.is_empty())?;
    let name = match head {
        "free" => "Free",
        "pro" => "Pro",
        "max" => "Max",
        "team" => "Team",
        "enterprise" => "Enterprise",
        "edu" => "Edu",
        _ => return None,
    };
    Some(name.to_owned())
}

/// Extracts optional plan and email from a Claude Code `initialize` or `get_usage` response.
pub fn parse_account_info(resp: &Value) -> Option<AccountInfo> {
    let acct = if resp["account"].is_object() {
        &resp["account"]
    } else {
        resp
    };
    let plan = resp["subscription_type"]
        .as_str()
        .or_else(|| resp["subscriptionType"].as_str())
        .or_else(|| resp["plan"].as_str())
        .or_else(|| acct["subscription_type"].as_str())
        .or_else(|| acct["subscriptionType"].as_str())
        .or_else(|| acct["plan"].as_str())
        .and_then(normalize_plan);
    let account = clean_text(&acct["email"], 120)
        .or_else(|| clean_text(&resp["email"], 120))
        .or_else(|| clean_text(&acct["account"], 120));
    if plan.is_none() && account.is_none() {
        None
    } else {
        Some(AccountInfo { plan, account })
    }
}

/// Extracts a reset timestamp (Unix seconds or RFC 3339 string) from a rate-limit object.
pub fn parse_reset(v: &Value) -> Option<String> {
    v["resetsAt"]
        .as_i64()
        .or_else(|| v["resets_at"].as_i64())
        .and_then(unix_secs_to_iso)
        .or_else(|| {
            v["resetsAt"]
                .as_str()
                .or_else(|| v["resets_at"].as_str())
                .map(str::trim)
                .filter(|s| {
                    s.len() >= 19
                        && s.len() <= 40
                        && s.as_bytes().get(4) == Some(&b'-')
                        && s.chars().all(|c| {
                            c.is_ascii_digit() || matches!(c, '-' | ':' | '.' | 'T' | 'Z' | '+')
                        })
                })
                .map(str::to_owned)
        })
}

fn title_case(s: &str) -> String {
    let mut out = String::new();
    for (i, word) in s.split(['_', '-']).filter(|w| !w.is_empty()).enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

fn map_window_type(kind: &str) -> (String, String, Option<String>) {
    match kind {
        "five_hour" => ("five-hour".into(), "5 hours".into(), None),
        "seven_day" | "weekly_all" => ("weekly".into(), "Weekly".into(), None),
        "seven_day_opus" => (
            "weekly-opus".into(),
            "Weekly · Opus".into(),
            Some("opus".into()),
        ),
        "seven_day_sonnet" => (
            "weekly-sonnet".into(),
            "Weekly · Sonnet".into(),
            Some("sonnet".into()),
        ),
        "seven_day_haiku" => (
            "weekly-haiku".into(),
            "Weekly · Haiku".into(),
            Some("haiku".into()),
        ),
        "seven_day_oauth_apps" => (
            "weekly-oauth-apps".into(),
            "Weekly · OAuth apps".into(),
            None,
        ),
        "overage" | "extra_usage" => ("overage".into(), "Extra usage".into(), None),
        other => {
            if let Some(rest) = other.strip_prefix("seven_day_") {
                let id = format!("weekly-{}", rest.replace('_', "-"));
                let label = format!("Weekly · {}", title_case(rest));
                (id, label, None)
            } else {
                let id = other.replace('_', "-");
                (id, title_case(other), None)
            }
        }
    }
}

fn window_rank(id: &str) -> u8 {
    match id {
        "five-hour" => 0,
        "weekly" => 1,
        "weekly-opus" => 2,
        "weekly-sonnet" => 3,
        "weekly-haiku" => 4,
        "weekly-oauth-apps" => 5,
        "overage" => 6,
        _ => 7,
    }
}

/// Sorts Claude limit windows into canonical display order.
pub fn order_windows(windows: &mut [LimitWindow]) {
    windows.sort_by(|a, b| (window_rank(&a.id), &a.id).cmp(&(window_rank(&b.id), &b.id)));
}

/// Converts a `utilization` value to a percentage in `0.0..=100.0`.
///
/// When `is_fraction` is true (as in `rate_limit_event`), values in `0..=1` are scaled by
/// 100; values already `> 1` are treated as percentages and clamped to 100.
fn utilization_to_percent(v: &Value, is_fraction: bool) -> Option<f32> {
    let raw = v.as_f64().filter(|n| n.is_finite() && *n >= 0.0)?;
    let pct = if is_fraction && raw <= 1.0 {
        raw * 100.0
    } else {
        raw
    };
    Some(pct.clamp(0.0, 100.0) as f32)
}

/// Parses one `rate_limit_event`'s `rate_limit_info` object into a [`LimitWindow`].
///
/// Returns `None` when the event carries neither a usable `utilization` nor a `rejected`
/// status (so events without percentage data do not emit a misleading 0% bar).
pub fn parse_rate_limit_window(info: &Value) -> Option<LimitWindow> {
    if !info.is_object() {
        return None;
    }
    let kind = info["rateLimitType"]
        .as_str()
        .or_else(|| info["rate_limit_type"].as_str())
        .unwrap_or("five_hour");
    let rejected = info["status"].as_str() == Some("rejected");
    let used_percent =
        utilization_to_percent(&info["utilization"], true).or_else(|| rejected.then_some(100.0))?;
    let (id, label, model) = map_window_type(kind);
    Some(LimitWindow {
        id,
        label,
        group: None,
        used_percent,
        resets_at: parse_reset(info),
        model,
    })
}

/// Builds a [`Limits`] snapshot from the session's remembered windows and account info.
pub fn build_limits_snapshot(
    windows: &HashMap<String, LimitWindow>,
    account: Option<&AccountInfo>,
) -> Option<Limits> {
    if windows.is_empty() {
        return None;
    }
    let mut list: Vec<LimitWindow> = windows.values().cloned().collect();
    order_windows(&mut list);
    Some(Limits {
        plan: account.and_then(|a| a.plan.clone()),
        account: account.and_then(|a| a.account.clone()),
        account_url: Some(CLAUDE_ACCOUNT_URL.into()),
        windows: list,
    })
}

/// Parses per-model token usage from a Claude Code `result` line.
///
/// Prefers `model_usage_since_last_result` (which covers only the finished turn in
/// multi-turn sessions) and falls back to `modelUsage`.
pub fn parse_model_usage(result_msg: &Value) -> Vec<ModelUsage> {
    let map = result_msg["model_usage_since_last_result"]
        .as_object()
        .filter(|m| !m.is_empty())
        .or_else(|| {
            result_msg["modelUsage"]
                .as_object()
                .filter(|m| !m.is_empty())
        });
    let Some(map) = map else {
        return Vec::new();
    };
    let mut out: Vec<ModelUsage> = map
        .iter()
        .filter_map(|(model, entry)| {
            if model.trim().is_empty() || !entry.is_object() {
                return None;
            }
            let base_in = entry["inputTokens"]
                .as_u64()
                .or_else(|| entry["input_tokens"].as_u64())
                .unwrap_or(0);
            let cache_create = entry["cacheCreationInputTokens"]
                .as_u64()
                .or_else(|| entry["cache_creation_input_tokens"].as_u64())
                .unwrap_or(0);
            let cache_read = entry["cacheReadInputTokens"]
                .as_u64()
                .or_else(|| entry["cache_read_input_tokens"].as_u64())
                .unwrap_or(0);
            let output_tokens = entry["outputTokens"]
                .as_u64()
                .or_else(|| entry["output_tokens"].as_u64())
                .unwrap_or(0);
            let cost = entry["costUSD"]
                .as_f64()
                .or_else(|| entry["cost_usd"].as_f64())
                .filter(|c| c.is_finite() && *c >= 0.0);
            Some(ModelUsage {
                model: model.clone(),
                input_tokens: base_in
                    .saturating_add(cache_create)
                    .saturating_add(cache_read),
                output_tokens,
                cached_input_tokens: cache_read,
                cost,
            })
        })
        .collect();
    out.sort_by(|a, b| a.model.cmp(&b.model));
    out
}

/// Parses Claude Code's `get_usage` control response payload into [`Limits`].
///
/// Accepts both the `/api/oauth/usage`-shaped object (`rate_limits.five_hour.utilization`
/// on a 0–100 scale, `limits[]` array with `percent`, `extra_usage`) and the
/// `SDKRateLimitInfo`-shaped entries (`utilization` on a 0–1 scale, `resetsAt`, `status`).
pub fn parse_get_usage_response(
    resp: &Value,
    fallback_account: Option<&AccountInfo>,
) -> Option<Limits> {
    if !resp.is_object() {
        return None;
    }
    let mut by_id: HashMap<String, LimitWindow> = HashMap::new();
    let container = if resp["rate_limits"].is_object() || resp["rate_limits"].is_array() {
        &resp["rate_limits"]
    } else if resp["rateLimits"].is_object() || resp["rateLimits"].is_array() {
        &resp["rateLimits"]
    } else {
        resp
    };

    if let Some(arr) = container.as_array() {
        for item in arr.iter().take(32) {
            if let Some(w) = parse_rate_limit_window(item) {
                by_id.insert(w.id.clone(), w);
            }
        }
    } else if let Some(obj) = container.as_object() {
        for (key, entry) in obj {
            if !entry.is_object() {
                continue;
            }
            if key == "extra_usage" {
                if entry["is_enabled"] == Value::Bool(true)
                    && let Some(pct) = utilization_to_percent(&entry["utilization"], false)
                {
                    let (id, label, model) = map_window_type("overage");
                    by_id.insert(
                        id.clone(),
                        LimitWindow {
                            id,
                            label,
                            group: None,
                            used_percent: pct,
                            resets_at: parse_reset(entry),
                            model,
                        },
                    );
                }
                continue;
            }
            if !matches!(key.as_str(), "five_hour" | "seven_day" | "overage")
                && !key.starts_with("seven_day_")
            {
                continue;
            }
            // SDKRateLimitInfo entries carry `status`, `rateLimitType` or `resetsAt` and
            // report utilization on a 0–1 scale; `/api/oauth/usage` entries report 0–100.
            let is_fraction = entry.get("status").is_some()
                || entry.get("rateLimitType").is_some()
                || entry.get("resetsAt").is_some();
            let used_percent = entry
                .get("percent")
                .and_then(|v| utilization_to_percent(v, false))
                .or_else(|| utilization_to_percent(&entry["utilization"], is_fraction))
                .or_else(|| (entry["status"].as_str() == Some("rejected")).then_some(100.0));
            let Some(used_percent) = used_percent else {
                continue;
            };
            let (id, label, model) = map_window_type(key);
            by_id.insert(
                id.clone(),
                LimitWindow {
                    id,
                    label,
                    group: None,
                    used_percent,
                    resets_at: parse_reset(entry),
                    model,
                },
            );
        }
    }

    // Newer responses also include a `limits` array alongside or instead of keyed objects.
    let limits_arr = resp["limits"]
        .as_array()
        .or_else(|| container["limits"].as_array());
    if let Some(items) = limits_arr {
        for item in items.iter().take(16) {
            if item["is_active"] == Value::Bool(false) {
                continue;
            }
            let Some(used_percent) = utilization_to_percent(&item["percent"], false) else {
                continue;
            };
            let (id, label, model) = match item["kind"].as_str() {
                Some("five_hour") => ("five-hour".into(), "5 hours".into(), None),
                Some("weekly_all") => ("weekly".into(), "Weekly".into(), None),
                Some("weekly_scoped") => {
                    let Some(name) = clean_text(&item["scope"]["model"]["display_name"], 64) else {
                        continue;
                    };
                    let slug = name.to_ascii_lowercase().replace(' ', "-");
                    let model_scope = slug.split('-').next().map(str::to_owned);
                    (
                        format!("weekly-{slug}"),
                        format!("Weekly · {name}"),
                        model_scope,
                    )
                }
                _ => continue,
            };
            by_id.entry(id.clone()).or_insert(LimitWindow {
                id,
                label,
                group: None,
                used_percent,
                resets_at: parse_reset(item),
                model,
            });
        }
    }

    if resp["extra_usage"]["is_enabled"] == Value::Bool(true)
        && let Some(pct) = utilization_to_percent(&resp["extra_usage"]["utilization"], false)
    {
        let (id, label, model) = map_window_type("overage");
        by_id.entry(id.clone()).or_insert(LimitWindow {
            id,
            label,
            group: None,
            used_percent: pct,
            resets_at: parse_reset(&resp["extra_usage"]),
            model,
        });
    }

    if by_id.is_empty() {
        return None;
    }

    let parsed_acct = parse_account_info(resp);
    let plan = parsed_acct
        .as_ref()
        .and_then(|a| a.plan.clone())
        .or_else(|| fallback_account.and_then(|a| a.plan.clone()));
    let account = parsed_acct
        .as_ref()
        .and_then(|a| a.account.clone())
        .or_else(|| fallback_account.and_then(|a| a.account.clone()));
    let mut windows: Vec<LimitWindow> = by_id.into_values().collect();
    order_windows(&mut windows);

    Some(Limits {
        plan,
        account,
        account_url: Some(CLAUDE_ACCOUNT_URL.into()),
        windows,
    })
}

fn parse_cli_plan_line(line: &str) -> Option<String> {
    let lower = line.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("plan:") {
        return normalize_plan(rest);
    }
    if lower.contains("using your") && lower.contains("subscription") {
        let words: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        for pair in words.windows(2) {
            if pair[0] == "claude"
                && let Some(plan) = normalize_plan(pair[1])
            {
                return Some(plan);
            }
        }
    }
    None
}

fn parse_cli_window_line(line: &str) -> Option<LimitWindow> {
    let (title, rest) = line.trim().split_once(": ")?;
    let (pct_str, _after) = rest.split_once("% used")?;
    let pct = pct_str.trim().parse::<f64>().ok()?;
    if !pct.is_finite() || pct < 0.0 {
        return None;
    }
    let used_percent = pct.clamp(0.0, 100.0) as f32;
    let (id, label, model) = match title {
        "Current session" => ("five-hour".into(), "5 hours".into(), None),
        "Current week (all models)" => ("weekly".into(), "Weekly".into(), None),
        other => {
            let scoped = other.strip_prefix("Current week (")?.strip_suffix(')')?;
            let model_name = scoped.trim_end_matches(" only").trim();
            if model_name.is_empty() {
                return None;
            }
            let lower = model_name.to_ascii_lowercase();
            let scope = match lower.as_str() {
                "opus" | "sonnet" | "haiku" => Some(lower.clone()),
                _ => None,
            };
            (
                format!("weekly-{}", lower.replace(' ', "-")),
                format!("Weekly · {model_name}"),
                scope,
            )
        }
    };
    Some(LimitWindow {
        id,
        label,
        group: None,
        used_percent,
        resets_at: None,
        model,
    })
}

/// Parses the JSON output of fallback `claude -p /usage --output-format json`.
///
/// Refuses any response where a model turn ran (`num_turns > 0` or `total_cost_usd > 0`).
pub fn parse_cli_usage_json(stdout: &[u8]) -> CliUsageOutcome {
    let Ok(v) = serde_json::from_slice::<Value>(stdout) else {
        return CliUsageOutcome::Unavailable;
    };
    if v["is_error"] == Value::Bool(true) {
        return CliUsageOutcome::Unavailable;
    }
    if v["num_turns"].as_u64().is_some_and(|n| n > 0)
        || v["total_cost_usd"].as_f64().is_some_and(|c| c > 0.0)
    {
        return CliUsageOutcome::Unavailable;
    }
    let text = v["result"].as_str().unwrap_or_default();
    let mut windows: Vec<LimitWindow> = text.lines().filter_map(parse_cli_window_line).collect();
    if !windows.is_empty() {
        order_windows(&mut windows);
        let plan = text.lines().find_map(parse_cli_plan_line);
        return CliUsageOutcome::Found(Limits {
            plan,
            account: None,
            account_url: Some(CLAUDE_ACCOUNT_URL.into()),
            windows,
        });
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("total cost") && !lower.contains("using your subscription") {
        return CliUsageOutcome::NoSubscription;
    }
    CliUsageOutcome::Unavailable
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn maps_rate_limit_events_for_all_window_types() {
        let five_h = parse_rate_limit_window(&json!({
            "status": "allowed",
            "rateLimitType": "five_hour",
            "utilization": 0.26,
            "resetsAt": 1_735_689_600
        }))
        .unwrap();
        assert_eq!(five_h.id, "five-hour");
        assert_eq!(five_h.label, "5 hours");
        assert!((five_h.used_percent - 26.0).abs() < 0.01);
        assert_eq!(five_h.resets_at.as_deref(), Some("2025-01-01T00:00:00Z"));
        assert_eq!(five_h.model, None);

        let opus = parse_rate_limit_window(&json!({
            "status": "allowed_warning",
            "rateLimitType": "seven_day_opus",
            "utilization": 0.84,
            "resetsAt": "2025-01-05T12:00:00Z"
        }))
        .unwrap();
        assert_eq!(opus.id, "weekly-opus");
        assert_eq!(opus.label, "Weekly · Opus");
        assert_eq!(opus.model.as_deref(), Some("opus"));
        assert!((opus.used_percent - 84.0).abs() < 0.01);

        let sonnet = parse_rate_limit_window(&json!({
            "status": "allowed",
            "rateLimitType": "seven_day_sonnet",
            "utilization": 0.15
        }))
        .unwrap();
        assert_eq!(sonnet.id, "weekly-sonnet");
        assert_eq!(sonnet.model.as_deref(), Some("sonnet"));

        // Rejected without utilization defaults to 100%.
        let rejected = parse_rate_limit_window(&json!({
            "status": "rejected",
            "rateLimitType": "seven_day",
            "resetsAt": 1_735_689_600
        }))
        .unwrap();
        assert_eq!(rejected.id, "weekly");
        assert_eq!(rejected.used_percent, 100.0);

        // Allowed without utilization produces nothing.
        assert!(
            parse_rate_limit_window(&json!({
                "status": "allowed_warning",
                "resetsAt": 1_735_689_600
            }))
            .is_none()
        );
    }

    #[test]
    fn parses_model_usage_preferring_since_last_result() {
        let result = json!({
            "type": "result",
            "modelUsage": {
                "claude-opus-4-6": {
                    "inputTokens": 9999,
                    "outputTokens": 9999,
                    "cacheReadInputTokens": 0,
                    "cacheCreationInputTokens": 0,
                    "costUSD": 9.99
                }
            },
            "model_usage_since_last_result": {
                "claude-opus-4-6": {
                    "inputTokens": 100,
                    "cacheCreationInputTokens": 50,
                    "cacheReadInputTokens": 200,
                    "outputTokens": 80,
                    "costUSD": 0.05
                },
                "claude-haiku-4-5": {
                    "inputTokens": 40,
                    "cacheCreationInputTokens": 0,
                    "cacheReadInputTokens": 10,
                    "outputTokens": 20,
                    "costUSD": 0.001
                }
            }
        });
        let rows = parse_model_usage(&result);
        assert_eq!(rows.len(), 2);
        // Sorted by model name.
        assert_eq!(rows[0].model, "claude-haiku-4-5");
        assert_eq!(rows[0].input_tokens, 50);
        assert_eq!(rows[0].cached_input_tokens, 10);
        assert_eq!(rows[0].output_tokens, 20);
        assert_eq!(rows[0].cost, Some(0.001));

        assert_eq!(rows[1].model, "claude-opus-4-6");
        assert_eq!(rows[1].input_tokens, 350);
        assert_eq!(rows[1].cached_input_tokens, 200);
        assert_eq!(rows[1].output_tokens, 80);
        assert_eq!(rows[1].cost, Some(0.05));
    }

    #[test]
    fn parses_get_usage_oauth_and_sdk_shapes() {
        let oauth_shape = json!({
            "subscription_type": "max",
            "email": "user@example.com",
            "rate_limits": {
                "seven_day": { "utilization": 48.0, "resets_at": "2026-12-01T00:00:00Z" },
                "five_hour": { "utilization": 26.0, "resets_at": "2026-11-28T18:00:00Z" },
                "seven_day_opus": { "utilization": 12.5, "resets_at": "2026-12-01T00:00:00Z" }
            }
        });
        let limits = parse_get_usage_response(&oauth_shape, None).unwrap();
        assert_eq!(limits.plan.as_deref(), Some("Max"));
        assert_eq!(limits.account.as_deref(), Some("user@example.com"));
        assert_eq!(limits.account_url.as_deref(), Some(CLAUDE_ACCOUNT_URL));
        assert_eq!(limits.windows.len(), 3);
        assert_eq!(limits.windows[0].id, "five-hour");
        assert_eq!(limits.windows[0].used_percent, 26.0);
        assert_eq!(limits.windows[1].id, "weekly");
        assert_eq!(limits.windows[1].used_percent, 48.0);
        assert_eq!(limits.windows[2].id, "weekly-opus");
        assert_eq!(limits.windows[2].model.as_deref(), Some("opus"));

        let sdk_shape = json!({
            "subscriptionType": "claude_pro",
            "rate_limits": {
                "five_hour": { "status": "allowed", "utilization": 0.35, "resetsAt": 1_735_689_600 }
            }
        });
        let limits = parse_get_usage_response(&sdk_shape, None).unwrap();
        assert_eq!(limits.plan.as_deref(), Some("Pro"));
        assert_eq!(limits.windows.len(), 1);
        assert!((limits.windows[0].used_percent - 35.0).abs() < 0.01);
        assert_eq!(
            limits.windows[0].resets_at.as_deref(),
            Some("2025-01-01T00:00:00Z")
        );
    }

    #[test]
    fn parses_cli_usage_fallback_and_refuses_billed_turns() {
        let ok = json!({
            "is_error": false,
            "num_turns": 0,
            "total_cost_usd": 0.0,
            "result": "Plan: Claude Max\nCurrent session: 26% used · resets 3pm\nCurrent week (all models): 48% used · resets Dec 1\nCurrent week (Sonnet only): 14% used · resets Dec 1"
        });
        let CliUsageOutcome::Found(limits) = parse_cli_usage_json(ok.to_string().as_bytes()) else {
            panic!("expected Found");
        };
        assert_eq!(limits.plan.as_deref(), Some("Max"));
        assert_eq!(limits.windows.len(), 3);
        assert_eq!(limits.windows[0].id, "five-hour");
        assert_eq!(limits.windows[0].used_percent, 26.0);
        assert_eq!(limits.windows[1].id, "weekly");
        assert_eq!(limits.windows[2].id, "weekly-sonnet");
        assert_eq!(limits.windows[2].model.as_deref(), Some("sonnet"));

        let ran_turn = json!({
            "is_error": false,
            "num_turns": 1,
            "total_cost_usd": 0.01,
            "result": "Current session: 26% used"
        });
        assert_eq!(
            parse_cli_usage_json(ran_turn.to_string().as_bytes()),
            CliUsageOutcome::Unavailable
        );

        let api_key = json!({
            "is_error": false,
            "num_turns": 0,
            "total_cost_usd": 0.0,
            "result": "Total cost: $0.00"
        });
        assert_eq!(
            parse_cli_usage_json(api_key.to_string().as_bytes()),
            CliUsageOutcome::NoSubscription
        );
    }
}
