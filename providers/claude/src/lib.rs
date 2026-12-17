//! `kumikit.provider-claude`: runs Claude Code directly over its `stream-json` stdio
//! protocol (`docs/spec/05-providers.md`), and serves the `claude` provider backend so
//! manifest-only plugins can run Claude Code against Anthropic-compatible endpoints (see
//! `examples/deepseek`).
//!
//! Each session runs in its own WASM instance (ADR 0010). [`stream`] holds the protocol
//! translation free of I/O and is tested natively against recorded transcripts.

pub mod config;
pub mod stream;
pub mod usage;

use std::cell::RefCell;

use kumikit_provider::contracts::{agent_commands, usage as usage_contract};
use kumikit_provider::{
    Answer, AskRequest, CallContext, Child, Error, ErrorCode, Event, Model, ModelOption,
    ModelUsage, OptionValue, Plugin, Provider, ProviderRef, SessionConfig, SpawnRequest, UserInput,
    bus, events, models, process, steering, take_line,
};
use serde_json::{Map, Value, json};

use crate::config::{Config, McpServerSpec};
use crate::stream::{Action, Attachment, Options, Session};
use crate::usage::{CliUsageOutcome, Limits, parse_cli_usage_json, parse_get_usage_response};

fn split_attachments(raw: &str) -> (String, Vec<Attachment>) {
    const MARKER: &str = "[kumikit-attachments:";
    let Some(idx) = raw.rfind(MARKER) else {
        return (raw.to_owned(), Vec::new());
    };
    let rest = &raw[idx + MARKER.len()..];
    let Some(end) = rest.find(']') else {
        return (raw.to_owned(), Vec::new());
    };
    let manifest_path = &rest[..end];
    let Ok(manifest_text) = std::fs::read_to_string(manifest_path) else {
        return (raw.to_owned(), Vec::new());
    };
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&manifest_text) else {
        return (raw.to_owned(), Vec::new());
    };
    let Some(items) = manifest["attachments"].as_array() else {
        return (raw.to_owned(), Vec::new());
    };
    let attachments: Vec<Attachment> = items
        .iter()
        .filter_map(|item| {
            Some(Attachment {
                name: item["name"].as_str()?.to_owned(),
                mime_type: item["mimeType"].as_str()?.to_owned(),
                host_path: item["hostPath"].as_str()?.to_owned(),
                data: item["data"].as_str().map(str::to_owned),
            })
        })
        .collect();
    let clean = raw[..idx].trim_end_matches('\n').to_owned();
    (clean, attachments)
}

struct Claude;

struct State {
    thread: String,
    provider_id: String,
    session: Session,
    child: Child,
    buf: Vec<u8>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn err(code: ErrorCode, message: impl Into<String>) -> Error {
    Error::new(code, message)
}

fn is_cancelled(e: &Error) -> bool {
    e.code == ErrorCode::Cancelled
}

fn wit_event(e: stream::Event) -> Event {
    use stream::Event as S;
    let json = |v: &serde_json::Value| v.to_string();
    match e {
        S::TextDelta { text } => Event::TextDelta(text),
        S::TextDone { text } => Event::TextDone(text),
        S::ReasoningDelta { text } => Event::ReasoningDelta(text),
        S::ToolStarted { call, name, input } => Event::ToolStarted(events::ToolStarted {
            call,
            name,
            input: json(&input),
        }),
        S::ToolOutput { call, chunk } => Event::ToolOutput(events::ToolOutput { call, chunk }),
        S::ToolFinished { call, ok, result } => Event::ToolFinished(events::ToolFinished {
            call,
            ok,
            result: result.as_ref().map(json),
        }),
        S::FileChanged { path, diff } => Event::FileChanged(events::FileChanged { path, diff }),
        S::Usage {
            input_tokens,
            output_tokens,
            cached_input_tokens,
            cost,
            models,
        } => Event::Usage(events::Usage {
            input_tokens,
            output_tokens,
            cached_input_tokens: cached_input_tokens.unwrap_or(0),
            cost,
            models: models
                .into_iter()
                .map(|m| ModelUsage {
                    model: m.model,
                    input_tokens: m.input_tokens,
                    output_tokens: m.output_tokens,
                    cached_input_tokens: m.cached_input_tokens,
                    cost: m.cost,
                })
                .collect(),
        }),
        S::LimitReached { reset_at, message } => {
            Event::LimitReached(events::LimitReached { reset_at, message })
        }
        S::Limits(_) | S::CommandsAvailable { .. } => Event::Plugin(events::PluginEvent {
            kind: "claude.session".into(),
            data: "null".into(),
        }),
    }
}

fn contract_limits(l: Limits) -> usage_contract::Limits {
    usage_contract::Limits {
        plan: l.plan,
        account: l.account,
        account_url: l.account_url,
        windows: l
            .windows
            .into_iter()
            .map(|w| usage_contract::LimitWindow {
                id: w.id,
                label: w.label,
                group: w.group,
                used_percent: f64::from(w.used_percent),
                resets_at: w.resets_at,
                model: w.model,
            })
            .collect(),
    }
}

/// Maps ADR 0047 [`stream::Question`] records 1-to-1 into an ADR 0052 §7 JSON Schema form.
pub fn questions_to_form(questions: &[stream::Question]) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::with_capacity(questions.len());
    for q in questions {
        required.push(Value::String(q.id.clone()));
        let mut field = Map::new();
        if let Some(header) = &q.header {
            field.insert("title".into(), Value::String(header.clone()));
        }
        field.insert("description".into(), Value::String(q.question.clone()));
        let one_of: Vec<Value> = q
            .options
            .iter()
            .map(|o| {
                let mut entry = Map::new();
                entry.insert("const".into(), Value::String(o.label.clone()));
                if let Some(desc) = &o.description {
                    entry.insert("description".into(), Value::String(desc.clone()));
                }
                Value::Object(entry)
            })
            .collect();
        if q.options.is_empty() && !q.multi_select {
            field.insert("type".into(), Value::String("string".into()));
        } else if q.multi_select {
            field.insert("type".into(), Value::String("array".into()));
            field.insert("uniqueItems".into(), Value::Bool(true));
            field.insert("items".into(), json!({ "oneOf": one_of }));
            if q.allow_other {
                field.insert("x-other".into(), Value::Bool(true));
            }
        } else {
            field.insert("type".into(), Value::String("string".into()));
            field.insert("oneOf".into(), Value::Array(one_of));
            if q.allow_other {
                field.insert("x-other".into(), Value::Bool(true));
            }
        }
        properties.insert(q.id.clone(), Value::Object(field));
    }
    json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": required,
    })
}

/// Parses submitted ADR 0052 §7 form values back into [`stream::QuestionAnswer`] records.
pub fn parse_form_answers(
    questions: &[stream::Question],
    raw: &str,
) -> Vec<stream::QuestionAnswer> {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(questions.len());
    for q in questions {
        let Some(v) = obj.get(&q.id) else {
            continue;
        };
        let values = if q.multi_select {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        } else if let Some(s) = v.as_str() {
            vec![s.to_owned()]
        } else {
            Vec::new()
        };
        out.push(stream::QuestionAnswer {
            question: q.id.clone(),
            values,
        });
    }
    out
}

enum Stop {
    Ready(String),
    TurnDone,
}

enum Input {
    Line(String),
    Steer(UserInput),
    Eof,
}

impl State {
    fn read_next(&mut self) -> Result<Input, Error> {
        loop {
            if let Some(line) = take_line(&mut self.buf, false) {
                return Ok(Input::Line(String::from_utf8_lossy(&line).into_owned()));
            }
            if self.session.is_prompting() {
                match steering::read_stdout(&self.child, 64 * 1024)? {
                    steering::Read::Stdout(chunk) => self.buf.extend_from_slice(&chunk),
                    steering::Read::Input(input) => return Ok(Input::Steer(input)),
                    steering::Read::Eof => {
                        return Ok(match take_line(&mut self.buf, true) {
                            Some(l) => Input::Line(String::from_utf8_lossy(&l).into_owned()),
                            None => Input::Eof,
                        });
                    }
                }
            } else {
                match self.child.read_stdout(64 * 1024)? {
                    Some(chunk) => self.buf.extend_from_slice(&chunk),
                    None => {
                        return Ok(match take_line(&mut self.buf, true) {
                            Some(l) => Input::Line(String::from_utf8_lossy(&l).into_owned()),
                            None => Input::Eof,
                        });
                    }
                }
            }
        }
    }

    fn run(&mut self, mut queue: Vec<Action>) -> Result<Stop, Error> {
        queue.reverse();
        let mut cancelled = false;
        loop {
            let Some(action) = queue.pop() else {
                match self.read_next() {
                    Ok(Input::Line(l)) => {
                        queue.extend(self.session.on_line(&l).into_iter().rev());
                    }
                    Ok(Input::Steer(input)) => {
                        queue.extend(self.session.steer(&input.text).into_iter().rev());
                    }
                    Ok(Input::Eof) => return Err(err(ErrorCode::Io, "Claude Code exited")),
                    Err(e) if is_cancelled(&e) => {
                        cancelled = true;
                        queue.extend(self.session.cancel().into_iter().rev());
                    }
                    Err(e) => return Err(e),
                }
                continue;
            };
            match action {
                Action::Write(mut line) => {
                    line.push('\n');
                    self.child.write_stdin(line.as_bytes())?;
                }
                Action::Emit(stream::Event::CommandsAvailable { commands }) => {
                    if !self.thread.is_empty() {
                        let msg = agent_commands::CommandsMessage {
                            thread: self.thread.clone(),
                            commands: commands
                                .into_iter()
                                .map(|c| agent_commands::CommandInfo {
                                    name: c.name,
                                    description: c.description,
                                    hint: c.hint,
                                })
                                .collect(),
                        };
                        if let Ok(data) = serde_json::to_string(&msg) {
                            match bus::publish(&bus::Message {
                                topic: agent_commands::COMMANDS_TOPIC.into(),
                                scope: None,
                                kind: "commands".into(),
                                key: Some(self.thread.clone()),
                                data,
                            }) {
                                Ok(()) => {}
                                Err(_) if cancelled => {}
                                Err(e) if is_cancelled(&e) => {
                                    cancelled = true;
                                    queue.extend(self.session.cancel().into_iter().rev());
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                }
                Action::Emit(stream::Event::Limits(limits)) => {
                    if !self.provider_id.is_empty()
                        && let Ok(clean) = usage_contract::sanitize_limits(contract_limits(limits))
                    {
                        let snapshot = usage_contract::Snapshot {
                            provider: self.provider_id.clone(),
                            limits: Some(clean),
                            observed: None,
                        };
                        if let Ok(data) = serde_json::to_string(&snapshot) {
                            match bus::publish(&bus::Message {
                                topic: usage_contract::LIMITS_TOPIC.into(),
                                scope: None,
                                kind: "limits".into(),
                                key: Some(self.provider_id.clone()),
                                data,
                            }) {
                                Ok(()) => {}
                                Err(_) if cancelled => {}
                                Err(e) if is_cancelled(&e) => {
                                    cancelled = true;
                                    queue.extend(self.session.cancel().into_iter().rev());
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                }
                Action::Emit(e) => match events::emit(&wit_event(e)) {
                    Ok(()) => {}
                    Err(_) if cancelled => {}
                    Err(e) if is_cancelled(&e) => {
                        cancelled = true;
                        queue.extend(self.session.cancel().into_iter().rev());
                    }
                    Err(e) => return Err(e),
                },
                Action::Approve {
                    request_id,
                    kind,
                    summary,
                    detail,
                } => {
                    let decision = if cancelled {
                        stream::Decision::Cancelled
                    } else {
                        match events::ask(&AskRequest {
                            kind,
                            summary,
                            detail: Some(detail.to_string()),
                            form: None,
                        }) {
                            Ok(Answer::Allow(_)) => stream::Decision::Allow,
                            Ok(Answer::AllowAlways) => stream::Decision::AllowAlways,
                            Ok(Answer::Deny) => stream::Decision::Deny,
                            Err(e) if is_cancelled(&e) => {
                                cancelled = true;
                                queue.extend(self.session.cancel().into_iter().rev());
                                stream::Decision::Cancelled
                            }
                            Err(e) => return Err(e),
                        }
                    };
                    queue.extend(
                        self.session
                            .decide(&request_id, &detail, decision)
                            .into_iter()
                            .rev(),
                    );
                }
                Action::Ask {
                    request_id,
                    kind,
                    summary,
                    detail,
                    questions,
                } => {
                    let response = if cancelled {
                        stream::QuestionResponse::Cancelled
                    } else {
                        let form = questions_to_form(&questions);
                        match events::ask(&AskRequest {
                            kind,
                            summary,
                            detail: Some(detail.to_string()),
                            form: Some(form.to_string()),
                        }) {
                            Ok(Answer::Allow(Some(raw))) => stream::QuestionResponse::Answered(
                                parse_form_answers(&questions, &raw),
                            ),
                            Ok(Answer::Allow(None) | Answer::AllowAlways) => {
                                stream::QuestionResponse::Answered(Vec::new())
                            }
                            Ok(Answer::Deny) => stream::QuestionResponse::Declined,
                            Err(e) if is_cancelled(&e) => {
                                cancelled = true;
                                queue.extend(self.session.cancel().into_iter().rev());
                                stream::QuestionResponse::Cancelled
                            }
                            Err(e) => return Err(e),
                        }
                    };
                    queue.extend(
                        self.session
                            .answer_questions(&request_id, &detail, response)
                            .into_iter()
                            .rev(),
                    );
                }
                Action::Ready { session } => return Ok(Stop::Ready(session)),
                Action::TurnDone => return Ok(Stop::TurnDone),
                Action::Failed(m) => return Err(err(ErrorCode::Internal, m)),
            }
        }
    }
}

fn config(provider: &ProviderRef) -> Result<Config, Error> {
    Config::from_option(provider.config.as_deref()).map_err(|e| err(ErrorCode::InvalidArgument, e))
}

impl Plugin for Claude {
    fn activate() -> Result<(), Error> {
        Ok(())
    }

    fn deactivate() {
        STATE.with(|s| {
            if let Some(state) = s.borrow_mut().take() {
                state.child.kill();
            }
        });
    }

    fn handle(method: String, _params: String, ctx: CallContext) -> Result<String, Error> {
        let read_limits_method = format!(
            "{}/{}",
            usage_contract::CONTRACT,
            usage_contract::METHOD_READ_LIMITS
        );
        if method != read_limits_method {
            return Err(err(ErrorCode::NotFound, format!("no method {method}")));
        }
        let provider = ctx
            .provider
            .ok_or_else(|| err(ErrorCode::InvalidArgument, "read-limits requires provider"))?;
        let limits = read_limits(&provider)?;
        serde_json::to_string(&limits).map_err(|e| err(ErrorCode::Internal, e.to_string()))
    }
}

const DEFAULT_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

fn effort_option_value(level: &str) -> OptionValue {
    let (label, description) = match level {
        "low" => ("Low".to_owned(), Some("Fastest responses, light reasoning")),
        "medium" => ("Medium".to_owned(), Some("Balanced reasoning and speed")),
        "high" => (
            "High".to_owned(),
            Some("Deeper reasoning for complex tasks"),
        ),
        "xhigh" => (
            "Extra high".to_owned(),
            Some("Extended reasoning for hard tasks"),
        ),
        "max" => ("Max".to_owned(), Some("Maximum reasoning effort")),
        other => {
            let mut chars = other.chars();
            let cap = match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            };
            (cap, None)
        }
    };
    OptionValue {
        value: level.to_owned(),
        label,
        description: description.map(str::to_owned),
    }
}

/// Builds the Kumikit model settings (`effort`, `speed`) for a Claude Code model.
pub fn claude_model_options(
    supports_effort: Option<bool>,
    supported_levels: &[String],
    supports_fast_mode: Option<bool>,
) -> Vec<ModelOption> {
    let mut out = Vec::new();
    if supports_effort != Some(false) {
        let values: Vec<OptionValue> = if supported_levels.is_empty() {
            DEFAULT_EFFORT_LEVELS
                .iter()
                .map(|l| effort_option_value(l))
                .collect()
        } else {
            supported_levels
                .iter()
                .map(|l| effort_option_value(l))
                .collect()
        };
        out.push(ModelOption {
            id: "effort".into(),
            label: "Effort".into(),
            kind: Some("effort".into()),
            values,
            default: None,
        });
    }
    if supports_fast_mode != Some(false) {
        out.push(ModelOption {
            id: "speed".into(),
            label: "Speed".into(),
            kind: Some("speed".into()),
            values: vec![
                OptionValue {
                    value: "standard".into(),
                    label: "Standard".into(),
                    description: Some("Normal output speed".into()),
                },
                OptionValue {
                    value: "fast".into(),
                    label: "Fast".into(),
                    description: Some("Faster output (fast mode)".into()),
                },
            ],
            default: None,
        });
    }
    out
}

/// Probes Claude Code's `initialize` control response to discover the exact versioned
/// models available to the local CLI. Returns `None` if `claude` cannot be started or
/// reports no models, so `list_models` falls back cleanly to static aliases.
fn probe_models(config: &Config) -> Option<Vec<Model>> {
    let mut env: Vec<(String, String)> = config
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !env
        .iter()
        .any(|(k, _)| k == "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
    {
        env.push((
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
            "1".into(),
        ));
    }
    let child = process::spawn(&SpawnRequest {
        program: config.command.clone(),
        args: config.args_for("default", None, None),
        cwd: None,
        env,
        secret_env: config.secret_env.clone().into_iter().collect(),
    })
    .ok()?;
    let mut state = State {
        thread: String::new(),
        provider_id: String::new(),
        session: Session::new(Options::default()),
        child,
        buf: Vec::new(),
    };
    let start = state.session.start();
    let res = state.run(start);
    state.child.close_stdin();
    state.child.kill();
    let Ok(Stop::Ready(_)) = res else {
        return None;
    };
    let discovered = state.session.discovered_models();
    if discovered.is_empty() {
        return None;
    }
    let caps = vec![
        "tools".into(),
        "approvals".into(),
        "reasoning".into(),
        "resume".into(),
        "images".into(),
        "plan-mode".into(),
        "steer".into(),
    ];
    Some(
        discovered
            .iter()
            .map(|m| Model {
                id: m.id.clone(),
                label: m.label.clone(),
                capabilities: caps.clone(),
                options: claude_model_options(
                    m.supports_effort,
                    &m.supported_effort_levels,
                    m.supports_fast_mode,
                ),
            })
            .collect(),
    )
}

impl Provider for Claude {
    fn list_models(provider: ProviderRef) -> Result<Vec<Model>, Error> {
        let cfg = config(&provider)?;
        if !cfg.models.is_empty() {
            return Ok(cfg
                .models()
                .into_iter()
                .map(|m| Model {
                    id: m.id,
                    label: m.label,
                    capabilities: m.capabilities,
                    options: Vec::new(),
                })
                .collect());
        }
        if let Some(probed) = probe_models(&cfg) {
            return Ok(probed);
        }
        let fallback_opts = claude_model_options(None, &[], None);
        Ok(cfg
            .models()
            .into_iter()
            .map(|m| Model {
                id: m.id,
                label: m.label,
                capabilities: m.capabilities,
                options: fallback_opts.clone(),
            })
            .collect())
    }

    fn start_session(provider: ProviderRef, cfg: SessionConfig) -> Result<String, Error> {
        let config = config(&provider)?;
        let provider_id = format!("{}/{}", provider.plugin, provider.id);
        let mcp = cfg.mcp_server.map(|m| McpServerSpec {
            name: m.name,
            command: m.command,
            args: m.args,
            env: m.env,
        });
        let permission_mode = cfg
            .options
            .iter()
            .find(|(k, _)| k == "permission-mode")
            .map(|(_, v)| v.as_str());
        let effort = models::chosen(&cfg.options, "effort");
        let speed = models::chosen(&cfg.options, "speed");
        let child = process::spawn(&SpawnRequest {
            program: config.command.clone(),
            args: config.args_for_with_options(
                &cfg.model,
                cfg.resume.as_deref(),
                mcp.as_ref(),
                permission_mode,
                effort,
                speed,
            ),
            cwd: None,
            env: config.env.clone().into_iter().collect(),
            secret_env: config.secret_env.clone().into_iter().collect(),
        })?;
        let mut state = State {
            thread: cfg.thread,
            provider_id,
            session: Session::new(Options {
                resume: cfg.resume,
                root: Some(cfg.workspace_root),
            }),
            child,
            buf: Vec::new(),
        };
        let start = state.session.start();
        let id = match state.run(start)? {
            Stop::Ready(id) => id,
            Stop::TurnDone => return Err(err(ErrorCode::Internal, "unexpected turn end")),
        };
        STATE.with(|s| *s.borrow_mut() = Some(state));
        Ok(id)
    }

    fn send(_session: String, input: UserInput) -> Result<(), Error> {
        STATE.with(|s| {
            let mut guard = s.borrow_mut();
            let state = guard
                .as_mut()
                .ok_or_else(|| err(ErrorCode::Conflict, "no session is open"))?;
            let (text, attachments) = split_attachments(&input.text);
            let prompt = state.session.prompt_with_attachments(&text, &attachments);
            state.run(prompt).map(|_| ())
        })
    }

    fn end_session(_session: String) {
        STATE.with(|s| {
            if let Some(state) = s.borrow_mut().take() {
                state.child.close_stdin();
                state.child.kill();
            }
        });
    }
}

const CLI_USAGE_OUTPUT_LIMIT: usize = 256 * 1024;

fn has_non_subscription_override(cfg: &Config) -> bool {
    let is_override = |k: &str| {
        k.eq_ignore_ascii_case("ANTHROPIC_BASE_URL")
            || k.eq_ignore_ascii_case("ANTHROPIC_API_KEY")
            || k.eq_ignore_ascii_case("ANTHROPIC_AUTH_TOKEN")
    };
    cfg.env.keys().any(|k| is_override(k)) || cfg.secret_env.keys().any(|k| is_override(k))
}

fn quiet_probe_env(cfg: &Config) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = cfg
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (k, v) in [
        ("TERM", "dumb"),
        ("DISABLE_AUTOUPDATER", "1"),
        ("DISABLE_TELEMETRY", "1"),
        ("DISABLE_ERROR_REPORTING", "1"),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ] {
        if !env.iter().any(|(existing, _)| existing == k) {
            env.push((k.into(), v.into()));
        }
    }
    env
}

/// Asks Claude Code for account plan limits via its `get_usage` control request in
/// `stream-json` mode (no prompt is sent). Returns `None` if the request is unsupported
/// or returns no windows, so the caller can fall back to `claude -p /usage`.
fn read_limits_via_control_request(cfg: &Config) -> Option<Limits> {
    let child = process::spawn(&SpawnRequest {
        program: cfg.command.clone(),
        args: cfg.args_for("default", None, None),
        cwd: None,
        env: quiet_probe_env(cfg),
        secret_env: cfg.secret_env.clone().into_iter().collect(),
    })
    .ok()?;
    let mut state = State {
        thread: String::new(),
        provider_id: String::new(),
        session: Session::new(Options::default()),
        child,
        buf: Vec::new(),
    };
    let start = state.session.start();
    if !matches!(state.run(start), Ok(Stop::Ready(_))) {
        state.child.close_stdin();
        state.child.kill();
        return None;
    }
    let req_id = "req-usage-1";
    let mut req = serde_json::json!({
        "type": "control_request",
        "request_id": req_id,
        "request": {
            "subtype": "get_usage",
            "skip_behaviors": true,
        }
    })
    .to_string();
    req.push('\n');
    if state.child.write_stdin(req.as_bytes()).is_err() {
        state.child.close_stdin();
        state.child.kill();
        return None;
    }
    let account = state.session.account_info().cloned();
    let mut found = None;
    for _ in 0..64 {
        let Ok(Input::Line(line)) = state.read_next() else {
            break;
        };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if msg["type"].as_str() == Some("control_response")
            && msg["response"]["request_id"].as_str() == Some(req_id)
        {
            if msg["response"]["subtype"].as_str() == Some("success") {
                found = parse_get_usage_response(&msg["response"]["response"], account.as_ref());
            }
            break;
        }
    }
    state.child.close_stdin();
    state.child.kill();
    found
}

/// Fallback when `get_usage` is unavailable: runs `claude -p /usage --output-format json`
/// with all tools disabled and `--max-turns 1` (no model call).
fn read_limits_via_cli_fallback(cfg: &Config) -> Result<Option<Limits>, Error> {
    let mut args = cfg.args.clone();
    args.extend([
        "-p".to_owned(),
        "/usage".to_owned(),
        "--output-format".to_owned(),
        "json".to_owned(),
        "--safe-mode".to_owned(),
        "--no-session-persistence".to_owned(),
        "--tools".to_owned(),
        String::new(),
        "--max-turns".to_owned(),
        "1".to_owned(),
    ]);
    let child = process::spawn(&SpawnRequest {
        program: cfg.command.clone(),
        args,
        cwd: None,
        env: quiet_probe_env(cfg),
        secret_env: cfg.secret_env.clone().into_iter().collect(),
    })?;
    child.close_stdin();
    let mut stdout = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = child.read_stdout(64 * 1024)? {
        if stdout.len().saturating_add(chunk.len()) > CLI_USAGE_OUTPUT_LIMIT {
            truncated = true;
            break;
        }
        stdout.extend_from_slice(&chunk);
    }
    if truncated {
        child.kill();
        return Err(err(
            ErrorCode::Limit,
            "Claude Code /usage output exceeded size limit",
        ));
    }
    let _ = child.wait();
    match parse_cli_usage_json(&stdout) {
        CliUsageOutcome::Found(limits) => Ok(Some(limits)),
        CliUsageOutcome::NoSubscription => Ok(None),
        CliUsageOutcome::Unavailable => {
            Err(err(ErrorCode::Io, "Claude Code did not return plan limits"))
        }
    }
}

fn read_limits(provider: &ProviderRef) -> Result<Option<usage_contract::Limits>, Error> {
    let cfg = config(provider)?;
    if has_non_subscription_override(&cfg) {
        return Ok(None);
    }
    if let Some(limits) = read_limits_via_control_request(&cfg) {
        return Ok(Some(contract_limits(limits)));
    }
    read_limits_via_cli_fallback(&cfg).map(|opt| opt.map(contract_limits))
}

kumikit_provider::export_provider!(Claude);

#[cfg(test)]
mod tests {
    use super::{claude_model_options, parse_form_answers, questions_to_form};
    use crate::stream::{Question, QuestionAnswer, QuestionOption};

    #[test]
    fn claude_options_default_to_effort_and_speed_and_respect_flags() {
        let opts = claude_model_options(None, &[], None);
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].id, "effort");
        assert_eq!(opts[0].kind.as_deref(), Some("effort"));
        let effort_vals: Vec<&str> = opts[0].values.iter().map(|v| v.value.as_str()).collect();
        assert_eq!(effort_vals, ["low", "medium", "high", "xhigh", "max"]);
        assert_eq!(opts[1].id, "speed");
        assert_eq!(opts[1].kind.as_deref(), Some("speed"));
        let speed_vals: Vec<&str> = opts[1].values.iter().map(|v| v.value.as_str()).collect();
        assert_eq!(speed_vals, ["standard", "fast"]);

        let custom = claude_model_options(Some(true), &["low".into(), "high".into()], Some(false));
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].id, "effort");
        assert_eq!(custom[0].values.len(), 2);

        let none = claude_model_options(Some(false), &[], Some(false));
        assert!(none.is_empty());
    }

    #[test]
    fn questions_map_to_adr_0052_form_and_round_trip_answers() {
        let qs = vec![
            Question {
                id: "auth".into(),
                header: Some("Auth".into()),
                question: "Which auth?".into(),
                options: vec![
                    QuestionOption {
                        label: "OAuth".into(),
                        description: Some("Token based".into()),
                    },
                    QuestionOption {
                        label: "API key".into(),
                        description: None,
                    },
                ],
                multi_select: false,
                allow_other: true,
            },
            Question {
                id: "scopes".into(),
                header: None,
                question: "Which scopes?".into(),
                options: vec![
                    QuestionOption {
                        label: "read".into(),
                        description: None,
                    },
                    QuestionOption {
                        label: "write".into(),
                        description: None,
                    },
                ],
                multi_select: true,
                allow_other: false,
            },
            Question {
                id: "note".into(),
                header: Some("Note".into()),
                question: "Anything else?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_other: true,
            },
        ];
        let form = questions_to_form(&qs);
        assert_eq!(form["type"], "object");
        assert_eq!(
            form["required"],
            serde_json::json!(["auth", "scopes", "note"])
        );
        assert_eq!(form["properties"]["auth"]["title"], "Auth");
        assert_eq!(form["properties"]["auth"]["description"], "Which auth?");
        assert_eq!(form["properties"]["auth"]["oneOf"][0]["const"], "OAuth");
        assert_eq!(
            form["properties"]["auth"]["oneOf"][0]["description"],
            "Token based"
        );
        assert_eq!(form["properties"]["auth"]["x-other"], true);
        assert_eq!(form["properties"]["scopes"]["type"], "array");
        assert_eq!(form["properties"]["scopes"]["uniqueItems"], true);
        assert!(form["properties"]["scopes"].get("x-other").is_none());
        assert_eq!(form["properties"]["note"]["type"], "string");
        assert!(form["properties"]["note"].get("oneOf").is_none());

        let parsed = parse_form_answers(
            &qs,
            r#"{"auth":"OAuth","scopes":["read","write"],"note":"hello"}"#,
        );
        assert_eq!(
            parsed,
            vec![
                QuestionAnswer {
                    question: "auth".into(),
                    values: vec!["OAuth".into()],
                },
                QuestionAnswer {
                    question: "scopes".into(),
                    values: vec!["read".into(), "write".into()],
                },
                QuestionAnswer {
                    question: "note".into(),
                    values: vec!["hello".into()],
                },
            ]
        );
    }
}
