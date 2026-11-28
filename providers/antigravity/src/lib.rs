//! Plan-limits reader component for `kumikit.provider-antigravity` (ADR 0035).
//!
//! Sessions continue to run on `kumikit.provider-acp` (`agy acp`). This small base-world
//! component exports `kumikit:usage/probe` so on-demand refreshes can read account limits
//! through the version-gated, prompt-free `agy -p /usage --output-format json` report.

pub mod usage;

use kumikit_plugin::{Error, ErrorCode, Plugin};
use kumikit_provider::usage::{LimitWindow, Limits, LimitsReader};
use kumikit_provider::{ProviderRef, SpawnRequest, process};

use crate::usage::{
    command_from_config, is_agy_cli, parse_report, should_skip_config, version_supported,
};

const VERSION_OUTPUT_LIMIT: usize = 256;
const REPORT_OUTPUT_LIMIT: usize = 256 * 1024;

struct AntigravityReader;

impl Plugin for AntigravityReader {
    fn activate() -> Result<(), Error> {
        Ok(())
    }

    fn deactivate() {}
}

fn run_agy(program: &str, args: &[&str], limit: usize) -> Result<Vec<u8>, Error> {
    let child = process::spawn(&SpawnRequest {
        program: program.to_owned(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        // The host runs read-limits in an isolated empty probe directory (`KUMIKIT_PROBE_DIR`).
        cwd: None,
        // Prevent auto-update notices from corrupting --version or /usage JSON on stdout.
        env: vec![("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into())],
        secret_env: Vec::new(),
    })?;
    child.close_stdin();
    let mut out = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = child.read_stdout(64 * 1024)? {
        if out.len().saturating_add(chunk.len()) > limit {
            truncated = true;
            break;
        }
        out.extend_from_slice(&chunk);
    }
    if truncated {
        child.kill();
        return Err(Error::new(
            ErrorCode::Limit,
            "Antigravity CLI output exceeded size limit",
        ));
    }
    // Never read or log stderr: it may contain authentication details.
    let status = child.wait()?;
    if status.code != Some(0) {
        return Err(Error::new(
            ErrorCode::Io,
            "Antigravity CLI exited with an error",
        ));
    }
    Ok(out)
}

impl LimitsReader for AntigravityReader {
    fn read_limits(provider: ProviderRef) -> Result<Option<Limits>, Error> {
        if should_skip_config(provider.config.as_deref()) {
            return Ok(None);
        }
        let program = command_from_config(provider.config.as_deref());
        if !is_agy_cli(&program) {
            return Ok(None);
        }
        let version = run_agy(&program, &["--version"], VERSION_OUTPUT_LIMIT)?;
        if !version_supported(&version) {
            return Ok(None);
        }
        let stdout = run_agy(
            &program,
            &[
                "-p",
                "/usage",
                "--output-format",
                "json",
                "--print-timeout",
                "12s",
            ],
            REPORT_OUTPUT_LIMIT,
        )?;
        let parsed = parse_report(&stdout).map_err(|msg| Error::new(ErrorCode::Io, msg))?;
        Ok(Some(Limits {
            plan: None,
            account: None,
            account_url: None,
            windows: parsed
                .windows
                .into_iter()
                .map(|w| LimitWindow {
                    id: w.id,
                    label: w.label,
                    group: w.group,
                    used_percent: w.used_percent,
                    resets_at: w.resets_at,
                    model: None,
                })
                .collect(),
        }))
    }
}

kumikit_plugin::export_plugin!(AntigravityReader);
kumikit_provider::export_limits_reader!(AntigravityReader);
