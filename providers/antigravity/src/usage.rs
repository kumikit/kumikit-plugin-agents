//! Pure, I/O-free parsing and guards for Antigravity's standalone `agy -p /usage`
//! JSON report (ADR 0035).

use serde_json::Value;

/// One plan limit window parsed from Antigravity's `/usage` report.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitWindow {
    /// Stable id within the provider (`gemini-5h`, `3p-weekly`, …).
    pub id: String,
    /// Display label ("5 hours", "Weekly", "Monthly").
    pub label: String,
    /// Model group heading ("Gemini Models", "Claude and GPT models").
    pub group: Option<String>,
    /// Share of the window used, 0–100.
    pub used_percent: f32,
    /// RFC 3339 reset timestamp, if valid.
    pub resets_at: Option<String>,
}

/// Parsed Antigravity plan limits snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    /// Windows in display order.
    pub windows: Vec<LimitWindow>,
}

/// Checks whether the provider's delegated `acp` config overrides credentials or
/// `GEMINI_DIR` in a way that `agy -p /usage` cannot target safely.
///
/// `agy -p /usage` has no `--gemini-dir` flag and ignores `GEMINI_DIR` /
/// `ANTIGRAVITY_GEMINI_DIR`, and explicit `ANTIGRAVITY_OAUTH_CREDENTIALS_JSON`
/// overrides can point to a different account than the standalone CLI's saved login.
pub fn should_skip_config(config_json: Option<&str>) -> bool {
    let Some(raw) = config_json else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    let env_tables = [v["env"].as_object(), v["secret-env"].as_object()];
    for map in env_tables.into_iter().flatten() {
        for (key, val) in map {
            if key.eq_ignore_ascii_case("ANTIGRAVITY_OAUTH_CREDENTIALS_JSON") {
                return true;
            }
            if (key.eq_ignore_ascii_case("GEMINI_DIR")
                || key.eq_ignore_ascii_case("ANTIGRAVITY_GEMINI_DIR"))
                && val.as_str().is_some_and(|s| !s.trim().is_empty())
            {
                return true;
            }
        }
    }
    false
}

/// Extracts the `acp.command` from the provider's config, defaulting to `"agy"`.
pub fn command_from_config(config_json: Option<&str>) -> String {
    config_json
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| v["command"].as_str().map(str::to_owned))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "agy".to_owned())
}

/// Returns true only when `command` is the standalone `agy` CLI (not `agy_acp_server`).
pub fn is_agy_cli(command: &str) -> bool {
    let base = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let stem = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    stem.eq_ignore_ascii_case("agy")
}

/// Native `/usage` JSON is supported starting with `agy` 1.1.11. Older versions may
/// treat `/usage` as a model prompt, so prereleases and ambiguous output fail closed.
pub fn version_supported(stdout: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return false;
    };
    let parts: Vec<&str> = text.trim().split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    let mut version = [0_u32; 3];
    for (i, part) in parts.into_iter().enumerate() {
        if part.is_empty() || part.len() > 5 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let Ok(n) = part.parse() else {
            return false;
        };
        version[i] = n;
    }
    version >= [1, 1, 11]
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| {
            v.as_str()
                .filter(|s| !s.trim().is_empty())
                .and_then(|s| s.parse().ok())
        })
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn reset_string(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| {
            s.len() >= 19
                && s.len() <= 40
                && s.as_bytes().get(4) == Some(&b'-')
                && s.chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '-' | ':' | '.' | 'T' | 'Z' | '+'))
        })
        .map(str::to_owned)
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// Parses the JSON stdout of `agy -p /usage --output-format json --print-timeout 12s`.
///
/// Accepts the report only if `status == "SUCCESS"`, `command.name == "usage"`, and both
/// `num_turns` and `usage.total_tokens` are 0 (proving no model prompt ran).
pub fn parse_report(stdout: &[u8]) -> Result<Limits, &'static str> {
    let v: Value =
        serde_json::from_slice(stdout).map_err(|_| "Antigravity returned unreadable JSON")?;
    if v["status"] != "SUCCESS"
        || v["command"]["name"] != "usage"
        || number(&v["num_turns"]).is_some_and(|n| n > 0.0)
        || number(&v["usage"]["total_tokens"]).is_some_and(|n| n > 0.0)
    {
        return Err("Antigravity did not return a prompt-free native usage report");
    }

    let mut windows = Vec::new();
    if let Some(groups) = v["command"]["data"]["groups"].as_array() {
        for (gi, group) in groups.iter().take(8).enumerate() {
            if group["disabled"] == Value::Bool(true) {
                continue;
            }
            let name = group["name"]
                .as_str()
                .map(str::trim)
                .filter(|n| !n.is_empty() && n.len() <= 80 && !n.chars().any(char::is_control))
                .unwrap_or("Models");
            let Some(buckets) = group["buckets"].as_array() else {
                continue;
            };
            for bucket in buckets.iter().take(8) {
                if bucket["disabled"] == Value::Bool(true) {
                    continue;
                }
                let Some(remaining) = number(&bucket["remaining_fraction"]).filter(|n| *n <= 1.0)
                else {
                    continue;
                };
                let raw_key = bucket["window"].as_str().or_else(|| bucket["id"].as_str());
                let (label, suffix) = match raw_key {
                    Some("5h" | "gemini-5h" | "3p-5h") => ("5 hours", "5h"),
                    Some("weekly" | "gemini-weekly" | "3p-weekly") => ("Weekly", "weekly"),
                    Some("monthly") => ("Monthly", "monthly"),
                    _ => continue,
                };
                let bucket_id = bucket["id"]
                    .as_str()
                    .map(slug)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        let g = slug(name);
                        if g.is_empty() {
                            format!("group-{gi}-{suffix}")
                        } else {
                            format!("{g}-{suffix}")
                        }
                    });
                let used = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0) as f32;
                windows.push(LimitWindow {
                    id: bucket_id,
                    label: label.to_owned(),
                    group: Some(name.to_owned()),
                    used_percent: used,
                    resets_at: reset_string(&bucket["reset_time"]),
                });
            }
        }
    }

    if windows.is_empty() {
        return Err("Antigravity usage report contained no active limit windows");
    }
    Ok(Limits { windows })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn version_gate_requires_plain_1_1_11_or_later() {
        assert!(!version_supported(b"1.1.10\n"));
        assert!(version_supported(b"1.1.11\n"));
        assert!(version_supported(b"1.5.19\n"));
        assert!(version_supported(b"2.0.0\r\n"));
        assert!(!version_supported(b"1.5.19-beta.1\n"));
        assert!(!version_supported(b"agy 1.5.19\n"));
        assert!(!version_supported(b""));
        assert!(!version_supported(b"1.5\n"));
    }

    #[test]
    fn parses_usage_report_fixture_and_skips_disabled_buckets() {
        let report = json!({
            "status": "SUCCESS",
            "num_turns": 0,
            "usage": { "total_tokens": 0 },
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-5h",
                                    "window": "5h",
                                    "remaining_fraction": 0.74,
                                    "reset_time": "2026-11-28T18:00:00Z"
                                },
                                {
                                    "id": "gemini-weekly",
                                    "window": "weekly",
                                    "remaining_fraction": 0.40,
                                    "reset_time": "2026-12-04T00:00:00Z"
                                },
                                {
                                    "id": "gemini-disabled",
                                    "window": "monthly",
                                    "disabled": true,
                                    "remaining_fraction": 0.50
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "remaining_fraction": "0.15",
                                    "reset_time": "2026-12-05T00:00:00Z"
                                }
                            ]
                        },
                        {
                            "name": "Disabled Group",
                            "disabled": true,
                            "buckets": [
                                { "id": "5h", "window": "5h", "remaining_fraction": 0.5 }
                            ]
                        }
                    ]
                }
            }
        });
        let limits = parse_report(report.to_string().as_bytes()).unwrap();
        assert_eq!(limits.windows.len(), 3);

        assert_eq!(limits.windows[0].id, "gemini-5h");
        assert_eq!(limits.windows[0].group.as_deref(), Some("Gemini Models"));
        assert_eq!(limits.windows[0].label, "5 hours");
        assert!((limits.windows[0].used_percent - 26.0).abs() < 0.01);
        assert_eq!(
            limits.windows[0].resets_at.as_deref(),
            Some("2026-11-28T18:00:00Z")
        );

        assert_eq!(limits.windows[1].id, "gemini-weekly");
        assert_eq!(limits.windows[1].label, "Weekly");
        assert!((limits.windows[1].used_percent - 60.0).abs() < 0.01);

        assert_eq!(limits.windows[2].id, "3p-weekly");
        assert_eq!(
            limits.windows[2].group.as_deref(),
            Some("Claude and GPT models")
        );
        assert_eq!(limits.windows[2].label, "Weekly");
        assert!((limits.windows[2].used_percent - 85.0).abs() < 0.01);
    }

    #[test]
    fn refuses_report_that_ran_a_prompt() {
        let ran_turn = json!({
            "status": "SUCCESS",
            "num_turns": 1,
            "usage": { "total_tokens": 0 },
            "command": {
                "name": "usage",
                "data": { "groups": [{ "name": "Gemini", "buckets": [{ "window": "5h", "remaining_fraction": 0.5 }] }] }
            }
        });
        assert!(parse_report(ran_turn.to_string().as_bytes()).is_err());

        let spent_tokens = json!({
            "status": "SUCCESS",
            "num_turns": 0,
            "usage": { "total_tokens": 42 },
            "command": {
                "name": "usage",
                "data": { "groups": [{ "name": "Gemini", "buckets": [{ "window": "5h", "remaining_fraction": 0.5 }] }] }
            }
        });
        assert!(parse_report(spent_tokens.to_string().as_bytes()).is_err());

        let wrong_cmd = json!({
            "status": "SUCCESS",
            "num_turns": 0,
            "usage": { "total_tokens": 0 },
            "command": { "name": "other", "data": {} }
        });
        assert!(parse_report(wrong_cmd.to_string().as_bytes()).is_err());
    }

    #[test]
    fn skips_when_env_overrides_credentials_or_gemini_dir() {
        assert!(!should_skip_config(None));
        assert!(!should_skip_config(Some(
            r#"{"command":"agy","args":["acp"]}"#
        )));
        assert!(should_skip_config(Some(
            r#"{"env":{"ANTIGRAVITY_OAUTH_CREDENTIALS_JSON":"{}"}}"#
        )));
        assert!(should_skip_config(Some(
            r#"{"secret-env":{"ANTIGRAVITY_OAUTH_CREDENTIALS_JSON":"agy-creds"}}"#
        )));
        assert!(should_skip_config(Some(
            r#"{"env":{"GEMINI_DIR":"/custom/dir"}}"#
        )));
        assert!(should_skip_config(Some(
            r#"{"env":{"ANTIGRAVITY_GEMINI_DIR":"/custom/dir"}}"#
        )));
        assert!(!should_skip_config(Some(r#"{"env":{"GEMINI_DIR":"   "}}"#)));
    }

    #[test]
    fn cli_check_accepts_agy_only() {
        assert!(is_agy_cli("agy"));
        assert!(is_agy_cli("/usr/local/bin/agy"));
        assert!(is_agy_cli("C:\\tools\\agy.exe"));
        assert!(!is_agy_cli("agy_acp_server"));
    }
}
