//! Pure, I/O-free parsing of Codex account info, plan limits (`account/rateLimits/read`
//! and `account/rateLimits/updated`), and per-turn token usage (`thread/tokenUsage/updated`)
//! (`kumikit:usage@0.1.0`, ADR 0035).

use std::collections::BTreeMap;

use serde_json::Value;

/// Web page where a Codex subscriber can view their account usage.
pub const CODEX_ACCOUNT_URL: &str = "https://chatgpt.com/codex/settings/usage";

/// One plan limit window in Kumikit's vocabulary.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct LimitWindow {
    /// Stable id within the provider (`five-hour`, `weekly`, `monthly`, …).
    pub id: String,
    /// Display label ("5 hours", "Weekly", …).
    pub label: String,
    /// Optional group heading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Share used, 0–100.
    pub used_percent: f32,
    /// RFC 3339 reset timestamp, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// Optional model scope (`normalModelSlug`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Snapshot of the account's plan limits.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Limits {
    /// Plan name ("Plus", "Pro", "Team", "Enterprise", …), if known.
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
    /// Input tokens, including cached input.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Portion of `input_tokens` read from cache.
    pub cached_input_tokens: u64,
    /// Cost in US dollars, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
}

/// Account metadata discovered via `account/read`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountInfo {
    /// Plan display name ("Free", "Plus", "Pro", …).
    pub plan: Option<String>,
    /// Account email or identifier.
    pub account: Option<String>,
    /// Whether the account uses an API key (no ChatGPT subscription plan limits).
    pub is_api_key: bool,
}

/// Sign-in state parsed from `account/read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountStatus {
    /// Signed in (ChatGPT subscription, API key, Bedrock, or GCP).
    SignedIn(AccountInfo),
    /// Signed out (`account` is null and `requiresOpenaiAuth` is true).
    SignedOut,
}

/// Raw cumulative token counters from `thread/tokenUsage/updated`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    /// Total input tokens (includes cached input tokens).
    pub input_tokens: u64,
    /// Portion of input tokens served from cache.
    pub cached_input_tokens: u64,
    /// Total output tokens (includes reasoning output tokens).
    pub output_tokens: u64,
}

impl TokenCounts {
    /// Parses a `TokenUsageBreakdown` JSON object.
    pub fn from_breakdown(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        Some(Self {
            input_tokens: v["inputTokens"].as_u64().unwrap_or(0),
            cached_input_tokens: v["cachedInputTokens"].as_u64().unwrap_or(0),
            output_tokens: v["outputTokens"].as_u64().unwrap_or(0),
        })
    }

    /// Computes per-turn usage relative to a pre-turn baseline.
    pub fn delta_since(self, baseline: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_sub(baseline.input_tokens),
            cached_input_tokens: self
                .cached_input_tokens
                .saturating_sub(baseline.cached_input_tokens),
            output_tokens: self.output_tokens.saturating_sub(baseline.output_tokens),
        }
    }

    /// Whether all counters are zero.
    pub fn is_zero(self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0 && self.cached_input_tokens == 0
    }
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

/// Normalizes a Codex `PlanType` identifier (`free`, `plus`, `pro`, `team`, `enterprise`, …).
pub fn normalize_plan(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    let name = match lower.as_str() {
        "free" => "Free",
        "go" => "Go",
        "plus" => "Plus",
        "pro" => "Pro",
        "prolite" => "Pro Lite",
        "promax" => "Pro Max",
        "team" => "Team",
        "business" | "self_serve_business_prolite" | "self_serve_business_usage_based" => {
            "Business"
        }
        "enterprise" | "ent26" | "enterprise_cbp_automation" | "enterprise_cbp_usage_based" => {
            "Enterprise"
        }
        "edu" | "edu_plus" | "edu_pro" => "Edu",
        "sci" | "sci_plus" => "Science",
        _ => return None,
    };
    Some(name.to_owned())
}

/// Parses `account/read` (`GetAccountResponse`).
pub fn parse_account_response(resp: &Value) -> AccountStatus {
    let requires_auth = resp["requiresOpenaiAuth"].as_bool().unwrap_or(true);
    let acct = &resp["account"];
    if acct.is_null() {
        if requires_auth {
            return AccountStatus::SignedOut;
        }
        return AccountStatus::SignedIn(AccountInfo::default());
    }
    let kind = acct["type"].as_str().unwrap_or_default();
    let is_api_key = kind == "apiKey";
    let plan = acct["planType"].as_str().and_then(normalize_plan);
    let account = clean_text(&acct["email"], 120);
    AccountStatus::SignedIn(AccountInfo {
        plan,
        account,
        is_api_key,
    })
}

/// Maps a Codex `RateLimitWindow.windowDurationMins` value to a stable id and display label.
pub fn format_window_label(
    mins: Option<i64>,
    fallback_id: &str,
    fallback_label: &str,
) -> (String, String) {
    match mins {
        Some(300) => ("five-hour".into(), "5 hours".into()),
        Some(1_440) => ("daily".into(), "Daily".into()),
        Some(10_080) => ("weekly".into(), "Weekly".into()),
        Some(43_200) => ("monthly".into(), "Monthly".into()),
        Some(m) if m > 0 && m % 10_080 == 0 => {
            let w = m / 10_080;
            (format!("{w}-week"), format!("{w} weeks"))
        }
        Some(m) if m > 0 && m % 1_440 == 0 => {
            let d = m / 1_440;
            (format!("{d}-day"), format!("{d} days"))
        }
        Some(m) if m > 0 && m % 60 == 0 => {
            let h = m / 60;
            (format!("{h}-hour"), format!("{h} hours"))
        }
        Some(m) if m > 0 => (format!("{m}-min"), format!("{m} min")),
        _ => (fallback_id.to_owned(), fallback_label.to_owned()),
    }
}

fn parse_window(
    v: &Value,
    fallback_id: &str,
    fallback_label: &str,
    id_prefix: Option<&str>,
    group: Option<&str>,
    model: Option<&str>,
) -> Option<LimitWindow> {
    if !v.is_object() {
        return None;
    }
    let raw_pct = v["usedPercent"]
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)?;
    let used_percent = raw_pct.clamp(0.0, 100.0) as f32;
    let mins = v["windowDurationMins"].as_i64();
    let (base_id, base_label) = format_window_label(mins, fallback_id, fallback_label);
    let id = match id_prefix {
        Some(prefix) => format!("{prefix}-{base_id}"),
        None => base_id,
    };
    let resets_at = v["resetsAt"].as_i64().and_then(unix_secs_to_iso);
    Some(LimitWindow {
        id,
        label: base_label,
        group: group.map(str::to_owned),
        used_percent,
        resets_at,
        model: model.map(str::to_owned),
    })
}

fn extract_snapshot_windows(snap: &Value, is_default_bucket: bool) -> Vec<LimitWindow> {
    if !snap.is_object() {
        return Vec::new();
    }
    let limit_id = clean_text(&snap["limitId"], 64);
    let limit_name = clean_text(&snap["limitName"], 64);
    let model = clean_text(&snap["normalModelSlug"], 64);
    let scoped = !is_default_bucket
        && limit_id
            .as_deref()
            .is_some_and(|id| !id.eq_ignore_ascii_case("codex"));
    let id_prefix = if scoped {
        limit_id
            .as_deref()
            .map(|s| s.to_ascii_lowercase().replace('_', "-"))
    } else {
        None
    };
    let group = if scoped {
        limit_name.as_deref().or(limit_id.as_deref())
    } else {
        None
    };
    let mut out = Vec::new();
    if let Some(w) = parse_window(
        &snap["primary"],
        "primary",
        "Primary",
        id_prefix.as_deref(),
        group,
        model.as_deref(),
    ) {
        out.push(w);
    }
    if let Some(w) = parse_window(
        &snap["secondary"],
        "secondary",
        "Secondary",
        id_prefix.as_deref(),
        group,
        model.as_deref(),
    ) {
        out.push(w);
    }
    out
}

fn window_rank(w: &LimitWindow) -> (u8, u8, &str) {
    let scope_rank = u8::from(w.group.is_some() || w.model.is_some());
    let base = w.id.rsplit_once('-').map(|(_, tail)| tail).unwrap_or(&w.id);
    let duration_rank = match w.id.as_str() {
        "five-hour" | "primary" => 0,
        "daily" => 1,
        "weekly" | "secondary" => 2,
        "monthly" => 3,
        _ => match base {
            "hour" => 0,
            "daily" => 1,
            "weekly" => 2,
            "monthly" => 3,
            _ => 4,
        },
    };
    (scope_rank, duration_rank, w.id.as_str())
}

/// Parses a single `RateLimitSnapshot` (e.g. from `account/rateLimits/updated`).
pub fn parse_rate_limit_snapshot(
    snap: &Value,
    fallback_account: Option<&AccountInfo>,
) -> Option<Limits> {
    let mut windows = extract_snapshot_windows(snap, true);
    if windows.is_empty() {
        return None;
    }
    windows.sort_by(|a, b| window_rank(a).cmp(&window_rank(b)));
    let plan = snap["planType"]
        .as_str()
        .and_then(normalize_plan)
        .or_else(|| fallback_account.and_then(|a| a.plan.clone()));
    let account = fallback_account.and_then(|a| a.account.clone());
    Some(Limits {
        plan,
        account,
        account_url: Some(CODEX_ACCOUNT_URL.into()),
        windows,
    })
}

/// Parses `account/rateLimits/read` (`GetAccountRateLimitsResponse`).
pub fn parse_rate_limits_response(
    resp: &Value,
    fallback_account: Option<&AccountInfo>,
) -> Option<Limits> {
    if !resp.is_object() {
        return None;
    }
    let mut by_id: BTreeMap<String, LimitWindow> = BTreeMap::new();
    let mut plan = resp["rateLimits"]["planType"]
        .as_str()
        .and_then(normalize_plan);

    if let Some(buckets) = resp["rateLimitsByLimitId"].as_object()
        && !buckets.is_empty()
    {
        for (key, snap) in buckets {
            if plan.is_none() {
                plan = snap["planType"].as_str().and_then(normalize_plan);
            }
            let is_default = key.eq_ignore_ascii_case("codex");
            for w in extract_snapshot_windows(snap, is_default) {
                by_id.insert(w.id.clone(), w);
            }
        }
    } else {
        for w in extract_snapshot_windows(&resp["rateLimits"], true) {
            by_id.insert(w.id.clone(), w);
        }
    }

    if by_id.is_empty() {
        return None;
    }
    let mut windows: Vec<LimitWindow> = by_id.into_values().collect();
    windows.sort_by(|a, b| window_rank(a).cmp(&window_rank(b)));

    let plan = plan.or_else(|| fallback_account.and_then(|a| a.plan.clone()));
    let account = fallback_account.and_then(|a| a.account.clone());
    Some(Limits {
        plan,
        account,
        account_url: Some(CODEX_ACCOUNT_URL.into()),
        windows,
    })
}

/// Checks whether a `RateLimitSnapshot` indicates a reached usage/rate limit, returning
/// `(reached, earliest_reset_iso, message)`.
pub fn rate_limit_reached(snap: &Value) -> Option<(Option<String>, String)> {
    if !snap.is_object() {
        return None;
    }
    let reached_type = snap["rateLimitReachedType"].as_str();
    let spend_reached = snap["spendControlReached"] == Value::Bool(true);
    let primary_full = snap["primary"]["usedPercent"]
        .as_f64()
        .is_some_and(|p| p >= 100.0);
    let secondary_full = snap["secondary"]["usedPercent"]
        .as_f64()
        .is_some_and(|p| p >= 100.0);

    if reached_type.is_none() && !spend_reached && !primary_full && !secondary_full {
        return None;
    }

    let reset_at = if primary_full {
        snap["primary"]["resetsAt"]
            .as_i64()
            .and_then(unix_secs_to_iso)
    } else if secondary_full {
        snap["secondary"]["resetsAt"]
            .as_i64()
            .and_then(unix_secs_to_iso)
    } else {
        snap["primary"]["resetsAt"]
            .as_i64()
            .or_else(|| snap["secondary"]["resetsAt"].as_i64())
            .and_then(unix_secs_to_iso)
    };

    let message = match reached_type {
        Some("workspace_owner_credits_depleted" | "workspace_member_credits_depleted") => {
            "Codex workspace credits depleted.".to_owned()
        }
        Some("workspace_owner_usage_limit_reached" | "workspace_member_usage_limit_reached") => {
            "Codex workspace usage limit reached.".to_owned()
        }
        _ if spend_reached => "Codex spend limit reached.".to_owned(),
        _ => "Codex usage limit reached.".to_owned(),
    };

    Some((reset_at, message))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_signed_in_and_signed_out_accounts() {
        assert_eq!(
            parse_account_response(&json!({
                "account": null,
                "userId": null,
                "requiresOpenaiAuth": true
            })),
            AccountStatus::SignedOut
        );

        assert_eq!(
            parse_account_response(&json!({
                "account": {
                    "type": "chatgpt",
                    "email": "dev@example.invalid",
                    "planType": "plus",
                    "workspaceName": null
                },
                "requiresOpenaiAuth": true
            })),
            AccountStatus::SignedIn(AccountInfo {
                plan: Some("Plus".into()),
                account: Some("dev@example.invalid".into()),
                is_api_key: false,
            })
        );

        assert_eq!(
            parse_account_response(&json!({
                "account": { "type": "apiKey" },
                "requiresOpenaiAuth": true
            })),
            AccountStatus::SignedIn(AccountInfo {
                plan: None,
                account: None,
                is_api_key: true,
            })
        );
    }

    #[test]
    fn parses_rate_limits_response_with_primary_secondary_and_scoped_buckets() {
        let resp = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "limitId": "codex",
                "limitName": null,
                "normalModelSlug": null,
                "primary": { "usedPercent": 25, "windowDurationMins": 300, "resetsAt": 1_735_689_600 },
                "secondary": { "usedPercent": 60, "windowDurationMins": 10080, "resetsAt": 1_736_294_400 },
                "planType": "pro",
                "rateLimitReachedType": null
            },
            "rateLimitsByLimitId": {
                "codex": {
                    "limitId": "codex",
                    "limitName": null,
                    "normalModelSlug": null,
                    "primary": { "usedPercent": 25, "windowDurationMins": 300, "resetsAt": 1_735_689_600 },
                    "secondary": { "usedPercent": 60, "windowDurationMins": 10080, "resetsAt": 1_736_294_400 },
                    "planType": "pro",
                    "rateLimitReachedType": null
                },
                "codex_spark": {
                    "limitId": "codex_spark",
                    "limitName": "Codex Spark",
                    "normalModelSlug": "gpt-6-spark",
                    "primary": { "usedPercent": 12, "windowDurationMins": 300, "resetsAt": 1_735_689_600 },
                    "secondary": null,
                    "planType": "pro",
                    "rateLimitReachedType": null
                }
            }
        });
        let acct = AccountInfo {
            plan: Some("Pro".into()),
            account: Some("dev@example.invalid".into()),
            is_api_key: false,
        };
        let limits = parse_rate_limits_response(&resp, Some(&acct)).unwrap();
        assert_eq!(limits.plan.as_deref(), Some("Pro"));
        assert_eq!(limits.account.as_deref(), Some("dev@example.invalid"));
        assert_eq!(limits.account_url.as_deref(), Some(CODEX_ACCOUNT_URL));
        assert_eq!(limits.windows.len(), 3);
        assert_eq!(limits.windows[0].id, "five-hour");
        assert_eq!(limits.windows[0].label, "5 hours");
        assert_eq!(limits.windows[0].used_percent, 25.0);
        assert_eq!(
            limits.windows[0].resets_at.as_deref(),
            Some("2025-01-01T00:00:00Z")
        );
        assert_eq!(limits.windows[1].id, "weekly");
        assert_eq!(limits.windows[1].label, "Weekly");
        assert_eq!(limits.windows[1].used_percent, 60.0);
        assert_eq!(limits.windows[2].id, "codex-spark-five-hour");
        assert_eq!(limits.windows[2].group.as_deref(), Some("Codex Spark"));
        assert_eq!(limits.windows[2].model.as_deref(), Some("gpt-6-spark"));
    }

    #[test]
    fn detects_rate_limit_reached_and_token_deltas() {
        let reached = rate_limit_reached(&json!({
            "primary": { "usedPercent": 100, "windowDurationMins": 300, "resetsAt": 1_735_689_600 },
            "rateLimitReachedType": "rate_limit_reached"
        }))
        .unwrap();
        assert_eq!(reached.0.as_deref(), Some("2025-01-01T00:00:00Z"));
        assert!(reached.1.contains("usage limit"));

        assert!(
            rate_limit_reached(&json!({
                "primary": { "usedPercent": 40, "windowDurationMins": 300, "resetsAt": 1_735_689_600 },
                "rateLimitReachedType": null
            }))
            .is_none()
        );

        let base = TokenCounts {
            input_tokens: 15_432,
            cached_input_tokens: 10_624,
            output_tokens: 5,
        };
        let end = TokenCounts {
            input_tokens: 30_897,
            cached_input_tokens: 21_248,
            output_tokens: 11,
        };
        let delta = end.delta_since(base);
        assert_eq!(delta.input_tokens, 15_465);
        assert_eq!(delta.cached_input_tokens, 10_624);
        assert_eq!(delta.output_tokens, 6);
    }
}
