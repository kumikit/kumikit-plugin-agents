//! Configuration, permission-mode mapping and MCP tool-gateway config overrides for
//! `kumikit.provider-codex`.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};

/// A model entry offered as fallback when `codex app-server` cannot be reached.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    /// Model id passed to `thread/start` and `turn/start` (except `"default"`).
    pub id: String,
    /// Display label.
    pub label: String,
    /// Capability strings.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Kumikit thread `permission-mode` mapped to Codex `approvalPolicy` and `sandbox`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PermissionMode {
    /// `standard`: `approvalPolicy = "on-request"`, `sandbox = "workspace-write"`.
    #[default]
    Standard,
    /// `accept_edits`: `approvalPolicy = "on-request"` (file changes auto-accepted by the
    /// adapter), `sandbox = "workspace-write"`.
    AcceptEdits,
    /// `plan`: `approvalPolicy = "on-request"`, `sandbox = "read-only"`.
    Plan,
    /// `full_access`: `approvalPolicy = "never"`, `sandbox = "danger-full-access"`.
    FullAccess,
}

impl PermissionMode {
    /// Parses a Kumikit `session-config.options["permission-mode"]` value.
    pub fn from_option(value: Option<&str>) -> Self {
        match value {
            Some("accept_edits") => Self::AcceptEdits,
            Some("plan") => Self::Plan,
            Some("full_access") => Self::FullAccess,
            _ => Self::Standard,
        }
    }

    /// Codex `AskForApproval` value for `thread/start` and `thread/resume`.
    pub fn approval_policy(self) -> &'static str {
        match self {
            Self::Standard | Self::AcceptEdits | Self::Plan => "on-request",
            Self::FullAccess => "never",
        }
    }

    /// Codex `SandboxMode` value for `thread/start` and `thread/resume`.
    pub fn sandbox(self) -> &'static str {
        match self {
            Self::Standard | Self::AcceptEdits => "workspace-write",
            Self::Plan => "read-only",
            Self::FullAccess => "danger-full-access",
        }
    }

    /// Whether `item/fileChange/requestApproval` is auto-accepted by the adapter without
    /// prompting the user.
    pub fn auto_accept_file_changes(self) -> bool {
        matches!(self, Self::AcceptEdits)
    }
}

/// A stdio MCP server handed to Codex via `thread/start` / `thread/resume` `config`
/// overrides, with secret environment values passed only in the app-server's process
/// environment and forwarded by variable name (`env_vars`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerSpec {
    /// Server name (e.g. `"kumikit"`).
    pub name: String,
    /// Absolute path of the program.
    pub command: String,
    /// Arguments.
    pub args: Vec<String>,
    /// Environment variables (contains a per-session token: never put in args or logs).
    pub env: Vec<(String, String)>,
}

impl McpServerSpec {
    /// Builds dotted `config` override entries for Codex's `thread/start` and
    /// `thread/resume` requests.
    ///
    /// Environment variable values are **never** placed in the returned map; only variable
    /// names are listed under `mcp_servers.<name>.env_vars`, relying on Codex's
    /// environment-variable passthrough for stdio MCP servers.
    pub fn to_config_overrides(&self) -> Map<String, Value> {
        let mut out = Map::new();
        let prefix = format!("mcp_servers.{}", self.name);
        out.insert(format!("{prefix}.command"), json!(self.command));
        out.insert(format!("{prefix}.args"), json!(self.args));
        let env_names: Vec<&str> = self
            .env
            .iter()
            .map(|(k, _)| k.as_str())
            .filter(|k| !k.is_empty())
            .collect();
        if !env_names.is_empty() {
            out.insert(format!("{prefix}.env_vars"), json!(env_names));
        }
        out
    }
}

fn default_command() -> String {
    "codex".to_owned()
}

/// How to start `codex app-server`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    /// Program name (default `"codex"`).
    #[serde(default = "default_command")]
    pub command: String,
    /// Extra arguments placed before `app-server --stdio`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Plain environment variables.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Variables set from secrets: variable name -> secret name.
    #[serde(default)]
    pub secret_env: BTreeMap<String, String>,
    /// Optional static model list.
    #[serde(default)]
    pub models: Vec<ModelEntry>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            command: default_command(),
            args: Vec::new(),
            env: BTreeMap::new(),
            secret_env: BTreeMap::new(),
            models: Vec::new(),
        }
    }
}

impl Config {
    /// Parses a JSON config table or returns the default config when `text` is `None`.
    pub fn from_option(text: Option<&str>) -> Result<Config, String> {
        match text {
            None => Ok(Config::default()),
            Some(s) => serde_json::from_str(s).map_err(|e| format!("invalid codex config: {e}")),
        }
    }

    /// Command-line arguments for spawning `codex app-server --stdio`.
    ///
    /// Never contains MCP tokens or per-session secrets.
    pub fn app_server_args(&self) -> Vec<String> {
        let mut out = self.args.clone();
        out.push("app-server".to_owned());
        out.push("--stdio".to_owned());
        out
    }

    /// Process environment for spawning `codex app-server`, merging the gateway MCP
    /// server's environment variables so Codex can forward them by name via `env_vars`.
    pub fn spawn_env(&self, mcp: Option<&McpServerSpec>) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = self
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(server) = mcp {
            for (k, v) in &server.env {
                if let Some(existing) = env.iter_mut().find(|(ek, _)| ek == k) {
                    existing.1 = v.clone();
                } else {
                    env.push((k.clone(), v.clone()));
                }
            }
        }
        env
    }

    /// Fallback models when `codex app-server` cannot be reached during `list-models`.
    pub fn fallback_models(&self) -> Vec<ModelEntry> {
        if !self.models.is_empty() {
            return self.models.clone();
        }
        vec![ModelEntry {
            id: "default".into(),
            label: "Default".into(),
            capabilities: vec![
                "tools".into(),
                "approvals".into(),
                "reasoning".into(),
                "resume".into(),
                "images".into(),
                "plan-mode".into(),
            ],
        }]
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_permission_modes_to_approval_policy_and_sandbox() {
        let std = PermissionMode::from_option(Some("standard"));
        assert_eq!(std.approval_policy(), "on-request");
        assert_eq!(std.sandbox(), "workspace-write");
        assert!(!std.auto_accept_file_changes());

        let none = PermissionMode::from_option(None);
        assert_eq!(none, PermissionMode::Standard);

        let unknown = PermissionMode::from_option(Some("something_else"));
        assert_eq!(unknown, PermissionMode::Standard);

        let edits = PermissionMode::from_option(Some("accept_edits"));
        assert_eq!(edits.approval_policy(), "on-request");
        assert_eq!(edits.sandbox(), "workspace-write");
        assert!(edits.auto_accept_file_changes());

        let plan = PermissionMode::from_option(Some("plan"));
        assert_eq!(plan.approval_policy(), "on-request");
        assert_eq!(plan.sandbox(), "read-only");
        assert!(!plan.auto_accept_file_changes());

        let full = PermissionMode::from_option(Some("full_access"));
        assert_eq!(full.approval_policy(), "never");
        assert_eq!(full.sandbox(), "danger-full-access");
        assert!(!full.auto_accept_file_changes());
    }

    #[test]
    fn builds_mcp_config_overrides_without_leaking_token_into_config_or_args() {
        let secret_token = "super-secret-session-token-xyz";
        let spec = McpServerSpec {
            name: "kumikit".into(),
            command: "/usr/local/bin/kumikit".into(),
            args: vec!["mcp".into(), "--socket".into(), "/run/kumikit.sock".into()],
            env: vec![("KUMIKIT_MCP_TOKEN".into(), secret_token.into())],
        };

        let overrides = spec.to_config_overrides();
        assert_eq!(
            overrides.get("mcp_servers.kumikit.command"),
            Some(&json!("/usr/local/bin/kumikit"))
        );
        assert_eq!(
            overrides.get("mcp_servers.kumikit.args"),
            Some(&json!(["mcp", "--socket", "/run/kumikit.sock"]))
        );
        assert_eq!(
            overrides.get("mcp_servers.kumikit.env_vars"),
            Some(&json!(["KUMIKIT_MCP_TOKEN"]))
        );
        assert!(!overrides.contains_key("mcp_servers.kumikit.env"));

        let serialized = Value::Object(overrides).to_string();
        assert!(
            !serialized.contains(secret_token),
            "token must never appear in config overrides: {serialized}"
        );

        let cfg = Config::default();
        let args = cfg.app_server_args();
        assert_eq!(args, vec!["app-server", "--stdio"]);
        assert!(
            !args.iter().any(|a| a.contains(secret_token)),
            "token must never appear in CLI args"
        );

        let env = cfg.spawn_env(Some(&spec));
        assert!(
            env.iter()
                .any(|(k, v)| k == "KUMIKIT_MCP_TOKEN" && v == secret_token),
            "token must be passed via process environment"
        );
    }

    #[test]
    fn parses_default_and_custom_config() {
        let def = Config::from_option(None).unwrap();
        assert_eq!(def.command, "codex");
        assert_eq!(def.app_server_args(), vec!["app-server", "--stdio"]);
        assert_eq!(def.fallback_models()[0].id, "default");

        assert!(Config::from_option(Some(r#"{"unknown":1}"#)).is_err());
    }
}
