//! `kumikit.provider-codex`: runs OpenAI Codex CLI directly over its `codex app-server`
//! stdio JSON-RPC protocol (`docs/spec/05-providers.md`).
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

use crate::config::{Config, McpServerSpec, PermissionMode};
use crate::stream::{
    Action, Attachment, EffortChoice, Options, Session, extract_models, supports_steer,
};
use crate::usage::{AccountStatus, Limits, parse_account_response, parse_rate_limits_response};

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
    let Ok(manifest) = serde_json::from_str::<Value>(&manifest_text) else {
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

struct Codex;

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
    let json = |v: &Value| v.to_string();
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
        S::Plugin { kind, data } => Event::Plugin(events::PluginEvent {
            kind,
            data: json(&data),
        }),
        S::Limits(_) | S::CommandsAvailable { .. } => Event::Plugin(events::PluginEvent {
            kind: "codex.session".into(),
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
            if self.session.is_prompting() && self.session.steer_supported() {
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
                    Ok(Input::Eof) => return Err(err(ErrorCode::Io, "Codex app-server exited")),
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
                    queue.extend(self.session.decide(&request_id, decision).into_iter().rev());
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
                            .answer_questions(&request_id, response)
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

/// Short-lived JSON-RPC helper for `list-models` and `read-limits` probes.
struct ProbeClient {
    child: Child,
    buf: Vec<u8>,
    next_id: u64,
}

impl ProbeClient {
    fn spawn(cfg: &Config) -> Result<Self, Error> {
        let child = process::spawn(&SpawnRequest {
            program: cfg.command.clone(),
            args: cfg.app_server_args(),
            cwd: None,
            env: cfg.spawn_env(None),
            secret_env: cfg.secret_env.clone().into_iter().collect(),
        })?;
        Ok(Self {
            child,
            buf: Vec::new(),
            next_id: 0,
        })
    }

    fn write_json(&mut self, v: &Value) -> Result<(), Error> {
        let mut s = v.to_string();
        s.push('\n');
        self.child.write_stdin(s.as_bytes())
    }

    fn read_line(&mut self) -> Result<Option<String>, Error> {
        loop {
            if let Some(line) = take_line(&mut self.buf, false) {
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            match self.child.read_stdout(64 * 1024)? {
                Some(chunk) => self.buf.extend_from_slice(&chunk),
                None => {
                    return Ok(take_line(&mut self.buf, true)
                        .map(|l| String::from_utf8_lossy(&l).into_owned()));
                }
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        self.next_id += 1;
        let id = self.next_id;
        self.write_json(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))?;
        for _ in 0..256 {
            let Some(line) = self.read_line()? else {
                return Err(err(ErrorCode::Io, "Codex app-server exited"));
            };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg["id"].as_u64() == Some(id) {
                if let Some(e) = msg.get("error") {
                    let message = e["message"]
                        .as_str()
                        .unwrap_or("Codex request failed")
                        .to_owned();
                    return Err(err(ErrorCode::Internal, message));
                }
                return Ok(msg["result"].clone());
            }
        }
        Err(err(ErrorCode::Io, "Codex app-server did not answer"))
    }

    fn initialize(&mut self) -> Result<Value, Error> {
        let res = self.call(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "kumikit",
                    "title": "Kumikit",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "capabilities": null,
            }),
        )?;
        self.write_json(&json!({ "method": "initialized" }))?;
        Ok(res)
    }

    fn close(self) {
        self.child.close_stdin();
        self.child.kill();
    }
}

fn config(provider: &ProviderRef) -> Result<Config, Error> {
    Config::from_option(provider.config.as_deref()).map_err(|e| err(ErrorCode::InvalidArgument, e))
}

fn effort_label(level: &str) -> String {
    match level {
        "none" => "None".into(),
        "minimal" => "Minimal".into(),
        "low" => "Low".into(),
        "medium" => "Medium".into(),
        "high" => "High".into(),
        "xhigh" => "Extra high".into(),
        "max" => "Max".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

/// Builds the Kumikit model settings (`effort`) for a Codex model from its
/// `supportedReasoningEfforts` and `defaultReasoningEffort`.
pub fn codex_model_options(
    supported: &[EffortChoice],
    default_effort: Option<&str>,
) -> Vec<ModelOption> {
    if supported.is_empty() {
        return Vec::new();
    }
    let values: Vec<OptionValue> = supported
        .iter()
        .map(|e| OptionValue {
            value: e.value.clone(),
            label: effort_label(&e.value),
            description: e.description.clone(),
        })
        .collect();
    let default = default_effort
        .filter(|d| supported.iter().any(|e| e.value == *d))
        .map(str::to_owned);
    vec![ModelOption {
        id: "effort".into(),
        label: "Effort".into(),
        kind: Some("effort".into()),
        values,
        default,
    }]
}

/// Probes a short-lived `codex app-server --stdio` for its model catalog (`model/list`).
fn probe_models(cfg: &Config) -> Option<Vec<Model>> {
    let mut client = ProbeClient::spawn(cfg).ok()?;
    let init = match client.initialize() {
        Ok(v) => v,
        Err(_) => {
            client.close();
            return None;
        }
    };
    let can_steer = supports_steer(&init);

    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..16 {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let Ok(resp) = client.call("model/list", params) else {
            break;
        };
        let (page, next) = extract_models(&resp);
        for m in page {
            if !all
                .iter()
                .any(|existing: &stream::DiscoveredModel| existing.id == m.id)
            {
                all.push(m);
            }
        }
        if next.is_none() {
            break;
        }
        cursor = next;
    }
    client.close();

    if all.is_empty() {
        return None;
    }
    if let Some(pos) = all.iter().position(|m| m.is_default)
        && pos > 0
    {
        let item = all.remove(pos);
        all.insert(0, item);
    }

    Some(
        all.into_iter()
            .map(|m| {
                let mut caps = vec![
                    "tools".into(),
                    "approvals".into(),
                    "reasoning".into(),
                    "resume".into(),
                    "plan-mode".into(),
                ];
                if m.supports_images {
                    caps.push("images".into());
                }
                if can_steer {
                    caps.push("steer".into());
                }
                Model {
                    id: m.id,
                    label: m.label,
                    capabilities: caps,
                    options: codex_model_options(&m.supported_efforts, m.default_effort.as_deref()),
                }
            })
            .collect(),
    )
}

impl Plugin for Codex {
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

impl Provider for Codex {
    fn list_models(provider: ProviderRef) -> Result<Vec<Model>, Error> {
        let cfg = config(&provider)?;
        if !cfg.models.is_empty() {
            return Ok(cfg
                .fallback_models()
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
        Ok(cfg
            .fallback_models()
            .into_iter()
            .map(|m| Model {
                id: m.id,
                label: m.label,
                capabilities: m.capabilities,
                options: Vec::new(),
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
        let permission_mode = PermissionMode::from_option(
            cfg.options
                .iter()
                .find(|(k, _)| k == "permission-mode")
                .map(|(_, v)| v.as_str()),
        );
        let effort = models::chosen(&cfg.options, "effort").map(str::to_owned);
        let child = process::spawn(&SpawnRequest {
            program: config.command.clone(),
            args: config.app_server_args(),
            cwd: None,
            env: config.spawn_env(mcp.as_ref()),
            secret_env: config.secret_env.clone().into_iter().collect(),
        })?;
        let mut state = State {
            thread: cfg.thread,
            provider_id,
            session: Session::new(Options {
                cwd: cfg.workspace_root,
                model: (!cfg.model.is_empty()).then_some(cfg.model),
                effort,
                resume: cfg.resume,
                permission_mode,
                mcp,
                client_version: env!("CARGO_PKG_VERSION").into(),
            }),
            child,
            buf: Vec::new(),
        };
        let start = state.session.start();
        let id = match state.run(start) {
            Ok(Stop::Ready(id)) => id,
            Ok(Stop::TurnDone) => {
                state.child.close_stdin();
                state.child.kill();
                return Err(err(ErrorCode::Internal, "unexpected turn end"));
            }
            Err(e) => {
                state.child.close_stdin();
                state.child.kill();
                return Err(e);
            }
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

fn read_limits(provider: &ProviderRef) -> Result<Option<usage_contract::Limits>, Error> {
    let cfg = config(provider)?;
    let mut client = ProbeClient::spawn(&cfg)?;
    let res = (|| -> Result<Option<usage_contract::Limits>, Error> {
        let _ = client.initialize()?;
        let acct_resp = client.call("account/read", json!({}))?;
        let acct_info = match parse_account_response(&acct_resp) {
            AccountStatus::SignedOut => return Ok(None),
            AccountStatus::SignedIn(info) => info,
        };
        let limits_resp = client.call("account/rateLimits/read", json!({}))?;
        let Some(limits) = parse_rate_limits_response(&limits_resp, Some(&acct_info)) else {
            return Ok(None);
        };
        Ok(Some(contract_limits(limits)))
    })();
    client.close();
    res
}

kumikit_provider::export_provider!(Codex);

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::stream::{Question, QuestionAnswer, QuestionOption};

    #[test]
    fn builds_effort_model_option_with_default_preselected() {
        let choices = vec![
            EffortChoice {
                value: "low".into(),
                description: Some("Fast".into()),
            },
            EffortChoice {
                value: "medium".into(),
                description: Some("Balanced".into()),
            },
            EffortChoice {
                value: "xhigh".into(),
                description: Some("Deep".into()),
            },
        ];
        let opts = codex_model_options(&choices, Some("medium"));
        assert_eq!(opts.len(), 1);
        assert_eq!(opts[0].id, "effort");
        assert_eq!(opts[0].kind.as_deref(), Some("effort"));
        assert_eq!(opts[0].default.as_deref(), Some("medium"));
        assert_eq!(opts[0].values[2].label, "Extra high");
        assert_eq!(opts[0].values[0].description.as_deref(), Some("Fast"));
    }

    #[test]
    fn questions_map_to_adr_0052_form_and_round_trip_answers() {
        let qs = vec![
            Question {
                id: "mode".into(),
                header: Some("Mode".into()),
                question: "Which mode?".into(),
                options: vec![
                    QuestionOption {
                        label: "Fast".into(),
                        description: Some("Quick".into()),
                    },
                    QuestionOption {
                        label: "Deep".into(),
                        description: None,
                    },
                ],
                multi_select: false,
                allow_other: true,
            },
            Question {
                id: "note".into(),
                header: None,
                question: "Extra context?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_other: true,
            },
        ];
        let form = questions_to_form(&qs);
        assert_eq!(form["type"], "object");
        assert_eq!(form["required"], json!(["mode", "note"]));
        assert_eq!(form["properties"]["mode"]["title"], "Mode");
        assert_eq!(form["properties"]["mode"]["oneOf"][0]["const"], "Fast");
        assert_eq!(form["properties"]["mode"]["x-other"], true);
        assert_eq!(form["properties"]["note"]["type"], "string");
        assert!(form["properties"]["note"].get("oneOf").is_none());

        let parsed = parse_form_answers(&qs, r#"{"mode":"Deep","note":"none"}"#);
        assert_eq!(
            parsed,
            vec![
                QuestionAnswer {
                    question: "mode".into(),
                    values: vec!["Deep".into()],
                },
                QuestionAnswer {
                    question: "note".into(),
                    values: vec!["none".into()],
                },
            ]
        );
    }
}
