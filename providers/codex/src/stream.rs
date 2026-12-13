//! Pure, I/O-free OpenAI Codex `app-server` stdio JSON-RPC client.
//!
//! [`Session`] accepts NDJSON lines from `codex app-server` ([`Session::on_line`]) and
//! calls from the plugin ([`Session::start`], [`Session::prompt`],
//! [`Session::prompt_with_attachments`], [`Session::steer`], [`Session::cancel`],
//! [`Session::decide`], [`Session::answer_questions`]) and returns [`Action`]s: lines to
//! write, events to emit, approvals/questions to ask for, and lifecycle markers. The WASM
//! glue in `lib.rs` performs the actions; replay tests in `kumikit-agents-harness` drive
//! [`Session`] natively against recorded transcripts.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::config::{McpServerSpec, PermissionMode};
use crate::usage::{
    AccountInfo, AccountStatus, Limits, ModelUsage, TokenCounts, parse_account_response,
    parse_rate_limit_snapshot, parse_rate_limits_response, rate_limit_reached,
};

/// Minimum Codex CLI version that supports the v2 app-server protocol (`turn/steer`,
/// `thread/compact/start`, `review/start`, `account/rateLimits/read`).
pub const MIN_CODEX_VERSION: (u32, u32, u32) = (0, 175, 0);

/// Error message emitted when `account/read` reports a signed-out Codex account.
pub const SIGNED_OUT_ERROR: &str = "Codex is not signed in. Run `codex login` in a terminal.";

/// An event for the running turn, in the kernel's vocabulary.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// `text.delta`
    TextDelta {
        /// Text chunk.
        text: String,
    },
    /// `text.done`
    TextDone {
        /// Accumulated assistant text for the turn.
        text: String,
    },
    /// `reasoning.delta`
    ReasoningDelta {
        /// Thinking chunk.
        text: String,
    },
    /// `tool.started`
    ToolStarted {
        /// Item / tool call id.
        call: String,
        /// Tool display name.
        name: String,
        /// Tool input object.
        input: Value,
    },
    /// `tool.output`
    ToolOutput {
        /// Item / tool call id.
        call: String,
        /// Output text chunk.
        chunk: String,
    },
    /// `tool.finished`
    ToolFinished {
        /// Item / tool call id.
        call: String,
        /// Whether it succeeded.
        ok: bool,
        /// Structured or string result, if any.
        result: Option<Value>,
    },
    /// `file.changed`
    FileChanged {
        /// Path relative to the workspace root (absolute when outside it).
        path: String,
        /// Unified diff of the change.
        diff: Option<String>,
    },
    /// `usage`
    Usage {
        /// Input tokens (including cached).
        input_tokens: u64,
        /// Output tokens.
        output_tokens: u64,
        /// Portion of `input_tokens` read from cache, when non-zero.
        #[serde(skip_serializing_if = "Option::is_none")]
        cached_input_tokens: Option<u64>,
        /// Reported USD cost, if any.
        cost: Option<f64>,
        /// Per-model usage breakdown.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models: Vec<ModelUsage>,
    },
    /// `plugin.event` (e.g. `codex.plan`)
    Plugin {
        /// Event kind (`codex.plan`, …).
        kind: String,
        /// Structured payload.
        data: Value,
    },
    /// `usage.limits` (reported via `kumikit:usage/report.emit-limits`).
    Limits(Limits),
    /// `commands.available`
    CommandsAvailable {
        /// Slash commands supported by this adapter.
        commands: Vec<SlashCommand>,
    },
    /// `limit.reached`
    LimitReached {
        /// ISO-8601 UTC timestamp when the usage limit resets, if known.
        reset_at: Option<String>,
        /// Human-readable explanation.
        message: String,
    },
}

/// One slash command advertised to Kumikit's composer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SlashCommand {
    /// Command name without a leading `/`.
    pub name: String,
    /// Optional short description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional argument hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// The user's answer to an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Allow this action once (`accept`).
    Allow,
    /// Allow for the remainder of the session (`acceptForSession` / `persist: "session"`).
    AllowAlways,
    /// Deny this action (`decline`).
    Deny,
    /// Turn was cancelled before an answer arrived (`cancel`).
    Cancelled,
}

/// One choice of a [`Question`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct QuestionOption {
    /// Display text and value sent back when chosen.
    pub label: String,
    /// Optional explanation of the choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One question in an [`Action::Ask`] request (ADR 0047).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Question {
    /// Id unique within the request.
    pub id: String,
    /// Optional short tag (`header`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// The question text.
    pub question: String,
    /// Choices offered.
    pub options: Vec<QuestionOption>,
    /// Whether several options may be chosen.
    pub multi_select: bool,
    /// Whether the person may write their own answer.
    pub allow_other: bool,
}

/// The person's answer to one [`Question`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionAnswer {
    /// The question's id.
    pub question: String,
    /// Chosen option labels and any written answer, in order.
    pub values: Vec<String>,
}

/// Response to [`Action::Ask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionResponse {
    /// The person answered every question.
    Answered(Vec<QuestionAnswer>),
    /// The person declined to answer.
    Declined,
    /// Turn was cancelled before an answer arrived.
    Cancelled,
}

/// Something the host glue must perform.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Write this JSON line (without trailing newline) to Codex's stdin.
    Write(String),
    /// Emit a turn event.
    Emit(Event),
    /// Ask the user for an approval, then call [`Session::decide`].
    Approve {
        /// Server JSON-RPC request id (integer or string).
        request_id: Value,
        /// Approval kind (`"command"`, `"edit"`, or `"tool"`).
        kind: String,
        /// One-line summary.
        summary: String,
        /// Structured detail payload (command/cwd/reason or file diffs or MCP tool params).
        detail: Value,
    },
    /// Ask the user structured questions, then call [`Session::answer_questions`].
    Ask {
        /// Server JSON-RPC request id.
        request_id: Value,
        /// Approval kind (`"question"`).
        kind: String,
        /// One-line summary.
        summary: String,
        /// Raw params payload.
        detail: Value,
        /// Questions to render as a form.
        questions: Vec<Question>,
    },
    /// `start` succeeded; session is ready for prompts.
    Ready {
        /// Codex's thread id (stored as the session's resume id).
        session: String,
    },
    /// The current turn finished.
    TurnDone,
    /// The current phase failed.
    Failed(String),
}

/// One reasoning effort choice reported by `model/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortChoice {
    /// Wire value (`low`, `medium`, `high`, `xhigh`, `max`, …).
    pub value: String,
    /// Optional human-readable description from Codex.
    pub description: Option<String>,
}

/// A model reported by Codex in `model/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    /// Model id (`id` / `model`).
    pub id: String,
    /// Display label (`displayName`).
    pub label: String,
    /// Supported reasoning efforts in catalog order.
    pub supported_efforts: Vec<EffortChoice>,
    /// Default reasoning effort (`defaultReasoningEffort`).
    pub default_effort: Option<String>,
    /// Whether `inputModalities` includes `"image"`.
    pub supports_images: bool,
    /// Whether this model is the catalog default (`isDefault`).
    pub is_default: bool,
}

/// A file or image attachment provided alongside a user prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// Display filename.
    pub name: String,
    /// MIME type.
    pub mime_type: String,
    /// Host path on disk where the file was materialized.
    pub host_path: String,
    /// Optional base64 bytes (unused by Codex, which takes `localImage.path`).
    pub data: Option<String>,
}

/// Options for one Codex app-server session.
#[derive(Debug, Clone)]
pub struct Options {
    /// Workspace root passed as `cwd` to `thread/start` and `thread/resume`.
    pub cwd: String,
    /// Chosen model id (`None` or `"default"` leaves it to Codex's default).
    pub model: Option<String>,
    /// Chosen reasoning effort (`None` or `"default"` leaves it to Codex's default).
    pub effort: Option<String>,
    /// Existing Codex thread id to resume via `thread/resume`.
    pub resume: Option<String>,
    /// Kumikit permission mode.
    pub permission_mode: PermissionMode,
    /// Tool gateway stdio MCP server config, if granted `tools`.
    pub mcp: Option<McpServerSpec>,
    /// Client version sent in `initialize.clientInfo.version`.
    pub client_version: String,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            cwd: "/workspace".into(),
            model: None,
            effort: None,
            resume: None,
            permission_mode: PermissionMode::Standard,
            mcp: None,
            client_version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Initializing,
    CheckingAccount,
    StartingThread,
    Ready,
    Prompting,
    Compacting,
    StatusAccount,
    StatusLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingApprovalKind {
    CommandOrFile,
    McpElicitation { supports_session_persist: bool },
}

/// One Codex `app-server` stdio session.
#[derive(Debug)]
pub struct Session {
    options: Options,
    phase: Phase,
    next_req: u64,
    pending_req_id: Option<u64>,
    thread_id: Option<String>,
    turn_id: Option<String>,
    turn_active: bool,
    active_model: Option<String>,
    steer_supported: bool,
    account: Option<AccountInfo>,
    commands_emitted: bool,
    text: String,
    streamed_text: bool,
    streamed_reasoning: bool,
    started_tools: HashSet<String>,
    finished_tools: HashSet<String>,
    tool_order: Vec<String>,
    streamed_tool_output: HashSet<String>,
    /// Cached `fileChange.changes` arrays by `itemId`, so `item/fileChange/requestApproval`
    /// can attach the file diffs to the approval request.
    file_changes: HashMap<String, Vec<Value>>,
    /// Tracks how to format the JSON-RPC response for each open approval request.
    pending_approvals: HashMap<String, PendingApprovalKind>,
    pending_steers: Vec<String>,
    pending_cancel: bool,
    last_total_usage: TokenCounts,
    turn_usage_baseline: TokenCounts,
    limit_emitted: bool,
    last_error: Option<String>,
}

/// Maps a Kumikit approval [`Decision`] to Codex's `CommandExecutionApprovalDecision` /
/// `FileChangeApprovalDecision` wire string.
pub fn approval_decision_str(decision: Decision) -> &'static str {
    match decision {
        Decision::Allow => "accept",
        Decision::AllowAlways => "acceptForSession",
        Decision::Deny => "decline",
        Decision::Cancelled => "cancel",
    }
}

/// Parses a `major.minor.patch` version from Codex's `initialize` `userAgent` string
/// (e.g. `"kumikit/0.175.0 (Linux; x86_64) ..."`).
pub fn parse_codex_version(user_agent: &str) -> Option<(u32, u32, u32)> {
    let (_, after_slash) = user_agent.split_once('/')?;
    let token = after_slash.split_whitespace().next()?;
    let core = token.split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

/// Whether `initialize.result` indicates a Codex version that supports `turn/steer`.
pub fn supports_steer(init_result: &Value) -> bool {
    let Some(ua) = init_result["userAgent"].as_str() else {
        return true;
    };
    match parse_codex_version(ua) {
        Some(ver) => ver >= MIN_CODEX_VERSION,
        None => true,
    }
}

/// Parses a `model/list` response (`ModelListResponse`) into discovered models and an
/// optional pagination `nextCursor`.
pub fn extract_models(response: &Value) -> (Vec<DiscoveredModel>, Option<String>) {
    let next_cursor = response["nextCursor"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let Some(items) = response["data"].as_array() else {
        return (Vec::new(), next_cursor);
    };
    let mut out = Vec::new();
    for item in items {
        if item["hidden"] == Value::Bool(true) {
            continue;
        }
        let Some(id) = item["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| item["id"].as_str().filter(|s| !s.is_empty()))
        else {
            continue;
        };
        if out.iter().any(|m: &DiscoveredModel| m.id == id) {
            continue;
        }
        let label = item["displayName"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        let supported_efforts: Vec<EffortChoice> = item["supportedReasoningEfforts"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| {
                        let val = e["reasoningEffort"]
                            .as_str()
                            .filter(|s| !s.is_empty())?
                            .to_owned();
                        let desc = e["description"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        Some(EffortChoice {
                            value: val,
                            description: desc,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let default_effort = item["defaultReasoningEffort"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let supports_images = item["inputModalities"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("image")));
        let is_default = item["isDefault"] == Value::Bool(true);
        out.push(DiscoveredModel {
            id: id.to_owned(),
            label,
            supported_efforts,
            default_effort,
            supports_images,
            is_default,
        });
    }
    if let Some(pos) = out.iter().position(|m| m.is_default)
        && pos > 0
    {
        let item = out.remove(pos);
        out.insert(0, item);
    }
    (out, next_cursor)
}

/// Slash commands supported by this Codex protocol version (`emit-commands`).
pub fn supported_slash_commands() -> Vec<SlashCommand> {
    vec![
        SlashCommand {
            name: "model".into(),
            description: Some("Switch the active model".into()),
            hint: Some("<model-id>".into()),
        },
        SlashCommand {
            name: "compact".into(),
            description: Some("Compact conversation history".into()),
            hint: None,
        },
        SlashCommand {
            name: "review".into(),
            description: Some("Review workspace changes".into()),
            hint: Some("[base <branch> | commit <sha> | <instructions>]".into()),
        },
        SlashCommand {
            name: "status".into(),
            description: Some("Show Codex account and rate limit status".into()),
            hint: None,
        },
    ]
}

fn non_default(s: Option<&str>) -> Option<&str> {
    s.map(str::trim)
        .filter(|v| !v.is_empty() && *v != "default")
}

/// Parses `/review ...` arguments into a Codex `ReviewTarget` JSON object.
fn parse_review_target(rest: &str) -> Value {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return json!({ "type": "uncommittedChanges" });
    }
    if let Some(branch) = trimmed.strip_prefix("base ").map(str::trim)
        && !branch.is_empty()
    {
        return json!({ "type": "baseBranch", "branch": branch });
    }
    if let Some(sha) = trimmed.strip_prefix("commit ").map(str::trim)
        && !sha.is_empty()
    {
        return json!({ "type": "commit", "sha": sha, "title": null });
    }
    json!({ "type": "custom", "instructions": trimmed })
}

/// Builds `UserInput[]` items for `turn/start` or `turn/steer`.
///
/// Image attachments become `{ "type": "localImage", "path": host_path }`; non-image
/// files are appended as text notes, matching the kernel's attachment materialization.
pub fn build_user_inputs(text: &str, attachments: &[Attachment]) -> Vec<Value> {
    if attachments.is_empty() {
        return vec![json!({ "type": "text", "text": text })];
    }
    let mut items = Vec::new();
    let mut file_notes = Vec::new();
    for a in attachments {
        if matches!(
            a.mime_type.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) && !a.host_path.is_empty()
        {
            items.push(json!({
                "type": "localImage",
                "path": a.host_path,
            }));
        } else {
            file_notes.push(format!(
                "Attached file: {} ({}) at {}",
                a.name, a.mime_type, a.host_path
            ));
        }
    }
    let combined = match (text.is_empty(), file_notes.is_empty()) {
        (false, true) => text.to_owned(),
        (true, false) => file_notes.join("\n"),
        (false, false) => format!("{text}\n\n{}", file_notes.join("\n")),
        (true, true) => String::new(),
    };
    if !combined.is_empty() {
        items.push(json!({ "type": "text", "text": combined }));
    }
    if items.is_empty() {
        items.push(json!({ "type": "text", "text": "" }));
    }
    items
}

impl Session {
    /// Creates an idle Codex session.
    pub fn new(options: Options) -> Self {
        let active_model = non_default(options.model.as_deref()).map(str::to_owned);
        let thread_id = options.resume.clone().filter(|s| !s.is_empty());
        Session {
            options,
            phase: Phase::Idle,
            next_req: 0,
            pending_req_id: None,
            thread_id,
            turn_id: None,
            turn_active: false,
            active_model,
            steer_supported: true,
            account: None,
            commands_emitted: false,
            text: String::new(),
            streamed_text: false,
            streamed_reasoning: false,
            started_tools: HashSet::new(),
            finished_tools: HashSet::new(),
            tool_order: Vec::new(),
            streamed_tool_output: HashSet::new(),
            file_changes: HashMap::new(),
            pending_approvals: HashMap::new(),
            pending_steers: Vec::new(),
            pending_cancel: false,
            last_total_usage: TokenCounts::default(),
            turn_usage_baseline: TokenCounts::default(),
            limit_emitted: false,
            last_error: None,
        }
    }

    /// Whether a turn is currently in flight (can accept steering).
    pub fn is_prompting(&self) -> bool {
        self.phase == Phase::Prompting
    }

    /// Whether the connected Codex server supports `turn/steer`.
    pub fn steer_supported(&self) -> bool {
        self.steer_supported
    }

    /// Account info discovered via `account/read`, if any.
    pub fn account_info(&self) -> Option<&AccountInfo> {
        self.account.as_ref()
    }

    fn next_id(&mut self) -> u64 {
        self.next_req += 1;
        self.next_req
    }

    fn request_line(&mut self, method: &str, params: Value) -> (u64, String) {
        let id = self.next_id();
        let line = json!({
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        (id, line)
    }

    /// Starts the session by sending the `initialize` request.
    pub fn start(&mut self) -> Vec<Action> {
        self.phase = Phase::Initializing;
        let (id, line) = self.request_line(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "kumikit",
                    "title": "Kumikit",
                    "version": self.options.client_version,
                },
                "capabilities": null,
            }),
        );
        self.pending_req_id = Some(id);
        vec![Action::Write(line)]
    }

    /// Sends a plain-text user prompt.
    pub fn prompt(&mut self, text: &str) -> Vec<Action> {
        self.prompt_with_attachments(text, &[])
    }

    /// Sends a user prompt turn with optional image/file attachments (or executes a
    /// supported slash command: `/compact`, `/review`, `/status`).
    pub fn prompt_with_attachments(
        &mut self,
        text: &str,
        attachments: &[Attachment],
    ) -> Vec<Action> {
        if self.phase != Phase::Ready {
            return vec![Action::Failed("the session is not ready".into())];
        }
        let Some(thread_id) = self.thread_id.clone() else {
            return vec![Action::Failed("no Codex thread is open".into())];
        };

        self.reset_turn_state();

        let mut out = Vec::new();
        if !self.commands_emitted {
            self.commands_emitted = true;
            out.push(Action::Emit(Event::CommandsAvailable {
                commands: supported_slash_commands(),
            }));
        }

        let trimmed = text.trim();
        if attachments.is_empty() {
            if trimmed == "/compact" {
                self.phase = Phase::Compacting;
                let (id, line) =
                    self.request_line("thread/compact/start", json!({ "threadId": thread_id }));
                self.pending_req_id = Some(id);
                out.push(Action::Write(line));
                return out;
            }
            if trimmed == "/status" {
                self.phase = Phase::StatusAccount;
                let (id, line) = self.request_line("account/read", json!({}));
                self.pending_req_id = Some(id);
                out.push(Action::Write(line));
                return out;
            }
            if trimmed == "/review" || trimmed.starts_with("/review ") {
                let rest = trimmed.strip_prefix("/review").unwrap_or_default();
                self.phase = Phase::Prompting;
                let (id, line) = self.request_line(
                    "review/start",
                    json!({
                        "threadId": thread_id,
                        "target": parse_review_target(rest),
                        "delivery": "inline",
                    }),
                );
                self.pending_req_id = Some(id);
                out.push(Action::Write(line));
                return out;
            }
        }

        self.phase = Phase::Prompting;
        let mut params = Map::new();
        params.insert("threadId".into(), json!(thread_id));
        params.insert(
            "input".into(),
            Value::Array(build_user_inputs(text, attachments)),
        );
        if let Some(model) = non_default(self.options.model.as_deref()) {
            params.insert("model".into(), json!(model));
        }
        if let Some(effort) = non_default(self.options.effort.as_deref()) {
            params.insert("effort".into(), json!(effort));
        }
        let (id, line) = self.request_line("turn/start", Value::Object(params));
        self.pending_req_id = Some(id);
        out.push(Action::Write(line));
        out
    }

    fn reset_turn_state(&mut self) {
        self.turn_id = None;
        self.turn_active = false;
        self.text.clear();
        self.streamed_text = false;
        self.streamed_reasoning = false;
        self.started_tools.clear();
        self.finished_tools.clear();
        self.tool_order.clear();
        self.streamed_tool_output.clear();
        self.file_changes.clear();
        self.pending_approvals.clear();
        self.pending_steers.clear();
        self.pending_cancel = false;
        self.turn_usage_baseline = self.last_total_usage;
        self.limit_emitted = false;
        self.last_error = None;
    }

    /// Sends a mid-turn steering message via `turn/steer` (ADR 0028).
    pub fn steer(&mut self, text: &str) -> Vec<Action> {
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        self.text.clear();
        self.streamed_text = false;
        self.streamed_reasoning = false;
        let Some(turn_id) = self.turn_id.clone() else {
            self.pending_steers.push(text.to_owned());
            return Vec::new();
        };
        let Some(thread_id) = self.thread_id.clone() else {
            return Vec::new();
        };
        let (_, line) = self.request_line(
            "turn/steer",
            json!({
                "threadId": thread_id,
                "expectedTurnId": turn_id,
                "input": [{ "type": "text", "text": text }],
            }),
        );
        vec![Action::Write(line)]
    }

    /// Interrupts the running turn via `turn/interrupt`.
    pub fn cancel(&mut self) -> Vec<Action> {
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        let Some(turn_id) = self.turn_id.clone() else {
            self.pending_cancel = true;
            return Vec::new();
        };
        let Some(thread_id) = self.thread_id.clone() else {
            return Vec::new();
        };
        let (_, line) = self.request_line(
            "turn/interrupt",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
            }),
        );
        vec![Action::Write(line)]
    }

    /// Sends the JSON-RPC response for a pending approval request.
    pub fn decide(&mut self, request_id: &Value, decision: Decision) -> Vec<Action> {
        let key = request_id.to_string();
        let kind = self
            .pending_approvals
            .remove(&key)
            .unwrap_or(PendingApprovalKind::CommandOrFile);
        let result = match kind {
            PendingApprovalKind::CommandOrFile => json!({
                "decision": approval_decision_str(decision),
            }),
            PendingApprovalKind::McpElicitation {
                supports_session_persist,
            } => {
                let (action, meta) = match decision {
                    Decision::Allow => ("accept", Value::Null),
                    Decision::AllowAlways => (
                        "accept",
                        if supports_session_persist {
                            json!({ "persist": "session" })
                        } else {
                            Value::Null
                        },
                    ),
                    Decision::Deny => ("decline", Value::Null),
                    Decision::Cancelled => ("cancel", Value::Null),
                };
                json!({
                    "action": action,
                    "content": null,
                    "_meta": meta,
                })
            }
        };
        vec![Action::Write(
            json!({
                "id": request_id,
                "result": result,
            })
            .to_string(),
        )]
    }

    /// Sends the JSON-RPC response for an `item/tool/requestUserInput` request (ADR 0047).
    pub fn answer_questions(
        &mut self,
        request_id: &Value,
        response: QuestionResponse,
    ) -> Vec<Action> {
        let mut answers_map = Map::new();
        if let QuestionResponse::Answered(answers) = response {
            for a in answers {
                answers_map.insert(a.question, json!({ "answers": a.values }));
            }
        }
        vec![Action::Write(
            json!({
                "id": request_id,
                "result": {
                    "answers": Value::Object(answers_map),
                },
            })
            .to_string(),
        )]
    }

    /// Processes one NDJSON stdout line from `codex app-server`.
    pub fn on_line(&mut self, line: &str) -> Vec<Action> {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let has_id = msg.get("id").is_some_and(|v| !v.is_null());
        let has_method = msg.get("method").and_then(Value::as_str).is_some();

        if has_id && has_method {
            return self.on_server_request(&msg);
        }
        if has_id && (msg.get("result").is_some() || msg.get("error").is_some()) {
            return self.on_response(&msg);
        }
        if has_method {
            return self.on_notification(&msg);
        }
        Vec::new()
    }

    fn flush_turn_pending(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        if self.pending_cancel {
            self.pending_cancel = false;
            out.extend(self.cancel());
            return out;
        }
        if !self.pending_steers.is_empty() {
            let queued = std::mem::take(&mut self.pending_steers);
            for text in queued {
                out.extend(self.steer(&text));
            }
        }
        out
    }

    fn build_thread_params(&self, resume: Option<&str>) -> Value {
        let mut params = Map::new();
        if let Some(tid) = resume {
            params.insert("threadId".into(), json!(tid));
            params.insert("excludeTurns".into(), json!(true));
        }
        if let Some(model) = non_default(self.options.model.as_deref()) {
            params.insert("model".into(), json!(model));
        }
        params.insert("cwd".into(), json!(self.options.cwd));
        params.insert(
            "approvalPolicy".into(),
            json!(self.options.permission_mode.approval_policy()),
        );
        params.insert(
            "sandbox".into(),
            json!(self.options.permission_mode.sandbox()),
        );
        if let Some(mcp) = &self.options.mcp {
            params.insert("config".into(), Value::Object(mcp.to_config_overrides()));
        }
        Value::Object(params)
    }

    fn on_response(&mut self, msg: &Value) -> Vec<Action> {
        let id = msg["id"].as_u64();
        if id.is_none() || id != self.pending_req_id {
            return Vec::new();
        }
        self.pending_req_id = None;

        if let Some(err_obj) = msg.get("error") {
            let message = err_obj["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("Codex request failed")
                .to_owned();
            let prev = self.phase;
            self.phase = match prev {
                Phase::Initializing | Phase::CheckingAccount | Phase::StartingThread => Phase::Idle,
                _ => Phase::Ready,
            };
            return vec![Action::Failed(message)];
        }

        let result = &msg["result"];
        match self.phase {
            Phase::Initializing => {
                self.steer_supported = supports_steer(result);
                self.phase = Phase::CheckingAccount;
                let initialized = json!({ "method": "initialized" }).to_string();
                let (acct_id, acct_line) = self.request_line("account/read", json!({}));
                self.pending_req_id = Some(acct_id);
                vec![Action::Write(initialized), Action::Write(acct_line)]
            }
            Phase::CheckingAccount => match parse_account_response(result) {
                AccountStatus::SignedOut => {
                    self.phase = Phase::Idle;
                    vec![Action::Failed(SIGNED_OUT_ERROR.into())]
                }
                AccountStatus::SignedIn(info) => {
                    self.account = Some(info);
                    self.phase = Phase::StartingThread;
                    let resume = self.options.resume.as_deref().filter(|s| !s.is_empty());
                    let method = if resume.is_some() {
                        "thread/resume"
                    } else {
                        "thread/start"
                    };
                    let params = self.build_thread_params(resume);
                    let (tid_req, line) = self.request_line(method, params);
                    self.pending_req_id = Some(tid_req);
                    vec![Action::Write(line)]
                }
            },
            Phase::StartingThread => {
                let tid = result["thread"]["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| self.thread_id.clone())
                    .unwrap_or_else(|| "codex-thread".to_owned());
                if let Some(model) = result["model"].as_str().filter(|s| !s.is_empty()) {
                    self.active_model = Some(model.to_owned());
                }
                self.thread_id = Some(tid.clone());
                self.phase = Phase::Ready;
                vec![Action::Ready { session: tid }]
            }
            Phase::Prompting => {
                if let Some(tid) = result["turn"]["id"].as_str().filter(|s| !s.is_empty()) {
                    self.turn_id = Some(tid.to_owned());
                    self.turn_active = true;
                    return self.flush_turn_pending();
                }
                Vec::new()
            }
            Phase::Compacting => {
                self.phase = Phase::Ready;
                let msg_text = "Conversation history compacted.".to_owned();
                vec![
                    Action::Emit(Event::TextDelta {
                        text: msg_text.clone(),
                    }),
                    Action::Emit(Event::TextDone { text: msg_text }),
                    Action::TurnDone,
                ]
            }
            Phase::StatusAccount => {
                if let AccountStatus::SignedIn(info) = parse_account_response(result) {
                    self.account = Some(info);
                }
                self.phase = Phase::StatusLimits;
                let (req_id, line) = self.request_line("account/rateLimits/read", json!({}));
                self.pending_req_id = Some(req_id);
                vec![Action::Write(line)]
            }
            Phase::StatusLimits => {
                self.phase = Phase::Ready;
                let limits = parse_rate_limits_response(result, self.account.as_ref());
                let summary = format_status_summary(
                    self.account.as_ref(),
                    self.active_model.as_deref(),
                    limits.as_ref(),
                );
                let mut out = Vec::new();
                if let Some(l) = limits {
                    out.push(Action::Emit(Event::Limits(l)));
                }
                out.push(Action::Emit(Event::TextDelta {
                    text: summary.clone(),
                }));
                out.push(Action::Emit(Event::TextDone { text: summary }));
                out.push(Action::TurnDone);
                out
            }
            Phase::Idle | Phase::Ready => Vec::new(),
        }
    }

    fn on_server_request(&mut self, msg: &Value) -> Vec<Action> {
        let request_id = msg["id"].clone();
        let method = msg["method"].as_str().unwrap_or_default();
        let params = &msg["params"];

        if self.phase != Phase::Prompting {
            return vec![Action::Write(
                json!({
                    "id": request_id,
                    "error": { "code": -32000, "message": "no turn is active" },
                })
                .to_string(),
            )];
        }

        match method {
            "item/commandExecution/requestApproval" => {
                let command = params["command"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let reason = params["reason"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let summary = match (&command, &reason) {
                    (Some(cmd), Some(r)) => format!("{cmd} ({r})"),
                    (Some(cmd), None) => cmd.clone(),
                    (None, Some(r)) => r.clone(),
                    (None, None) => "Run command".into(),
                };
                self.pending_approvals
                    .insert(request_id.to_string(), PendingApprovalKind::CommandOrFile);
                vec![Action::Approve {
                    request_id,
                    kind: "command".into(),
                    summary,
                    detail: params.clone(),
                }]
            }
            "item/fileChange/requestApproval" => {
                if self.options.permission_mode.auto_accept_file_changes() {
                    return vec![Action::Write(
                        json!({
                            "id": request_id,
                            "result": { "decision": "accept" },
                        })
                        .to_string(),
                    )];
                }
                let item_id = params["itemId"].as_str().unwrap_or_default();
                let changes = self.file_changes.get(item_id).cloned().unwrap_or_default();
                let file_summary = summarize_file_changes(&changes, &self.options.cwd);
                let reason = params["reason"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let summary = match (file_summary, reason) {
                    (Some(files), Some(r)) => format!("{files} ({r})"),
                    (Some(files), None) => files,
                    (None, Some(r)) => r,
                    (None, None) => "Apply file changes".into(),
                };
                let mut detail = params.clone();
                if let Some(obj) = detail.as_object_mut()
                    && !changes.is_empty()
                {
                    obj.insert("changes".into(), Value::Array(changes));
                }
                self.pending_approvals
                    .insert(request_id.to_string(), PendingApprovalKind::CommandOrFile);
                vec![Action::Approve {
                    request_id,
                    kind: "edit".into(),
                    summary,
                    detail,
                }]
            }
            "mcpServer/elicitation/request" => {
                let meta = &params["_meta"];
                let is_mcp_approval = meta["codex_approval_kind"].as_str() == Some("mcp_tool_call")
                    || (params["mode"].as_str() == Some("form")
                        && params["requestedSchema"]["properties"]
                            .as_object()
                            .is_some_and(Map::is_empty));
                if !is_mcp_approval {
                    return vec![Action::Write(
                        json!({
                            "id": request_id,
                            "result": { "action": "decline", "content": null, "_meta": null },
                        })
                        .to_string(),
                    )];
                }
                let server = params["serverName"].as_str().unwrap_or("mcp");
                let tool = meta["tool_name"].as_str().unwrap_or("tool");
                let summary = params["message"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Run {server}/{tool}"));
                let supports_session_persist = meta["persist"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("session")));
                self.pending_approvals.insert(
                    request_id.to_string(),
                    PendingApprovalKind::McpElicitation {
                        supports_session_persist,
                    },
                );
                vec![Action::Approve {
                    request_id,
                    kind: "tool".into(),
                    summary,
                    detail: params.clone(),
                }]
            }
            "item/tool/requestUserInput" => {
                if let Some(questions) = extract_user_input_questions(params) {
                    let summary = if questions.len() == 1 {
                        questions[0].question.clone()
                    } else if questions.iter().all(|q| q.header.is_some()) {
                        questions
                            .iter()
                            .filter_map(|q| q.header.as_deref())
                            .collect::<Vec<_>>()
                            .join(", ")
                    } else {
                        questions[0].question.clone()
                    };
                    vec![Action::Ask {
                        request_id,
                        kind: "question".into(),
                        summary,
                        detail: params.clone(),
                        questions,
                    }]
                } else {
                    vec![Action::Write(
                        json!({
                            "id": request_id,
                            "result": { "answers": {} },
                        })
                        .to_string(),
                    )]
                }
            }
            other => vec![Action::Write(
                json!({
                    "id": request_id,
                    "error": {
                        "code": -32601,
                        "message": format!("unsupported server request: {other}"),
                    },
                })
                .to_string(),
            )],
        }
    }

    fn on_notification(&mut self, msg: &Value) -> Vec<Action> {
        let method = msg["method"].as_str().unwrap_or_default();
        let params = &msg["params"];

        // Token usage can arrive right after `thread/resume` (before `turn/started`) to
        // hydrate the previous turn's cumulative total. Always track it so the baseline
        // for the next turn stays accurate.
        if method == "thread/tokenUsage/updated" {
            return self.on_token_usage(params);
        }

        if method == "account/rateLimits/updated" {
            return self.on_rate_limits_updated(params);
        }

        if self.phase != Phase::Prompting {
            return Vec::new();
        }

        match method {
            "turn/started" => {
                if let Some(tid) = params["turn"]["id"].as_str().filter(|s| !s.is_empty()) {
                    self.turn_id = Some(tid.to_owned());
                }
                self.turn_active = true;
                self.flush_turn_pending()
            }
            "item/started" => self.on_item_started(&params["item"]),
            "item/completed" => self.on_item_completed(&params["item"]),
            "item/agentMessage/delta" => {
                let delta = params["delta"].as_str().unwrap_or_default();
                if delta.is_empty() {
                    return Vec::new();
                }
                self.streamed_text = true;
                self.text.push_str(delta);
                vec![Action::Emit(Event::TextDelta {
                    text: delta.to_owned(),
                })]
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                let delta = params["delta"].as_str().unwrap_or_default();
                if delta.is_empty() {
                    return Vec::new();
                }
                self.streamed_reasoning = true;
                vec![Action::Emit(Event::ReasoningDelta {
                    text: delta.to_owned(),
                })]
            }
            "item/reasoning/summaryPartAdded" => {
                if self.streamed_reasoning {
                    vec![Action::Emit(Event::ReasoningDelta {
                        text: "\n\n".into(),
                    })]
                } else {
                    Vec::new()
                }
            }
            "item/commandExecution/outputDelta" => {
                let Some(call) = params["itemId"].as_str().filter(|s| !s.is_empty()) else {
                    return Vec::new();
                };
                let delta = params["delta"].as_str().unwrap_or_default();
                if delta.is_empty() {
                    return Vec::new();
                }
                self.streamed_tool_output.insert(call.to_owned());
                vec![Action::Emit(Event::ToolOutput {
                    call: call.to_owned(),
                    chunk: delta.to_owned(),
                })]
            }
            "item/fileChange/patchUpdated" => {
                if let Some(item_id) = params["itemId"].as_str().filter(|s| !s.is_empty())
                    && let Some(changes) = params["changes"].as_array()
                {
                    self.file_changes
                        .insert(item_id.to_owned(), changes.clone());
                }
                Vec::new()
            }
            "item/mcpToolCall/progress" => {
                let Some(call) = params["itemId"].as_str().filter(|s| !s.is_empty()) else {
                    return Vec::new();
                };
                let chunk = params["message"].as_str().unwrap_or_default();
                if chunk.is_empty() {
                    return Vec::new();
                }
                self.streamed_tool_output.insert(call.to_owned());
                vec![Action::Emit(Event::ToolOutput {
                    call: call.to_owned(),
                    chunk: chunk.to_owned(),
                })]
            }
            "turn/plan/updated" => {
                let data = json!({
                    "explanation": params["explanation"],
                    "plan": params["plan"],
                });
                vec![Action::Emit(Event::Plugin {
                    kind: "codex.plan".into(),
                    data,
                })]
            }
            "error" => self.on_error_notification(params),
            "turn/completed" => self.on_turn_completed(&params["turn"]),
            _ => Vec::new(),
        }
    }

    fn on_token_usage(&mut self, params: &Value) -> Vec<Action> {
        let Some(total) = TokenCounts::from_breakdown(&params["tokenUsage"]["total"]) else {
            return Vec::new();
        };
        self.last_total_usage = total;
        if self.phase != Phase::Prompting || !self.turn_active {
            self.turn_usage_baseline = total;
            return Vec::new();
        }
        let delta = total.delta_since(self.turn_usage_baseline);
        if delta.is_zero() {
            return Vec::new();
        }
        let cached_input_tokens =
            (delta.cached_input_tokens > 0).then_some(delta.cached_input_tokens);
        let models = match &self.active_model {
            Some(model) => vec![ModelUsage {
                model: model.clone(),
                input_tokens: delta.input_tokens,
                output_tokens: delta.output_tokens,
                cached_input_tokens: delta.cached_input_tokens,
                cost: None,
            }],
            None => Vec::new(),
        };
        vec![Action::Emit(Event::Usage {
            input_tokens: delta.input_tokens,
            output_tokens: delta.output_tokens,
            cached_input_tokens,
            cost: None,
            models,
        })]
    }

    fn on_rate_limits_updated(&mut self, params: &Value) -> Vec<Action> {
        let snap = &params["rateLimits"];
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(limits) = parse_rate_limit_snapshot(snap, self.account.as_ref()) {
            out.push(Action::Emit(Event::Limits(limits)));
        }
        if !self.limit_emitted
            && let Some((reset_at, message)) = rate_limit_reached(snap)
        {
            self.limit_emitted = true;
            out.push(Action::Emit(Event::LimitReached { reset_at, message }));
        }
        out
    }

    fn on_item_started(&mut self, item: &Value) -> Vec<Action> {
        let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        match item["type"].as_str() {
            Some("agentMessage") => {
                self.streamed_text = false;
                Vec::new()
            }
            Some("reasoning") => {
                self.streamed_reasoning = false;
                Vec::new()
            }
            Some("commandExecution") => {
                if !self.started_tools.insert(id.to_owned()) {
                    return Vec::new();
                }
                self.tool_order.push(id.to_owned());
                let input = json!({
                    "command": item["command"],
                    "cwd": item["cwd"],
                });
                vec![Action::Emit(Event::ToolStarted {
                    call: id.to_owned(),
                    name: "Run command".into(),
                    input,
                })]
            }
            Some("fileChange") => {
                if let Some(changes) = item["changes"].as_array() {
                    self.file_changes.insert(id.to_owned(), changes.clone());
                }
                if !self.started_tools.insert(id.to_owned()) {
                    return Vec::new();
                }
                self.tool_order.push(id.to_owned());
                let files: Vec<String> = item["changes"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|c| c["path"].as_str())
                            .map(|p| relative(Some(&self.options.cwd), p))
                            .collect()
                    })
                    .unwrap_or_default();
                vec![Action::Emit(Event::ToolStarted {
                    call: id.to_owned(),
                    name: "Edit files".into(),
                    input: json!({ "files": files }),
                })]
            }
            Some("mcpToolCall") => {
                if !self.started_tools.insert(id.to_owned()) {
                    return Vec::new();
                }
                self.tool_order.push(id.to_owned());
                let server = item["server"].as_str().unwrap_or("mcp");
                let tool = item["tool"].as_str().unwrap_or("tool");
                let input = if item["arguments"].is_null() {
                    json!({})
                } else {
                    item["arguments"].clone()
                };
                vec![Action::Emit(Event::ToolStarted {
                    call: id.to_owned(),
                    name: format_mcp_tool_name(server, tool),
                    input,
                })]
            }
            Some("webSearch") => {
                if !self.started_tools.insert(id.to_owned()) {
                    return Vec::new();
                }
                self.tool_order.push(id.to_owned());
                let input = json!({
                    "query": item["query"],
                    "action": item["action"],
                });
                vec![Action::Emit(Event::ToolStarted {
                    call: id.to_owned(),
                    name: "Web search".into(),
                    input,
                })]
            }
            _ => Vec::new(),
        }
    }

    fn on_item_completed(&mut self, item: &Value) -> Vec<Action> {
        let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        match item["type"].as_str() {
            Some("agentMessage") => {
                let mut out = Vec::new();
                if !self.streamed_text
                    && let Some(text) = item["text"].as_str()
                    && !text.is_empty()
                {
                    self.text.push_str(text);
                    out.push(Action::Emit(Event::TextDelta {
                        text: text.to_owned(),
                    }));
                }
                self.streamed_text = false;
                out
            }
            Some("reasoning") => {
                let mut out = Vec::new();
                if !self.streamed_reasoning {
                    let parts = join_string_array(&item["summary"])
                        .or_else(|| join_string_array(&item["content"]));
                    if let Some(text) = parts {
                        out.push(Action::Emit(Event::ReasoningDelta { text }));
                    }
                }
                self.streamed_reasoning = false;
                out
            }
            Some("commandExecution") => {
                let mut out = Vec::new();
                if !self.finished_tools.insert(id.to_owned()) {
                    return out;
                }
                let output = item["aggregatedOutput"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(ref text) = output
                    && !self.streamed_tool_output.contains(id)
                {
                    out.push(Action::Emit(Event::ToolOutput {
                        call: id.to_owned(),
                        chunk: text.clone(),
                    }));
                }
                let status = item["status"].as_str().unwrap_or_default();
                let exit_code = item["exitCode"].as_i64();
                let ok = status == "completed" && exit_code.unwrap_or(0) == 0;
                let result = output.map(Value::String).or_else(|| {
                    exit_code.map(|code| json!({ "exitCode": code, "status": status }))
                });
                out.push(Action::Emit(Event::ToolFinished {
                    call: id.to_owned(),
                    ok,
                    result,
                }));
                out
            }
            Some("fileChange") => {
                let mut out = Vec::new();
                let status = item["status"].as_str().unwrap_or_default();
                let ok = status == "completed";
                let changes = item["changes"]
                    .as_array()
                    .cloned()
                    .or_else(|| self.file_changes.remove(id))
                    .unwrap_or_default();
                self.file_changes.remove(id);
                if ok {
                    for change in &changes {
                        if let Some((path, diff)) =
                            format_file_change(change, Some(&self.options.cwd))
                        {
                            out.push(Action::Emit(Event::FileChanged {
                                path,
                                diff: Some(diff),
                            }));
                        }
                    }
                }
                if self.finished_tools.insert(id.to_owned()) {
                    let result = if ok {
                        None
                    } else {
                        Some(Value::String(status.to_owned()))
                    };
                    out.push(Action::Emit(Event::ToolFinished {
                        call: id.to_owned(),
                        ok,
                        result,
                    }));
                }
                out
            }
            Some("mcpToolCall") => {
                let mut out = Vec::new();
                if !self.finished_tools.insert(id.to_owned()) {
                    return out;
                }
                let status = item["status"].as_str().unwrap_or_default();
                let err_msg = item["error"]["message"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let ok = status == "completed" && err_msg.is_none();
                let text = err_msg.or_else(|| extract_mcp_result_text(&item["result"]));
                if let Some(ref chunk) = text
                    && !self.streamed_tool_output.contains(id)
                {
                    out.push(Action::Emit(Event::ToolOutput {
                        call: id.to_owned(),
                        chunk: chunk.clone(),
                    }));
                }
                out.push(Action::Emit(Event::ToolFinished {
                    call: id.to_owned(),
                    ok,
                    result: text.map(Value::String),
                }));
                out
            }
            Some("webSearch") => {
                if !self.finished_tools.insert(id.to_owned()) {
                    return Vec::new();
                }
                let result = if item["results"].is_array() {
                    Some(item["results"].clone())
                } else {
                    None
                };
                vec![Action::Emit(Event::ToolFinished {
                    call: id.to_owned(),
                    ok: true,
                    result,
                })]
            }
            Some("plan") => {
                if let Some(text) = item["text"].as_str().filter(|s| !s.is_empty()) {
                    vec![Action::Emit(Event::Plugin {
                        kind: "codex.plan".into(),
                        data: json!({ "text": text }),
                    })]
                } else {
                    Vec::new()
                }
            }
            Some("exitedReviewMode") => {
                if self.text.is_empty()
                    && let Some(review) = item["review"].as_str().filter(|s| !s.is_empty())
                {
                    self.text.push_str(review);
                    vec![Action::Emit(Event::TextDelta {
                        text: review.to_owned(),
                    })]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    fn on_error_notification(&mut self, params: &Value) -> Vec<Action> {
        if params["willRetry"] == Value::Bool(true) {
            return Vec::new();
        }
        let err_obj = &params["error"];
        let msg = err_obj["message"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref m) = msg {
            self.last_error = Some(m.clone());
        }
        let mut out = Vec::new();
        if !self.limit_emitted && is_limit_error(&err_obj["codexErrorInfo"], msg.as_deref()) {
            self.limit_emitted = true;
            out.push(Action::Emit(Event::LimitReached {
                reset_at: None,
                message: msg.unwrap_or_else(|| "Codex usage limit reached.".into()),
            }));
        }
        out
    }

    fn on_turn_completed(&mut self, turn: &Value) -> Vec<Action> {
        self.phase = Phase::Ready;
        self.turn_id = None;
        self.turn_active = false;
        self.turn_usage_baseline = self.last_total_usage;

        let mut out = Vec::new();
        for call in std::mem::take(&mut self.tool_order) {
            if !self.finished_tools.contains(&call) {
                out.push(Action::Emit(Event::ToolFinished {
                    call,
                    ok: false,
                    result: None,
                }));
            }
        }
        if !self.text.is_empty() {
            out.push(Action::Emit(Event::TextDone {
                text: std::mem::take(&mut self.text),
            }));
        }

        let status = turn["status"].as_str().unwrap_or("completed");
        if status == "failed" {
            let err_obj = &turn["error"];
            let message = err_obj["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| self.last_error.take())
                .unwrap_or_else(|| "Codex turn failed".into());
            if !self.limit_emitted && is_limit_error(&err_obj["codexErrorInfo"], Some(&message)) {
                self.limit_emitted = true;
                out.push(Action::Emit(Event::LimitReached {
                    reset_at: None,
                    message: message.clone(),
                }));
            }
            out.push(Action::Failed(message));
        } else {
            out.push(Action::TurnDone);
        }
        out
    }
}

fn format_mcp_tool_name(server: &str, tool: &str) -> String {
    if server.is_empty() {
        tool.to_owned()
    } else {
        format!("{server}/{tool}")
    }
}

fn join_string_array(v: &Value) -> Option<String> {
    let arr = v.as_array()?;
    let joined = arr
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!joined.is_empty()).then_some(joined)
}

fn extract_mcp_result_text(result: &Value) -> Option<String> {
    if !result.is_object() {
        return None;
    }
    if let Some(items) = result["content"].as_array() {
        let text = items
            .iter()
            .filter_map(|item| {
                if item["type"].as_str() == Some("text") {
                    item["text"].as_str()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            return Some(text);
        }
    }
    if !result["structuredContent"].is_null() {
        return Some(result["structuredContent"].to_string());
    }
    None
}

fn is_limit_error(codex_error_info: &Value, message: Option<&str>) -> bool {
    if matches!(
        codex_error_info.as_str(),
        Some(
            "usageLimitExceeded"
                | "rateLimitExceeded"
                | "sessionBudgetExceeded"
                | "apiKeySpendLimitExceeded"
                | "projectSpendLimitExceeded"
                | "organizationSpendLimitExceeded"
                | "serverOverloaded"
        )
    ) {
        return true;
    }
    let Some(msg) = message else {
        return false;
    };
    let lower = msg.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("usage limit")
        || lower.contains("quota exceeded")
        || lower.contains("429")
}

/// Formats one Codex `FileUpdateChange` (`{ path, kind, diff }`) into `(rel_path, unified_diff)`.
fn format_file_change(change: &Value, root: Option<&str>) -> Option<(String, String)> {
    let raw_path = change["path"].as_str().filter(|s| !s.is_empty())?;
    let path = relative(root, raw_path);
    let raw_diff = change["diff"].as_str().unwrap_or_default();
    if raw_diff.starts_with("--- ") || raw_diff.starts_with("diff --git") {
        return Some((path, raw_diff.to_owned()));
    }
    let header = match change["kind"]["type"].as_str() {
        Some("add") => format!("--- /dev/null\n+++ b/{path}\n"),
        Some("delete") => format!("--- a/{path}\n+++ /dev/null\n"),
        _ => {
            let dst = change["kind"]["move_path"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|m| relative(root, m))
                .unwrap_or_else(|| path.clone());
            format!("--- a/{path}\n+++ b/{dst}\n")
        }
    };
    Some((path, format!("{header}{raw_diff}")))
}

fn summarize_file_changes(changes: &[Value], root: &str) -> Option<String> {
    let paths: Vec<String> = changes
        .iter()
        .filter_map(|c| c["path"].as_str().filter(|s| !s.is_empty()))
        .map(|p| relative(Some(root), p))
        .collect();
    match paths.as_slice() {
        [] => None,
        [one] => Some(format!("Edit {one}")),
        many => Some(format!("Edit {} files ({})", many.len(), many.join(", "))),
    }
}

/// `path` relative to `root` with `/` separators, or unchanged when outside `root`.
pub fn relative(root: Option<&str>, path: &str) -> String {
    let sep = |c: char| c == '/' || c == '\\';
    let Some(root) = root
        .map(|r| r.trim_end_matches(sep))
        .filter(|r| !r.is_empty())
    else {
        return path.to_owned();
    };
    path.strip_prefix(root)
        .filter(|rest| rest.starts_with(sep))
        .map(|rest| rest.trim_start_matches(sep).replace('\\', "/"))
        .filter(|rest| !rest.is_empty())
        .unwrap_or_else(|| path.to_owned())
}

const MAX_QUESTIONS: usize = 8;
const MAX_OPTIONS: usize = 16;
const MAX_TEXT: usize = 4096;

/// Parses `item/tool/requestUserInput` params into Kumikit [`Question`]s (ADR 0047).
pub fn extract_user_input_questions(params: &Value) -> Option<Vec<Question>> {
    let items = params.get("questions")?.as_array()?;
    if items.is_empty() || items.len() > MAX_QUESTIONS {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    let mut seen_ids = HashSet::new();
    for (i, item) in items.iter().enumerate() {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("q{i}"));
        if !seen_ids.insert(id.clone()) {
            return None;
        }
        let question = item.get("question")?.as_str()?.trim();
        if question.is_empty() || question.len() > MAX_TEXT {
            return None;
        }
        let header = item
            .get("header")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if header.as_ref().is_some_and(|h| h.len() > MAX_TEXT) {
            return None;
        }
        let mut options = Vec::new();
        let mut seen_labels = HashSet::new();
        if let Some(raw_opts) = item.get("options").and_then(Value::as_array) {
            if raw_opts.len() > MAX_OPTIONS {
                return None;
            }
            for opt in raw_opts {
                let label = opt.get("label")?.as_str()?.trim();
                if label.is_empty() || label.len() > MAX_TEXT {
                    return None;
                }
                if !seen_labels.insert(label.to_owned()) {
                    continue;
                }
                let description = opt
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if description.as_ref().is_some_and(|d| d.len() > MAX_TEXT) {
                    return None;
                }
                options.push(QuestionOption {
                    label: label.to_owned(),
                    description,
                });
            }
        }
        let allow_other = item["isOther"].as_bool().unwrap_or(options.is_empty());
        if options.is_empty() && !allow_other {
            return None;
        }
        out.push(Question {
            id,
            header,
            question: question.to_owned(),
            options,
            multi_select: false,
            allow_other,
        });
    }
    Some(out)
}

fn format_status_summary(
    account: Option<&AccountInfo>,
    model: Option<&str>,
    limits: Option<&Limits>,
) -> String {
    let mut lines = Vec::new();
    let acct_desc = match account {
        Some(a) if a.is_api_key => "API key".to_owned(),
        Some(a) => match (&a.account, &a.plan) {
            (Some(email), Some(plan)) => format!("{email} ({plan})"),
            (Some(email), None) => email.clone(),
            (None, Some(plan)) => plan.clone(),
            (None, None) => "Signed in".to_owned(),
        },
        None => "Signed in".to_owned(),
    };
    lines.push(format!("Account: {acct_desc}"));
    if let Some(m) = model {
        lines.push(format!("Model: {m}"));
    }
    if let Some(l) = limits {
        for w in &l.windows {
            let reset = w
                .resets_at
                .as_deref()
                .map(|r| format!(" (resets {r})"))
                .unwrap_or_default();
            lines.push(format!("{}: {:.0}% used{reset}", w.label, w.used_percent));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn maps_approval_decisions_to_codex_protocol_values() {
        assert_eq!(approval_decision_str(Decision::Allow), "accept");
        assert_eq!(
            approval_decision_str(Decision::AllowAlways),
            "acceptForSession"
        );
        assert_eq!(approval_decision_str(Decision::Deny), "decline");
        assert_eq!(approval_decision_str(Decision::Cancelled), "cancel");
    }

    #[test]
    fn parses_model_list_with_default_first_and_reasoning_efforts() {
        let resp = json!({
            "data": [
                {
                    "id": "gpt-5.6-luna",
                    "model": "gpt-5.6-luna",
                    "displayName": "GPT-5.6-Luna",
                    "hidden": false,
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "low", "description": "Fast" },
                        { "reasoningEffort": "high", "description": "Deep" }
                    ],
                    "defaultReasoningEffort": "low",
                    "inputModalities": ["text"],
                    "isDefault": false
                },
                {
                    "id": "hidden-model",
                    "model": "hidden-model",
                    "displayName": "Hidden",
                    "hidden": true,
                    "supportedReasoningEfforts": [],
                    "defaultReasoningEffort": "medium",
                    "inputModalities": ["text"],
                    "isDefault": false
                },
                {
                    "id": "gpt-6-luna",
                    "model": "gpt-6-luna",
                    "displayName": "GPT-6-Luna",
                    "hidden": false,
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "low", "description": "Light" },
                        { "reasoningEffort": "medium", "description": "Balanced" },
                        { "reasoningEffort": "high", "description": "Deep" }
                    ],
                    "defaultReasoningEffort": "medium",
                    "inputModalities": ["text", "image"],
                    "isDefault": true
                }
            ],
            "nextCursor": "page-2"
        });
        let (models, cursor) = extract_models(&resp);
        assert_eq!(cursor.as_deref(), Some("page-2"));
        assert_eq!(models.len(), 2);
        // Default model is promoted to index 0.
        assert_eq!(models[0].id, "gpt-6-luna");
        assert_eq!(models[0].label, "GPT-6-Luna");
        assert!(models[0].supports_images);
        assert_eq!(models[0].default_effort.as_deref(), Some("medium"));
        assert_eq!(models[0].supported_efforts.len(), 3);
        assert_eq!(models[1].id, "gpt-5.6-luna");
        assert!(!models[1].supports_images);
    }

    #[test]
    fn checks_steer_version_threshold() {
        assert!(supports_steer(&json!({
            "userAgent": "kumikit/0.175.0 (Linux; x86_64) dumb (kumikit; 0.2.0)"
        })));
        assert!(supports_steer(&json!({
            "userAgent": "kumikit/0.180.1 (macOS; arm64)"
        })));
        assert!(!supports_steer(&json!({
            "userAgent": "kumikit/0.100.0 (Linux; x86_64)"
        })));
    }

    #[test]
    fn builds_local_image_and_text_inputs_for_attachments() {
        let attachments = vec![
            Attachment {
                name: "shot.png".into(),
                mime_type: "image/png".into(),
                host_path: "/data/attachments/shot.png".into(),
                data: None,
            },
            Attachment {
                name: "notes.txt".into(),
                mime_type: "text/plain".into(),
                host_path: "/data/attachments/notes.txt".into(),
                data: None,
            },
        ];
        let inputs = build_user_inputs("Look at this", &attachments);
        assert_eq!(inputs.len(), 2);
        assert_eq!(
            inputs[0],
            json!({ "type": "localImage", "path": "/data/attachments/shot.png" })
        );
        assert_eq!(inputs[1]["type"], "text");
        assert!(inputs[1]["text"].as_str().unwrap().contains("Look at this"));
        assert!(
            inputs[1]["text"]
                .as_str()
                .unwrap()
                .contains("Attached file: notes.txt (text/plain) at /data/attachments/notes.txt")
        );
    }

    #[test]
    fn accept_edits_mode_auto_accepts_file_change_approvals() {
        let mut s = Session::new(Options {
            permission_mode: PermissionMode::AcceptEdits,
            ..Options::default()
        });
        let _ = s.start();
        let _ = s.on_line(r#"{"id":1,"result":{"userAgent":"kumikit/0.175.0"}}"#);
        let _ = s.on_line(
            r#"{"id":2,"result":{"account":{"type":"chatgpt","email":null,"planType":"plus"},"requiresOpenaiAuth":true}}"#,
        );
        let ready = s.on_line(r#"{"id":3,"result":{"thread":{"id":"t-1"},"model":"gpt-6-luna"}}"#);
        assert_eq!(
            ready,
            [Action::Ready {
                session: "t-1".into()
            }]
        );
        let _ = s.prompt("edit notes.txt");
        let _ = s.on_line(r#"{"id":4,"result":{"turn":{"id":"turn-1"}}}"#);
        let _ = s.on_line(r#"{"method":"item/started","params":{"item":{"type":"fileChange","id":"fc-1","changes":[{"path":"/workspace/notes.txt","kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-a\n+b\n"}],"status":"inProgress"}}}"#);
        let acts = s.on_line(r#"{"id":99,"method":"item/fileChange/requestApproval","params":{"threadId":"t-1","turnId":"turn-1","itemId":"fc-1","startedAtMs":1}}"#);
        let [Action::Write(reply)] = acts.as_slice() else {
            panic!("expected auto-accept write, got {acts:?}");
        };
        let v: Value = serde_json::from_str(reply).unwrap();
        assert_eq!(v, json!({ "id": 99, "result": { "decision": "accept" } }));
    }

    #[test]
    fn slash_commands_map_to_protocol_requests() {
        let mut s = Session::new(Options::default());
        let _ = s.start();
        let _ = s.on_line(r#"{"id":1,"result":{"userAgent":"kumikit/0.175.0"}}"#);
        let _ = s.on_line(
            r#"{"id":2,"result":{"account":{"type":"chatgpt","email":null,"planType":"plus"},"requiresOpenaiAuth":true}}"#,
        );
        let _ = s.on_line(r#"{"id":3,"result":{"thread":{"id":"t-1"},"model":"gpt-6-luna"}}"#);

        // /compact -> thread/compact/start
        let compact = s.prompt("/compact");
        let write = compact
            .iter()
            .find_map(|a| match a {
                Action::Write(l) => Some(l),
                _ => None,
            })
            .unwrap();
        let v: Value = serde_json::from_str(write).unwrap();
        assert_eq!(v["method"], "thread/compact/start");
        assert_eq!(v["params"]["threadId"], "t-1");
        let done = s.on_line(&json!({ "id": v["id"], "result": {} }).to_string());
        assert!(done.iter().any(|a| matches!(a, Action::TurnDone)));

        // /review base main -> review/start
        let review = s.prompt("/review base main");
        let [Action::Write(rline)] = review.as_slice() else {
            panic!("{review:?}");
        };
        let rv: Value = serde_json::from_str(rline).unwrap();
        assert_eq!(rv["method"], "review/start");
        assert_eq!(
            rv["params"]["target"],
            json!({ "type": "baseBranch", "branch": "main" })
        );
        let _ = s.on_line(r#"{"method":"turn/completed","params":{"threadId":"t-1","turn":{"id":"turn-r","status":"completed"}}}"#);

        // /status -> account/read + account/rateLimits/read
        let st = s.prompt("/status");
        let [Action::Write(s1)] = st.as_slice() else {
            panic!("{st:?}");
        };
        let sv1: Value = serde_json::from_str(s1).unwrap();
        assert_eq!(sv1["method"], "account/read");
        let st2 = s.on_line(
            &json!({
                "id": sv1["id"],
                "result": {
                    "account": { "type": "chatgpt", "email": "u@example.invalid", "planType": "plus" },
                    "requiresOpenaiAuth": true
                }
            })
            .to_string(),
        );
        let [Action::Write(s2)] = st2.as_slice() else {
            panic!("{st2:?}");
        };
        let sv2: Value = serde_json::from_str(s2).unwrap();
        assert_eq!(sv2["method"], "account/rateLimits/read");
        let st3 = s.on_line(
            &json!({
                "id": sv2["id"],
                "result": {
                    "rateLimits": {
                        "primary": { "usedPercent": 15, "windowDurationMins": 300, "resetsAt": 1_735_689_600 },
                        "secondary": null,
                        "planType": "plus"
                    }
                }
            })
            .to_string(),
        );
        assert!(st3.iter().any(|a| matches!(a, Action::TurnDone)));
        assert!(st3.iter().any(|a| matches!(
            a,
            Action::Emit(Event::TextDone { text }) if text.contains("5 hours: 15% used")
        )));
    }

    #[test]
    fn mid_turn_steer_sends_turn_steer_with_expected_turn_id() {
        let mut s = Session::new(Options::default());
        let _ = s.start();
        let _ = s.on_line(r#"{"id":1,"result":{"userAgent":"kumikit/0.175.0"}}"#);
        let _ = s.on_line(
            r#"{"id":2,"result":{"account":{"type":"chatgpt","email":null,"planType":"plus"},"requiresOpenaiAuth":true}}"#,
        );
        let _ = s.on_line(r#"{"id":3,"result":{"thread":{"id":"t-1"},"model":"gpt-6-luna"}}"#);
        let _ = s.prompt("start");
        let _ = s.on_line(r#"{"id":4,"result":{"turn":{"id":"turn-7"}}}"#);
        let steered = s.steer("go left");
        let [Action::Write(line)] = steered.as_slice() else {
            panic!("{steered:?}");
        };
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["method"], "turn/steer");
        assert_eq!(v["params"]["threadId"], "t-1");
        assert_eq!(v["params"]["expectedTurnId"], "turn-7");
        assert_eq!(
            v["params"]["input"],
            json!([{ "type": "text", "text": "go left" }])
        );
    }
}
