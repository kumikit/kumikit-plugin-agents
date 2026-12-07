//! Pure, I/O-free Claude Code `stream-json` stdio client.
//!
//! [`Session`] accepts lines from Claude Code ([`Session::on_line`]) and calls from the
//! plugin ([`Session::start`], [`Session::prompt`], [`Session::cancel`],
//! [`Session::decide`]) and returns [`Action`]s: lines to write, events to emit, approvals
//! to ask for, and lifecycle markers. The WASM glue in `lib.rs` performs the actions;
//! replay tests drive [`Session`] natively against recorded transcripts.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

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
        /// Tool use id.
        call: String,
        /// Tool name.
        name: String,
        /// Tool input object.
        input: Value,
    },
    /// `tool.output`
    ToolOutput {
        /// Tool use id.
        call: String,
        /// Output text.
        chunk: String,
    },
    /// `tool.finished`
    ToolFinished {
        /// Tool use id.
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
        /// Per-model usage breakdown, when Claude Code reports `modelUsage`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models: Vec<crate::usage::ModelUsage>,
    },
    /// `usage.limits` (reported via `kumikit:usage/report.emit-limits`).
    Limits(crate::usage::Limits),
    /// `commands.available`
    CommandsAvailable {
        /// Slash commands advertised by Claude Code (`system/init` or `initialize`).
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

/// One slash command reported by Claude Code (`system/init` `slash_commands` or
/// `initialize` `commands`).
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

/// The user's answer to a `can_use_tool` permission request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Allow this call once.
    Allow,
    /// Allow and apply Claude Code's suggested permission rule updates.
    AllowAlways,
    /// Deny this call.
    Deny,
    /// Turn was cancelled before an answer arrived.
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
    /// Id unique within the request (`"q0"`, `"q1"`, …).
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
    /// Write this JSON line (without trailing newline) to Claude Code's stdin.
    Write(String),
    /// Emit a turn event.
    Emit(Event),
    /// Ask the user, then call [`Session::decide`].
    Approve {
        /// Claude Code's `control_request.request_id`.
        request_id: String,
        /// Approval kind (`"tool"`).
        kind: String,
        /// One-line summary.
        summary: String,
        /// Raw `control_request.request` payload (includes `input` and
        /// `permission_suggestions`).
        detail: Value,
    },
    /// Ask the user structured questions, then call [`Session::answer_questions`].
    Ask {
        /// Claude Code's `control_request.request_id`.
        request_id: String,
        /// Approval kind (`"question"`).
        kind: String,
        /// One-line summary.
        summary: String,
        /// Raw `control_request.request` payload.
        detail: Value,
        /// Questions to render as a form.
        questions: Vec<Question>,
    },
    /// `start` succeeded; session is ready for prompts.
    Ready {
        /// Claude Code's session id.
        session: String,
    },
    /// The current prompt finished.
    TurnDone,
    /// The current phase failed.
    Failed(String),
}

/// A model reported by Claude Code in its `initialize` control response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    /// Model id or alias (`value`) to pass to `--model`.
    pub id: String,
    /// Human-readable display label (including version when reported).
    pub label: String,
    /// Whether Claude Code explicitly reported effort support (`supportsEffort`).
    pub supports_effort: Option<bool>,
    /// Effort levels advertised by Claude Code (`supportedEffortLevels`), if any.
    pub supported_effort_levels: Vec<String>,
    /// Whether Claude Code explicitly reported fast-mode support (`supportsFastMode`).
    pub supports_fast_mode: Option<bool>,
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
    /// Base64-encoded bytes (present for images).
    pub data: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Initializing,
    Ready,
    Prompting,
}

/// Session options.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Resumed session id, if any.
    pub resume: Option<String>,
    /// Absolute path Claude Code runs in (the thread's workspace or worktree); changed files
    /// are reported relative to it.
    pub root: Option<String>,
}

/// One Claude Code `stream-json` session.
#[derive(Debug)]
pub struct Session {
    phase: Phase,
    next_req: u64,
    init_req_id: Option<String>,
    session_id: Option<String>,
    text: String,
    /// Whether `stream_event` delivered text deltas for the current assistant message.
    streamed_text: bool,
    /// Whether `stream_event` delivered thinking deltas for the current assistant message.
    streamed_thinking: bool,
    /// Tool use ids already announced via `ToolStarted`.
    started_tools: HashSet<String>,
    /// Tool use ids already finished via `ToolFinished`.
    finished_tools: HashSet<String>,
    /// Order in which tools started, so unfinished ones can be closed deterministically.
    tool_order: Vec<String>,
    /// Input map remembered for `can_use_tool` replies if needed.
    pending_requests: HashMap<String, Value>,
    /// Models reported by Claude Code in the `initialize` control response, if any.
    discovered_models: Vec<DiscoveredModel>,
    /// Slash commands announced before the first prompt, flushed when the prompt starts.
    pending_commands: Option<Vec<SlashCommand>>,
    /// Whether `LimitReached` has already been emitted for the active turn.
    limit_emitted: bool,
    /// Account metadata discovered during `initialize`, if any.
    account: Option<crate::usage::AccountInfo>,
    /// See [`Options::root`].
    root: Option<String>,
    /// Latest plan limit windows seen during the session, keyed by window id.
    limits_windows: HashMap<String, crate::usage::LimitWindow>,
}

/// Formats a human-readable model label from a Claude Code `initialize` model entry.
fn model_label(
    value: &str,
    display_name: Option<&str>,
    description: Option<&str>,
    resolved: Option<&str>,
) -> String {
    let short_desc = description
        .and_then(|d| d.split(" · ").next())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if value == "default" {
        return match short_desc {
            Some(v) => format!("Default ({v})"),
            None => display_name.unwrap_or("Default").to_owned(),
        };
    }
    if let Some(short) = short_desc
        && short.chars().any(|c| c.is_ascii_digit())
    {
        return if short.starts_with("Claude ") {
            short.to_owned()
        } else {
            format!("Claude {short}")
        };
    }
    if let Some(name) = display_name.filter(|s| !s.is_empty()) {
        if let Some(res) = resolved.filter(|r| !r.is_empty() && *r != value)
            && !name.chars().any(|c| c.is_ascii_digit())
        {
            return format!("{name} ({res})");
        }
        return name.to_owned();
    }
    resolved.unwrap_or(value).to_owned()
}

/// Extracts available models from a Claude Code `initialize` `control_response.response.response`.
pub fn extract_models(response: &Value) -> Vec<DiscoveredModel> {
    let Some(items) = response["models"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(id) = item["value"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if out.iter().any(|m: &DiscoveredModel| m.id == id) {
            continue;
        }
        let label = model_label(
            id,
            item["displayName"].as_str(),
            item["description"].as_str(),
            item["resolvedModel"].as_str(),
        );
        let supports_effort = item["supportsEffort"].as_bool();
        let supported_effort_levels = item["supportedEffortLevels"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let supports_fast_mode = item["supportsFastMode"].as_bool();
        out.push(DiscoveredModel {
            id: id.to_owned(),
            label,
            supports_effort,
            supported_effort_levels,
            supports_fast_mode,
        });
    }
    if let Some(pos) = out.iter().position(|m| m.id == "default")
        && pos > 0
    {
        let item = out.remove(pos);
        out.insert(0, item);
    }
    out
}

impl Session {
    /// Creates an idle session.
    pub fn new(options: Options) -> Self {
        Session {
            phase: Phase::Idle,
            next_req: 0,
            init_req_id: None,
            session_id: options.resume,
            text: String::new(),
            streamed_text: false,
            streamed_thinking: false,
            started_tools: HashSet::new(),
            finished_tools: HashSet::new(),
            tool_order: Vec::new(),
            pending_requests: HashMap::new(),
            discovered_models: Vec::new(),
            pending_commands: None,
            limit_emitted: false,
            account: None,
            limits_windows: HashMap::new(),
            root: options.root,
        }
    }

    /// Account metadata discovered during `initialize`, if any.
    pub fn account_info(&self) -> Option<&crate::usage::AccountInfo> {
        self.account.as_ref()
    }

    /// Models reported by Claude Code during `initialize`, if any.
    pub fn discovered_models(&self) -> &[DiscoveredModel] {
        &self.discovered_models
    }

    /// Whether a prompt turn is currently in flight.
    pub fn is_prompting(&self) -> bool {
        self.phase == Phase::Prompting
    }

    fn next_request_id(&mut self) -> String {
        self.next_req += 1;
        format!("req-{}", self.next_req)
    }

    /// Starts the session by sending the `initialize` control request.
    pub fn start(&mut self) -> Vec<Action> {
        self.phase = Phase::Initializing;
        let id = self.next_request_id();
        self.init_req_id = Some(id.clone());
        vec![Action::Write(
            json!({
                "type": "control_request",
                "request_id": id,
                "request": { "subtype": "initialize" }
            })
            .to_string(),
        )]
    }

    /// Sends a user prompt turn.
    pub fn prompt(&mut self, text: &str) -> Vec<Action> {
        self.prompt_with_attachments(text, &[])
    }

    /// Sends a user prompt turn with optional image/file attachments.
    pub fn prompt_with_attachments(
        &mut self,
        text: &str,
        attachments: &[Attachment],
    ) -> Vec<Action> {
        if self.phase != Phase::Ready {
            return vec![Action::Failed("the session is not ready".into())];
        }
        self.phase = Phase::Prompting;
        self.text.clear();
        self.streamed_text = false;
        self.streamed_thinking = false;
        self.started_tools.clear();
        self.finished_tools.clear();
        self.tool_order.clear();
        self.pending_requests.clear();
        self.limit_emitted = false;

        let mut out = Vec::new();
        if let Some(commands) = self.pending_commands.take()
            && !commands.is_empty()
        {
            out.push(Action::Emit(Event::CommandsAvailable { commands }));
        }

        if attachments.is_empty() {
            out.push(Action::Write(
                json!({
                    "type": "user",
                    "message": { "role": "user", "content": text }
                })
                .to_string(),
            ));
            return out;
        }

        let mut blocks = Vec::new();
        let mut file_notes = Vec::new();
        for a in attachments {
            if matches!(
                a.mime_type.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) && let Some(data) = &a.data
            {
                blocks.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": a.mime_type,
                        "data": data,
                    }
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
            blocks.push(json!({ "type": "text", "text": combined }));
        }
        out.push(Action::Write(
            json!({
                "type": "user",
                "message": { "role": "user", "content": blocks }
            })
            .to_string(),
        ));
        out
    }

    /// Sends a steering message to Claude Code while a turn is running (ADR 0028).
    /// Resets accumulated text so `TextDone` at turn end covers only text emitted after
    /// the steer.
    pub fn steer(&mut self, text: &str) -> Vec<Action> {
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        self.text.clear();
        self.streamed_text = false;
        self.streamed_thinking = false;
        vec![Action::Write(
            json!({
                "type": "user",
                "message": { "role": "user", "content": text }
            })
            .to_string(),
        )]
    }

    /// Asks Claude Code to interrupt the active turn.
    pub fn cancel(&mut self) -> Vec<Action> {
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        let id = self.next_request_id();
        vec![Action::Write(
            json!({
                "type": "control_request",
                "request_id": id,
                "request": { "subtype": "interrupt" }
            })
            .to_string(),
        )]
    }

    /// Sends the `control_response` for a `can_use_tool` permission request.
    pub fn decide(&mut self, request_id: &str, detail: &Value, decision: Decision) -> Vec<Action> {
        self.pending_requests.remove(request_id);
        let input = detail.get("input").cloned().unwrap_or_else(|| json!({}));
        let body = match decision {
            Decision::Allow => json!({
                "behavior": "allow",
                "updatedInput": input,
            }),
            Decision::AllowAlways => {
                let mut obj = json!({
                    "behavior": "allow",
                    "updatedInput": input,
                });
                if let Some(suggestions) = detail.get("permission_suggestions")
                    && suggestions.as_array().is_some_and(|a| !a.is_empty())
                {
                    obj["updatedPermissions"] = suggestions.clone();
                }
                obj
            }
            Decision::Deny => json!({
                "behavior": "deny",
                "message": "Denied by user",
            }),
            Decision::Cancelled => json!({
                "behavior": "deny",
                "message": "Cancelled",
                "interrupt": true,
            }),
        };
        vec![Action::Write(
            json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": request_id,
                    "response": body,
                }
            })
            .to_string(),
        )]
    }

    /// Sends the `control_response` for an `AskUserQuestion` request (ADR 0047).
    pub fn answer_questions(
        &mut self,
        request_id: &str,
        detail: &Value,
        response: QuestionResponse,
    ) -> Vec<Action> {
        self.pending_requests.remove(request_id);
        let body = match response {
            QuestionResponse::Answered(answers) => {
                let mut input = detail.get("input").cloned().unwrap_or_else(|| json!({}));
                if !input.is_object() {
                    input = json!({});
                }
                let raw_questions = input
                    .get("questions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut answers_map = serde_json::Map::new();
                for a in answers {
                    let key = a
                        .question
                        .strip_prefix('q')
                        .and_then(|n| n.parse::<usize>().ok())
                        .and_then(|idx| raw_questions.get(idx))
                        .and_then(|q| q["question"].as_str())
                        .map(str::to_owned)
                        .unwrap_or(a.question);
                    answers_map.insert(key, Value::String(a.values.join(", ")));
                }
                if let Some(obj) = input.as_object_mut() {
                    obj.insert("answers".into(), Value::Object(answers_map));
                }
                json!({
                    "behavior": "allow",
                    "updatedInput": input,
                })
            }
            QuestionResponse::Declined => json!({
                "behavior": "deny",
                "message": "User declined to answer",
            }),
            QuestionResponse::Cancelled => json!({
                "behavior": "deny",
                "message": "Cancelled",
                "interrupt": true,
            }),
        };
        vec![Action::Write(
            json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": request_id,
                    "response": body,
                }
            })
            .to_string(),
        )]
    }

    /// Processes one stdout line from Claude Code.
    pub fn on_line(&mut self, line: &str) -> Vec<Action> {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        if let Some(sid) = msg.get("session_id").and_then(Value::as_str)
            && !sid.is_empty()
        {
            self.session_id = Some(sid.to_owned());
        }
        match msg.get("type").and_then(Value::as_str) {
            Some("control_response") => self.on_control_response(&msg),
            Some("control_request") => self.on_control_request(&msg),
            Some("system") => self.on_system(&msg),
            Some("rate_limit_event") => self.on_rate_limit_event(&msg),
            Some("stream_event") => self.on_stream_event(&msg),
            Some("assistant") => self.on_assistant(&msg),
            Some("user") => self.on_user(&msg),
            Some("result") => self.on_result(&msg),
            _ => Vec::new(),
        }
    }

    fn on_system(&mut self, msg: &Value) -> Vec<Action> {
        if msg["subtype"].as_str() != Some("init") {
            return Vec::new();
        }
        let commands = extract_slash_commands(&msg["slash_commands"]);
        if commands.is_empty() {
            return Vec::new();
        }
        if self.phase == Phase::Prompting {
            vec![Action::Emit(Event::CommandsAvailable { commands })]
        } else {
            self.pending_commands = Some(commands);
            Vec::new()
        }
    }

    fn on_rate_limit_event(&mut self, msg: &Value) -> Vec<Action> {
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        let info = &msg["rate_limit_info"];
        let mut out = Vec::new();
        if let Some(window) = crate::usage::parse_rate_limit_window(info) {
            self.limits_windows.insert(window.id.clone(), window);
            if let Some(snapshot) =
                crate::usage::build_limits_snapshot(&self.limits_windows, self.account.as_ref())
            {
                out.push(Action::Emit(Event::Limits(snapshot)));
            }
        }
        if info["status"].as_str() == Some("rejected") {
            let reset_at = crate::usage::parse_reset(info);
            let message = info["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("Claude Code usage limit reached")
                .to_owned();
            self.limit_emitted = true;
            out.push(Action::Emit(Event::LimitReached { reset_at, message }));
        }
        out
    }

    fn on_control_response(&mut self, msg: &Value) -> Vec<Action> {
        let resp = &msg["response"];
        let req_id = resp["request_id"].as_str();
        if self.phase == Phase::Initializing && req_id == self.init_req_id.as_deref() {
            self.init_req_id = None;
            if resp["subtype"].as_str() == Some("error") {
                self.phase = Phase::Idle;
                let err = resp["error"]
                    .as_str()
                    .unwrap_or("Claude Code initialization failed")
                    .to_owned();
                return vec![Action::Failed(err)];
            }
            self.discovered_models = extract_models(&resp["response"]);
            self.account = crate::usage::parse_account_info(&resp["response"]);
            let cmds = extract_slash_commands(&resp["response"]["commands"]);
            if !cmds.is_empty() {
                self.pending_commands = Some(cmds);
            }
            self.phase = Phase::Ready;
            let session = self
                .session_id
                .clone()
                .unwrap_or_else(|| "claude-session".to_owned());
            return vec![Action::Ready { session }];
        }
        Vec::new()
    }

    fn on_control_request(&mut self, msg: &Value) -> Vec<Action> {
        let Some(request_id) = msg["request_id"].as_str() else {
            return Vec::new();
        };
        let req = &msg["request"];
        if req["subtype"].as_str() == Some("can_use_tool") && self.phase == Phase::Prompting {
            if req["tool_name"].as_str() == Some("AskUserQuestion")
                && let Some(questions) = extract_questions(&req["input"])
            {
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
                self.pending_requests
                    .insert(request_id.to_owned(), req.clone());
                return vec![Action::Ask {
                    request_id: request_id.to_owned(),
                    kind: "question".into(),
                    summary,
                    detail: req.clone(),
                    questions,
                }];
            }
            let summary = req["description"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| req["display_name"].as_str().filter(|s| !s.is_empty()))
                .or_else(|| req["tool_name"].as_str().filter(|s| !s.is_empty()))
                .unwrap_or("Use a tool")
                .to_owned();
            self.pending_requests
                .insert(request_id.to_owned(), req.clone());
            return vec![Action::Approve {
                request_id: request_id.to_owned(),
                kind: "tool".into(),
                summary,
                detail: req.clone(),
            }];
        }
        let subtype = req["subtype"].as_str().unwrap_or("unknown");
        vec![Action::Write(
            json!({
                "type": "control_response",
                "response": {
                    "subtype": "error",
                    "request_id": request_id,
                    "error": format!("unsupported control_request subtype: {subtype}"),
                }
            })
            .to_string(),
        )]
    }

    fn on_stream_event(&mut self, msg: &Value) -> Vec<Action> {
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        let ev = &msg["event"];
        match ev["type"].as_str() {
            Some("message_start") => {
                self.text.clear();
                self.streamed_text = false;
                self.streamed_thinking = false;
                Vec::new()
            }
            Some("content_block_delta") => {
                let delta = &ev["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        let text = delta["text"].as_str().unwrap_or_default().to_owned();
                        if text.is_empty() {
                            return Vec::new();
                        }
                        self.streamed_text = true;
                        self.text.push_str(&text);
                        vec![Action::Emit(Event::TextDelta { text })]
                    }
                    Some("thinking_delta") => {
                        let text = delta["thinking"].as_str().unwrap_or_default().to_owned();
                        if text.is_empty() {
                            return Vec::new();
                        }
                        self.streamed_thinking = true;
                        vec![Action::Emit(Event::ReasoningDelta { text })]
                    }
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    fn on_assistant(&mut self, msg: &Value) -> Vec<Action> {
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        let Some(blocks) = msg["message"]["content"].as_array() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for block in blocks {
            match block["type"].as_str() {
                Some("tool_use") => {
                    if let Some(id) = block["id"].as_str()
                        && self.started_tools.insert(id.to_owned())
                    {
                        self.tool_order.push(id.to_owned());
                        let name = block["name"].as_str().unwrap_or("tool").to_owned();
                        let input = if block["input"].is_null() {
                            json!({})
                        } else {
                            block["input"].clone()
                        };
                        out.push(Action::Emit(Event::ToolStarted {
                            call: id.to_owned(),
                            name,
                            input,
                        }));
                    }
                }
                Some("thinking") if !self.streamed_thinking => {
                    let text = block["thinking"].as_str().unwrap_or_default().to_owned();
                    if !text.is_empty() {
                        out.push(Action::Emit(Event::ReasoningDelta { text }));
                    }
                }
                Some("text") if !self.streamed_text => {
                    let text = block["text"].as_str().unwrap_or_default().to_owned();
                    if !text.is_empty() {
                        self.text.push_str(&text);
                        out.push(Action::Emit(Event::TextDelta { text }));
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn on_user(&mut self, msg: &Value) -> Vec<Action> {
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        let Some(blocks) = msg["message"]["content"].as_array() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // Claude Code describes a tool's result in `tool_use_result`, one per message; it is
        // only unambiguous when the message holds a single result.
        let single = blocks
            .iter()
            .filter(|b| b["type"].as_str() == Some("tool_result"))
            .count()
            == 1;
        for block in blocks {
            if block["type"].as_str() != Some("tool_result") {
                continue;
            }
            let Some(call) = block["tool_use_id"].as_str() else {
                continue;
            };
            if !self.finished_tools.insert(call.to_owned()) {
                continue;
            }
            let text = tool_result_text(&block["content"]);
            if !text.is_empty() {
                out.push(Action::Emit(Event::ToolOutput {
                    call: call.to_owned(),
                    chunk: text.clone(),
                }));
            }
            let ok = block["is_error"] != Value::Bool(true);
            if ok
                && single
                && let Some((path, diff)) =
                    file_change(&msg["tool_use_result"], self.root.as_deref())
            {
                out.push(Action::Emit(Event::FileChanged {
                    path,
                    diff: Some(diff),
                }));
            }
            let result = if text.is_empty() {
                None
            } else {
                Some(Value::String(text))
            };
            out.push(Action::Emit(Event::ToolFinished {
                call: call.to_owned(),
                ok,
                result,
            }));
        }
        out
    }

    fn on_result(&mut self, msg: &Value) -> Vec<Action> {
        if self.phase != Phase::Prompting {
            return Vec::new();
        }
        self.phase = Phase::Ready;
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
        let usage = &msg["usage"];
        let cost = msg["total_cost_usd"].as_f64();
        let models = crate::usage::parse_model_usage(msg);
        if usage.is_object() || cost.is_some() || !models.is_empty() {
            let cache_read = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
            let input_tokens = if usage.is_object() {
                usage["input_tokens"].as_u64().unwrap_or(0)
                    + usage["cache_creation_input_tokens"].as_u64().unwrap_or(0)
                    + cache_read
            } else {
                models.iter().map(|m| m.input_tokens).sum()
            };
            let output_tokens = if usage.is_object() {
                usage["output_tokens"].as_u64().unwrap_or(0)
            } else {
                models.iter().map(|m| m.output_tokens).sum()
            };
            let cached_sum = if cache_read > 0 {
                cache_read
            } else {
                models.iter().map(|m| m.cached_input_tokens).sum()
            };
            let cached_input_tokens = (cached_sum > 0).then_some(cached_sum);
            out.push(Action::Emit(Event::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                cost,
                models,
            }));
        }
        if msg["is_error"] == Value::Bool(true) && msg["subtype"].as_str() != Some("success") {
            let err = msg["result"]
                .as_str()
                .unwrap_or("Claude Code returned an error")
                .to_owned();
            if !self.limit_emitted && is_limit_message(&err) {
                self.limit_emitted = true;
                out.push(Action::Emit(Event::LimitReached {
                    reset_at: None,
                    message: err.clone(),
                }));
            }
            out.push(Action::Failed(err));
        } else {
            out.push(Action::TurnDone);
        }
        out
    }
}

const MAX_QUESTIONS: usize = 8;
const MAX_OPTIONS: usize = 16;
const MAX_TEXT: usize = 4096;

/// Parses Claude Code's `AskUserQuestion` `input` object into structured [`Question`]s.
/// Returns `None` if the payload is empty, over kernel bounds, or malformed so the caller
/// can fall back to a plain tool approval.
pub fn extract_questions(input: &Value) -> Option<Vec<Question>> {
    let items = input.get("questions")?.as_array()?;
    if items.is_empty() || items.len() > MAX_QUESTIONS {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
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
        let multi_select = item
            .get("multiSelect")
            .and_then(Value::as_bool)
            .unwrap_or(false);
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
        out.push(Question {
            id: format!("q{i}"),
            header,
            question: question.to_owned(),
            options,
            multi_select,
            allow_other: true,
        });
    }
    Some(out)
}

fn extract_slash_commands(value: &Value) -> Vec<SlashCommand> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let cmd = match item {
            Value::String(s) => {
                let name = s.trim().trim_start_matches('/');
                if name.is_empty() {
                    continue;
                }
                SlashCommand {
                    name: name.to_owned(),
                    description: None,
                    hint: None,
                }
            }
            Value::Object(_) => {
                let Some(name) = item["name"]
                    .as_str()
                    .map(str::trim)
                    .map(|s| s.trim_start_matches('/'))
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let description = item["description"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let hint = item["argumentHint"]
                    .as_str()
                    .or_else(|| item["hint"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                SlashCommand {
                    name: name.to_owned(),
                    description,
                    hint,
                }
            }
            _ => continue,
        };
        if !out
            .iter()
            .any(|existing: &SlashCommand| existing.name == cmd.name)
        {
            out.push(cmd);
        }
    }
    out
}

/// The file a successful edit changed (relative to `root`) and its unified diff, from Claude
/// Code's `tool_use_result`. Edits report `filePath` and `structuredPatch` hunks; a created
/// file (`type: "create"`) has no hunks, so its diff adds every line of `content`. Results
/// without a file and a patch (reads, commands) give `None`.
fn file_change(result: &Value, root: Option<&str>) -> Option<(String, String)> {
    let path = relative(root, result["filePath"].as_str()?);
    let hunks = result["structuredPatch"].as_array()?;
    let created = result["type"].as_str() == Some("create");
    let mut diff = String::new();
    if created {
        diff.push_str(&format!("--- /dev/null\n+++ b/{path}\n"));
    } else {
        diff.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
    }
    let mut any = false;
    for hunk in hunks {
        let n = |k: &str| hunk[k].as_u64().unwrap_or(0);
        let Some(lines) = hunk["lines"].as_array() else {
            continue;
        };
        any = true;
        diff.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            n("oldStart"),
            n("oldLines"),
            n("newStart"),
            n("newLines")
        ));
        for line in lines.iter().filter_map(Value::as_str) {
            diff.push_str(line);
            diff.push('\n');
        }
    }
    if !any {
        let content = result["content"].as_str().filter(|_| created)?;
        let lines: Vec<&str> = content.lines().collect();
        if !lines.is_empty() {
            diff.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
            for line in lines {
                diff.push('+');
                diff.push_str(line);
                diff.push('\n');
            }
        }
    }
    Some((path, diff))
}

/// `path` relative to `root` with `/` separators, or unchanged when it is outside `root` (or
/// there is none). Both separators are accepted, as Claude Code reports Windows paths with `\`.
fn relative(root: Option<&str>, path: &str) -> String {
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

fn is_limit_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("usage limit")
        || lower.contains("quota exceeded")
        || lower.contains("overloaded")
        || lower.contains("hit your limit")
        || lower.contains("429")
}

fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                if item["type"] == "text" {
                    item["text"].as_str()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn text_and_permission_round_trip() {
        let mut s = Session::new(Options::default());
        let start = s.start();
        let [Action::Write(init)] = start.as_slice() else {
            panic!("{start:?}");
        };
        let init_v: Value = serde_json::from_str(init).unwrap();
        assert_eq!(init_v["type"], "control_request");
        assert_eq!(init_v["request"]["subtype"], "initialize");

        assert!(
            s.on_line(r#"{"type":"system","subtype":"ui_invalidate","session_id":"sess-42"}"#)
                .is_empty()
        );
        let ready = s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{}}}"#,
        );
        assert_eq!(
            ready,
            [Action::Ready {
                session: "sess-42".into()
            }]
        );

        let prompt = s.prompt("Create hello.txt");
        let [Action::Write(u)] = prompt.as_slice() else {
            panic!("{prompt:?}");
        };
        let uv: Value = serde_json::from_str(u).unwrap();
        assert_eq!(uv["type"], "user");
        assert_eq!(uv["message"]["content"], "Create hello.txt");

        let ev = s.on_line(
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Plan"}}}"#,
        );
        assert_eq!(
            ev,
            [Action::Emit(Event::ReasoningDelta {
                text: "Plan".into()
            })]
        );

        let started = s.on_line(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"touch hi"}}]}}"#,
        );
        assert_eq!(
            started,
            [Action::Emit(Event::ToolStarted {
                call: "toolu_1".into(),
                name: "Bash".into(),
                input: json!({"command": "touch hi"}),
            })]
        );

        let ask = s.on_line(
            r#"{"type":"control_request","request_id":"perm-1","request":{"subtype":"can_use_tool","tool_name":"Bash","description":"touch hi","input":{"command":"touch hi"},"permission_suggestions":[{"type":"setMode","mode":"acceptEdits"}]}}"#,
        );
        let [
            Action::Approve {
                request_id,
                summary,
                detail,
                ..
            },
        ] = ask.as_slice()
        else {
            panic!("{ask:?}");
        };
        assert_eq!(request_id, "perm-1");
        assert_eq!(summary, "touch hi");

        let reply = s.decide(request_id, detail, Decision::AllowAlways);
        let [Action::Write(rline)] = reply.as_slice() else {
            panic!("{reply:?}");
        };
        let rv: Value = serde_json::from_str(rline).unwrap();
        assert_eq!(rv["response"]["response"]["behavior"], "allow");
        assert!(rv["response"]["response"]["updatedPermissions"].is_array());

        let tool_res = s.on_line(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok","is_error":false}]}}"#,
        );
        assert_eq!(
            tool_res,
            [
                Action::Emit(Event::ToolOutput {
                    call: "toolu_1".into(),
                    chunk: "ok".into(),
                }),
                Action::Emit(Event::ToolFinished {
                    call: "toolu_1".into(),
                    ok: true,
                    result: Some(json!("ok")),
                }),
            ]
        );

        let td = s.on_line(
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done."}}}"#,
        );
        assert_eq!(
            td,
            [Action::Emit(Event::TextDelta {
                text: "Done.".into()
            })]
        );

        let done = s.on_line(
            r#"{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.01,"usage":{"input_tokens":10,"output_tokens":5}}"#,
        );
        assert_eq!(
            done,
            [
                Action::Emit(Event::TextDone {
                    text: "Done.".into()
                }),
                Action::Emit(Event::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cached_input_tokens: None,
                    cost: Some(0.01),
                    models: Vec::new(),
                }),
                Action::TurnDone,
            ]
        );
    }

    #[test]
    fn cancel_sends_interrupt() {
        let mut s = Session::new(Options::default());
        s.start();
        s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{}}}"#,
        );
        s.prompt("hello");
        let out = s.cancel();
        let [Action::Write(line)] = out.as_slice() else {
            panic!("{out:?}");
        };
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["type"], "control_request");
        assert_eq!(v["request"]["subtype"], "interrupt");
    }

    #[test]
    fn extracts_versioned_models_from_initialize_response() {
        let mut s = Session::new(Options::default());
        s.start();
        let ready = s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{"models":[{"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)","description":"Opus 5.5 · Best for everyday, complex tasks","supportsEffort":true,"supportedEffortLevels":["low","medium","high","max"],"supportsFastMode":true},{"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus","description":"Opus 5.5 · Best for everyday, complex tasks"},{"value":"claude-fable-5-2[1m]","resolvedModel":"claude-fable-5-2","displayName":"Fable","description":"Fable 5.2 · Most capable"},{"value":"sonnet","resolvedModel":"claude-sonnet-5-5","displayName":"Sonnet","description":"Sonnet 5.5 · Efficient"},{"value":"haiku","resolvedModel":"claude-haiku-5-5","displayName":"Haiku","description":"Haiku 5.5 · Fastest","supportsEffort":false,"supportsFastMode":false}]}}}"#,
        );
        assert!(matches!(ready.as_slice(), [Action::Ready { .. }]));
        assert_eq!(
            s.discovered_models(),
            &[
                DiscoveredModel {
                    id: "default".into(),
                    label: "Default (Opus 5.5)".into(),
                    supports_effort: Some(true),
                    supported_effort_levels: vec![
                        "low".into(),
                        "medium".into(),
                        "high".into(),
                        "max".into(),
                    ],
                    supports_fast_mode: Some(true),
                },
                DiscoveredModel {
                    id: "opus".into(),
                    label: "Claude Opus 5.5".into(),
                    supports_effort: None,
                    supported_effort_levels: Vec::new(),
                    supports_fast_mode: None,
                },
                DiscoveredModel {
                    id: "claude-fable-5-2[1m]".into(),
                    label: "Claude Fable 5.2".into(),
                    supports_effort: None,
                    supported_effort_levels: Vec::new(),
                    supports_fast_mode: None,
                },
                DiscoveredModel {
                    id: "sonnet".into(),
                    label: "Claude Sonnet 5.5".into(),
                    supports_effort: None,
                    supported_effort_levels: Vec::new(),
                    supports_fast_mode: None,
                },
                DiscoveredModel {
                    id: "haiku".into(),
                    label: "Claude Haiku 5.5".into(),
                    supports_effort: Some(false),
                    supported_effort_levels: Vec::new(),
                    supports_fast_mode: Some(false),
                },
            ]
        );
    }

    #[test]
    fn multimodal_prompt_encodes_images_and_file_paths() {
        let mut s = Session::new(Options::default());
        s.start();
        s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{}}}"#,
        );
        let out = s.prompt_with_attachments(
            "what is this?",
            &[
                Attachment {
                    name: "shot.png".into(),
                    mime_type: "image/png".into(),
                    host_path: "/tmp/0-shot.png".into(),
                    data: Some("iVBORw0KGgo=".into()),
                },
                Attachment {
                    name: "spec.md".into(),
                    mime_type: "text/markdown".into(),
                    host_path: "/tmp/1-spec.md".into(),
                    data: None,
                },
            ],
        );
        let [Action::Write(line)] = out.as_slice() else {
            panic!("{out:?}");
        };
        let v: Value = serde_json::from_str(line).unwrap();
        let content = v["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["source"]["media_type"], "image/png");
        assert_eq!(content[0]["source"]["data"], "iVBORw0KGgo=");
        assert_eq!(content[1]["type"], "text");
        let text = content[1]["text"].as_str().unwrap();
        assert!(text.contains("what is this?"));
        assert!(text.contains("/tmp/1-spec.md"));
    }

    #[test]
    fn steer_writes_user_message_mid_turn_and_resets_accumulated_text() {
        let mut s = Session::new(Options::default());
        s.start();
        s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{}}}"#,
        );
        s.prompt("start");
        assert!(s.is_prompting());
        s.on_line(
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"before"}}}"#,
        );
        let steered = s.steer("use the helper");
        let [Action::Write(line)] = steered.as_slice() else {
            panic!("{steered:?}");
        };
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["type"], "user");
        assert_eq!(v["message"]["content"], "use the helper");
        s.on_line(
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"after"}}}"#,
        );
        let done = s.on_line(
            r#"{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#,
        );
        assert_eq!(
            done[0],
            Action::Emit(Event::TextDone {
                text: "after".into()
            })
        );
        assert!(!s.is_prompting());
    }

    #[test]
    fn system_init_emits_slash_commands() {
        let mut s = Session::new(Options::default());
        s.start();
        s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{}}}"#,
        );
        s.prompt("hi");
        let actions = s.on_line(
            r#"{"type":"system","subtype":"init","slash_commands":["/review","compact","compact"]}"#,
        );
        assert_eq!(
            actions,
            [Action::Emit(Event::CommandsAvailable {
                commands: vec![
                    SlashCommand {
                        name: "review".into(),
                        description: None,
                        hint: None,
                    },
                    SlashCommand {
                        name: "compact".into(),
                        description: None,
                        hint: None,
                    },
                ],
            })]
        );
    }

    #[test]
    fn rate_limit_event_emits_limits_and_limit_reached() {
        let mut s = Session::new(Options::default());
        s.start();
        s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{"account":{"subscriptionType":"max","email":"dev@example.com"}}}}"#,
        );
        s.prompt("hi");
        // Allowed warning without utilization emits nothing.
        assert!(
            s.on_line(
                r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1735689600}}"#
            )
            .is_empty()
        );
        // Non-rejected event with utilization emits Limits only (not LimitReached).
        let warn = s.on_line(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.26,"resetsAt":1735689600}}"#,
        );
        assert_eq!(warn.len(), 1);
        let Action::Emit(Event::Limits(snap)) = &warn[0] else {
            panic!("expected Limits, got {warn:?}");
        };
        assert_eq!(snap.plan.as_deref(), Some("Max"));
        assert_eq!(snap.account.as_deref(), Some("dev@example.com"));
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].id, "five-hour");
        assert!((snap.windows[0].used_percent - 26.0).abs() < 0.01);

        // Second window accumulates alongside the first.
        let second = s.on_line(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"seven_day_opus","utilization":0.82,"resetsAt":1736035200}}"#,
        );
        let Action::Emit(Event::Limits(snap2)) = &second[0] else {
            panic!("expected Limits, got {second:?}");
        };
        assert_eq!(snap2.windows.len(), 2);
        assert_eq!(snap2.windows[0].id, "five-hour");
        assert_eq!(snap2.windows[1].id, "weekly-opus");
        assert_eq!(snap2.windows[1].model.as_deref(), Some("opus"));

        // Rejected emits both updated Limits (100%) and LimitReached with ISO reset time.
        let actions = s.on_line(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"five_hour","resetsAt":1735689600,"message":"5h usage limit hit"}}"#,
        );
        assert_eq!(actions.len(), 2);
        let Action::Emit(Event::Limits(snap3)) = &actions[0] else {
            panic!("expected Limits first, got {actions:?}");
        };
        assert_eq!(snap3.windows[0].used_percent, 100.0);
        assert_eq!(
            actions[1],
            Action::Emit(Event::LimitReached {
                reset_at: Some("2025-01-01T00:00:00Z".into()),
                message: "5h usage limit hit".into(),
            })
        );
        // Subsequent error result does not duplicate LimitReached.
        let done = s.on_line(
            r#"{"type":"result","subtype":"error","is_error":true,"result":"Usage limit reached"}"#,
        );
        assert_eq!(done, [Action::Failed("Usage limit reached".into())]);
    }

    #[test]
    fn error_result_rate_limit_emits_limit_reached() {
        let mut s = Session::new(Options::default());
        s.start();
        s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{}}}"#,
        );
        s.prompt("hi");
        let done = s.on_line(
            r#"{"type":"result","subtype":"error","is_error":true,"result":"429 rate limit exceeded"}"#,
        );
        assert_eq!(
            done,
            [
                Action::Emit(Event::LimitReached {
                    reset_at: None,
                    message: "429 rate limit exceeded".into(),
                }),
                Action::Failed("429 rate limit exceeded".into()),
            ]
        );
    }

    /// A session in a prompt, rooted at `root`.
    fn prompting_in(root: &str) -> Session {
        let mut s = Session::new(Options {
            root: Some(root.into()),
            ..Options::default()
        });
        s.start();
        s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{}}}"#,
        );
        s.prompt("edit");
        s
    }

    fn file_changes(actions: &[Action]) -> Vec<(String, Option<String>)> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Emit(Event::FileChanged { path, diff }) => {
                    Some((path.clone(), diff.clone()))
                }
                _ => None,
            })
            .collect()
    }

    const EDIT_RESULT: &str = r#"{"filePath":"C:\\work\\src\\a.rs","structuredPatch":[{"oldStart":4,"oldLines":1,"newStart":4,"newLines":1,"lines":["-x","+y"]}]}"#;

    #[test]
    fn edits_report_windows_paths_relative_to_the_root() {
        let mut s = prompting_in("C:\\work\\");
        let out = s.on_line(&format!(
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t1","content":"ok"}}]}},"tool_use_result":{EDIT_RESULT}}}"#
        ));
        assert_eq!(
            file_changes(&out),
            [(
                "src/a.rs".to_owned(),
                Some("--- a/src/a.rs\n+++ b/src/a.rs\n@@ -4,1 +4,1 @@\n-x\n+y\n".to_owned())
            )]
        );
    }

    #[test]
    fn a_file_outside_the_root_keeps_its_absolute_path() {
        assert_eq!(
            relative(Some("/work"), "/workspace/a.rs"),
            "/workspace/a.rs"
        );
        assert_eq!(relative(Some("/work/"), "/work/a.rs"), "a.rs");
        assert_eq!(relative(Some("/work"), "/work"), "/work");
        assert_eq!(relative(None, "/work/a.rs"), "/work/a.rs");
    }

    #[test]
    fn failed_or_ambiguous_results_report_no_change() {
        let mut s = prompting_in("C:\\work");
        // A failed edit changed nothing.
        let failed = s.on_line(&format!(
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"no match"}}]}},"tool_use_result":{EDIT_RESULT}}}"#
        ));
        assert!(file_changes(&failed).is_empty());
        // With two results in one message, `tool_use_result` cannot be matched to either.
        let two = s.on_line(&format!(
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t2","content":"ok"}},{{"type":"tool_result","tool_use_id":"t3","content":"ok"}}]}},"tool_use_result":{EDIT_RESULT}}}"#
        ));
        assert!(file_changes(&two).is_empty());
        // A result without a patch (a read, a command) is not a change.
        let read = s.on_line(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t4","content":"ok"}]},"tool_use_result":{"type":"text","file":{"filePath":"C:\\work\\a.rs"}}}"#,
        );
        assert!(file_changes(&read).is_empty());
    }

    #[test]
    fn multi_message_turn_resets_text_and_handles_non_streamed_thinking() {
        let mut s = Session::new(Options::default());
        s.start();
        s.on_line(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{}}}"#,
        );
        s.prompt("check files");

        // First assistant message: non-streamed thinking block + pre-tool narration + tool_use.
        s.on_line(
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}}}"#,
        );
        let narr = s.on_line(
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Let me check."}}}"#,
        );
        assert_eq!(
            narr,
            [Action::Emit(Event::TextDelta {
                text: "Let me check.".into()
            })]
        );
        let assistant = s.on_line(
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"Inspect a.rs"},{"type":"text","text":"Let me check."},{"type":"tool_use","id":"toolu_1","name":"Read","input":{"path":"a.rs"}}]}}"#,
        );
        assert_eq!(
            assistant,
            [
                Action::Emit(Event::ReasoningDelta {
                    text: "Inspect a.rs".into()
                }),
                Action::Emit(Event::ToolStarted {
                    call: "toolu_1".into(),
                    name: "Read".into(),
                    input: json!({"path": "a.rs"}),
                }),
            ]
        );

        // Tool completes, then second assistant message emits the final reply.
        let _ = s.on_line(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok","is_error":false}]}}"#,
        );
        s.on_line(
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"m2"}}}"#,
        );
        s.on_line(
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"All good."}}}"#,
        );
        let done = s.on_line(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"All good."}"#,
        );
        assert_eq!(
            done,
            [
                Action::Emit(Event::TextDone {
                    text: "All good.".into()
                }),
                Action::TurnDone,
            ]
        );
    }

    #[test]
    fn ask_user_question_maps_to_ask_and_returns_updated_input_answers() {
        let mut s = prompting_in("/workspace");
        let req_line = json!({
            "type": "control_request",
            "request_id": "req-ask-1",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "display_name": "AskUserQuestion",
                "requires_user_interaction": true,
                "input": {
                    "questions": [
                        {
                            "header": "Auth",
                            "question": "Which auth method?",
                            "multiSelect": false,
                            "options": [
                                { "label": "OAuth", "description": "Token based" },
                                { "label": "API key", "description": "Static key" }
                            ]
                        },
                        {
                            "header": "Scopes",
                            "question": "Which scopes?",
                            "multiSelect": true,
                            "options": [
                                { "label": "read" },
                                { "label": "write" }
                            ]
                        }
                    ]
                }
            }
        })
        .to_string();

        let actions = s.on_line(&req_line);
        assert_eq!(actions.len(), 1);
        let Action::Ask {
            request_id,
            kind,
            summary,
            detail,
            questions,
        } = &actions[0]
        else {
            panic!("expected Action::Ask, got {actions:?}");
        };
        assert_eq!(request_id, "req-ask-1");
        assert_eq!(kind, "question");
        assert_eq!(summary, "Auth, Scopes");
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].id, "q0");
        assert!(!questions[0].multi_select);
        assert!(questions[0].allow_other);
        assert_eq!(questions[1].id, "q1");
        assert!(questions[1].multi_select);

        let reply = s.answer_questions(
            request_id,
            detail,
            QuestionResponse::Answered(vec![
                QuestionAnswer {
                    question: "q0".into(),
                    values: vec!["OAuth".into()],
                },
                QuestionAnswer {
                    question: "q1".into(),
                    values: vec!["read".into(), "custom".into()],
                },
            ]),
        );
        let [Action::Write(line)] = reply.as_slice() else {
            panic!("expected Write, got {reply:?}");
        };
        let written: Value = serde_json::from_str(line).unwrap();
        assert_eq!(written["type"], "control_response");
        assert_eq!(written["response"]["request_id"], "req-ask-1");
        let resp = &written["response"]["response"];
        assert_eq!(resp["behavior"], "allow");
        assert_eq!(
            resp["updatedInput"]["answers"],
            json!({
                "Which auth method?": "OAuth",
                "Which scopes?": "read, custom"
            })
        );
        assert_eq!(
            resp["updatedInput"]["questions"].as_array().unwrap().len(),
            2
        );

        // Declined and cancelled paths.
        let declined = s.answer_questions("req-ask-2", detail, QuestionResponse::Declined);
        let [Action::Write(line)] = declined.as_slice() else {
            panic!()
        };
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["response"]["response"]["behavior"], "deny");

        let cancelled = s.answer_questions("req-ask-3", detail, QuestionResponse::Cancelled);
        let [Action::Write(line)] = cancelled.as_slice() else {
            panic!()
        };
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["response"]["response"]["behavior"], "deny");
        assert_eq!(v["response"]["response"]["interrupt"], true);
    }

    #[test]
    fn malformed_ask_user_question_falls_back_to_plain_approval() {
        let mut s = prompting_in("/workspace");
        let req_line = json!({
            "type": "control_request",
            "request_id": "req-ask-bad",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "display_name": "AskUserQuestion",
                "input": { "questions": [] }
            }
        })
        .to_string();
        let actions = s.on_line(&req_line);
        assert!(matches!(actions.as_slice(), [Action::Approve { .. }]));
    }
}
