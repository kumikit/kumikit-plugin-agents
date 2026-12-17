//! End-to-end tests of every declarative provider (exit criterion E1), against a real
//! `kumikit serve` built from the pinned kumikit checkout (`KUMIKIT_DIR`):
//! - each `providers/<name>` packs (manifest and README only, as published), installs and
//!   enables next to `kumikit.provider-acp`;
//! - each recorded transcript replays through `fake-acp-agent replay` and provider-acp in
//!   that core, answering approvals as the recorded user did, and gives the event kinds of
//!   `tests/expected/<transcript>.json` between the kernel's `turn.started` and `turn.ended`.
//!
//! The ignored `live_*` tests send one cheap prompt to each real installed CLI
//! (`cargo test -p kumikit-agents-e2e -- --ignored`); they use your sign-in.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kumikit_agents_harness::{Provider, providers, transcripts};
use serde_json::{Value, json};
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(60);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn exe(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// What the tests need from a built kumikit checkout.
struct Bins {
    kumikit: PathBuf,
    fake_agent: PathBuf,
    acp_dir: PathBuf,
    acp_wasm: PathBuf,
    usage_dir: PathBuf,
    usage_wasm: PathBuf,
}

impl Bins {
    fn locate() -> Self {
        let k = std::env::var_os("KUMIKIT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| repo_root().parent().unwrap().join("kumikit"));
        let b = Bins {
            kumikit: k.join("target/debug").join(exe("kumikit")),
            fake_agent: k
                .join("target/kumikit-test/release")
                .join(exe("fake-acp-agent")),
            acp_dir: k.join("plugins/provider-acp"),
            acp_wasm: k.join("target/kumikit-test/wasm32-wasip2/release/kumikit_provider_acp.wasm"),
            usage_dir: k.join("plugins/usage"),
            usage_wasm: k.join("target/kumikit-test/wasm32-wasip2/release/kumikit_usage.wasm"),
        };
        for f in [&b.kumikit, &b.fake_agent, &b.acp_wasm] {
            assert!(
                f.is_file(),
                "{} is missing: set KUMIKIT_DIR to a kumikit checkout built with \
                 `cargo build -p kumikit-core -p kumikit-test-plugins`",
                f.display()
            );
        }
        b
    }

    fn pack(&self, dir: &Path, out: &Path) {
        let o = Command::new(&self.kumikit)
            .args(["plugin", "pack"])
            .arg(dir)
            .arg("-o")
            .arg(out)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "kumikit plugin pack {}: {}",
            dir.display(),
            String::from_utf8_lossy(&o.stderr)
        );
    }
}

/// A core of its own (socket and data directory in a temp dir) and a client connected
/// through `kumikit bridge`.
struct Core {
    tmp: TempDir,
    workspace: PathBuf,
    core: Child,
    bridge: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    next_id: u64,
    events: Vec<Value>,
}

impl Core {
    fn start(bins: &Bins, path_first: Option<&Path>) -> Self {
        let tmp = tempfile::Builder::new().prefix("kka").tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The core refuses a socket directory others can read.
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = if cfg!(windows) {
            format!(
                r"\\.\pipe\kka-{}",
                tmp.path().file_name().unwrap().to_string_lossy()
            )
        } else {
            tmp.path().join("s.sock").to_string_lossy().into_owned()
        };
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("README.md"), "# Demo\n").unwrap();

        let mut cmd = Command::new(&bins.kumikit);
        cmd.args(["serve", "--socket", &socket, "--data-dir"])
            .arg(tmp.path().join("data"))
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(dir) = path_first {
            let mut paths = vec![dir.to_path_buf()];
            paths.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));
            cmd.env("PATH", std::env::join_paths(paths).unwrap());
        }
        let mut core = cmd.spawn().unwrap();
        let stdout = core.stdout.take().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::spawn(move || {
            // Keep reading after `ready`, so the core never writes to a closed pipe.
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("ready") {
                    let _ = ready_tx.send(());
                }
            }
        });
        ready_rx
            .recv_timeout(DEADLINE)
            .expect("kumikit serve printed no `ready` in time");

        let mut bridge = Command::new(&bins.kumikit)
            .args(["bridge", "--socket", &socket])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = bridge.stdin.take().unwrap();
        let out = bridge.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let mut c = Core {
            tmp,
            workspace,
            core,
            bridge,
            stdin,
            rx,
            next_id: 0,
            events: Vec::new(),
        };
        c.call(
            "core.hello",
            json!({ "protocol": "0.25", "client": { "name": "kumikit-agents-e2e", "version": "0" } }),
        );
        c
    }

    fn recv(&mut self, deadline: Instant) -> Value {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("deadline passed");
        self.rx
            .recv_timeout(left)
            .expect("no message from the core before the deadline")
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        let deadline = Instant::now() + DEADLINE;
        loop {
            let m = self.recv(deadline);
            if m["method"] == "events.event" {
                self.events.push(m["params"].clone());
            } else if m["id"] == json!(id) {
                assert!(m.get("error").is_none(), "{method}: {}", m["error"]);
                return m["result"].clone();
            }
        }
    }

    fn event(&mut self, topic: &str, deadline: Instant) -> Value {
        if let Some(i) = self.events.iter().position(|e| e["topic"] == topic) {
            return self.events.remove(i);
        }
        loop {
            let m = self.recv(deadline);
            if m["method"] == "events.event" {
                if m["params"]["topic"] == topic {
                    return m["params"].clone();
                }
                self.events.push(m["params"].clone());
            }
        }
    }

    fn install(&mut self, kkp: &Path) -> Value {
        let p = self.call("plugin.install", json!({ "path": kkp }))["plugin"].clone();
        self.call(
            "plugin.enable",
            json!({ "plugin": p["id"], "grant": p["requested"] }),
        )["plugin"]
            .clone()
    }

    /// Packs and installs `files` (name, source) as a plugin.
    fn install_files(&mut self, bins: &Bins, name: &str, files: &[(&str, &Path)]) -> Value {
        let dir = self.tmp.path().join("pkg").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for (to, from) in files {
            std::fs::copy(from, dir.join(to)).unwrap();
        }
        let kkp = self.tmp.path().join(format!("{name}.kkp"));
        bins.pack(&dir, &kkp);
        self.install(&kkp)
    }

    fn install_provider_acp(&mut self, bins: &Bins) {
        let (manifest, schema) = (
            bins.acp_dir.join("plugin.toml"),
            bins.acp_dir.join("acp.schema.json"),
        );
        self.install_files(
            bins,
            "provider-acp",
            &[
                ("plugin.toml", &manifest),
                ("acp.schema.json", &schema),
                ("plugin.wasm", &bins.acp_wasm),
            ],
        );
    }

    fn install_usage_if_available(&mut self, bins: &Bins) -> bool {
        let manifest = bins.usage_dir.join("plugin.toml");
        if !manifest.is_file() || !bins.usage_wasm.is_file() {
            return false;
        }
        self.install_files(
            bins,
            "usage",
            &[
                ("plugin.toml", &manifest),
                ("plugin.wasm", &bins.usage_wasm),
            ],
        );
        true
    }

    /// A provider as published: its manifest, README, icon and optional reader WASM.
    fn install_provider(&mut self, bins: &Bins, p: &Provider) -> Value {
        let (manifest, readme, icon) = (
            p.dir.join("plugin.toml"),
            p.dir.join("README.md"),
            p.dir.join("icon.svg"),
        );
        let mut files: Vec<(&str, PathBuf)> = vec![
            ("plugin.toml", manifest),
            ("README.md", readme),
            ("icon.svg", icon),
        ];
        if let Some(wasm_name) = &p.wasm {
            let built = repo_root().join(format!(
                "target/wasm32-wasip2/release/kumikit_provider_{}.wasm",
                p.name.replace('-', "_")
            ));
            assert!(
                built.is_file(),
                "{} is missing: run `cargo build --target wasm32-wasip2 --release -p kumikit-provider-{}`",
                built.display(),
                p.name
            );
            files.push((wasm_name.as_str(), built));
        }
        let refs: Vec<(&str, &Path)> = files.iter().map(|(n, p)| (*n, p.as_path())).collect();
        self.install_files(bins, &p.name, &refs)
    }

    fn open_workspace(&mut self) -> String {
        let ws = self.workspace.clone();
        self.call("workspace.open", json!({ "path": ws }))["workspace"]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Starts a thread on `provider`, sends `text` and returns its topic.
    fn send(&mut self, workspace: &str, provider: &str, text: &str) -> String {
        let t = self.call(
            "thread.create",
            json!({ "workspace": workspace, "provider": provider }),
        );
        let id = t["thread"]["id"].as_str().unwrap().to_owned();
        let topic = format!("thread:{id}");
        self.call("events.subscribe", json!({ "topic": topic, "after": 0 }));
        self.call(
            "thread.send",
            json!({ "thread": id, "input": { "text": text } }),
        );
        topic
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.bridge.kill();
        let _ = self.bridge.wait();
        let _ = self.core.kill();
        let _ = self.core.wait();
    }
}

/// The recorded user's answers to the agent's permission requests, in order.
fn recorded_decisions(transcript: &Path) -> Vec<&'static str> {
    let mut options: HashMap<String, Value> = HashMap::new();
    let mut out = Vec::new();
    for line in std::fs::read_to_string(transcript)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
    {
        let e: Value = serde_json::from_str(line).unwrap();
        let m = &e["message"];
        if e["from"] == "agent" && m["method"] == "session/request_permission" {
            options.insert(m["id"].to_string(), m["params"]["options"].clone());
        } else if e["from"] == "client" && m.get("method").is_none() {
            let chosen = &m["result"]["outcome"]["optionId"];
            let kind = options[&m["id"].to_string()]
                .as_array()
                .and_then(|o| o.iter().find(|o| &o["optionId"] == chosen))
                .and_then(|o| o["kind"].as_str())
                .unwrap_or("reject_once");
            out.push(match kind {
                "allow_once" => "allow",
                "allow_always" => "allow_always",
                _ => "deny",
            });
        }
    }
    out
}

/// The kernel event kinds of a turn: the adapter's expected events between `turn.started`
/// and `turn.ended`.
fn expected_kinds(path: &Path) -> Vec<String> {
    let log: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut out = vec!["turn.started".to_owned()];
    for e in log {
        if e.get("approve").is_some() || e.get("ask").is_some() {
            out.extend([
                "approval.requested".to_owned(),
                "approval.resolved".to_owned(),
            ]);
        } else if let Some(kind) = e["event"].as_str() {
            if kind == "limits" {
                // `emit-limits` publishes on the `usage` topic, not the thread log.
                continue;
            }
            out.push(if kind == "plugin" {
                "plugin.event".to_owned()
            } else {
                kind.replacen('_', ".", 1)
            });
        }
    }
    out.push("turn.ended".into());
    out
}

/// A manifest-only plugin with one provider per transcript of `p`, each replaying it with
/// `p`'s ACP options.
fn replay_manifest(p: &Provider, id: &str) -> String {
    let mut entries = Vec::new();
    for (stem, path) in transcripts(p) {
        let file = std::fs::canonicalize(path)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "\\\\");
        let mut extra = String::new();
        if let Some(m) = &p.mode {
            extra.push_str(&format!(", mode = \"{m}\""));
        }
        if let Some(a) = &p.auth_method {
            extra.push_str(&format!(", auth-method = \"{a}\""));
        }
        entries.push(format!(
            "  {{ id = \"{stem}\", name = \"{stem}\", acp = {{ command = \"fake-acp-agent\", args = [\"replay\", \"{file}\"]{extra} }} }},"
        ));
    }
    format!(
        "id = \"{id}\"\nname = \"Replay\"\nversion = \"0.1.0\"\nkind = [\"provider\"]\napi = \"^0.2\"\n\
         [permissions]\nspawn = [\"fake-acp-agent\"]\ntools = true\n[contributes]\nproviders = [\n{}\n]\n",
        entries.join("\n")
    )
}

#[test]
fn every_provider_installs_and_its_recordings_replay_through_a_real_core() {
    let bins = Bins::locate();
    let mut core = Core::start(&bins, bins.fake_agent.parent());
    core.install_provider_acp(&bins);
    let ws = core.open_workspace();

    let all = providers(&repo_root()).unwrap();
    assert!(!all.is_empty());
    for p in &all {
        let installed = core.install_provider(&bins, p);
        assert!(
            installed["contributes"]["providers"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "{}: no providers in {installed}",
            p.name
        );
        let plist = core.call("provider.list", json!({}));
        let entry = plist["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["plugin"] == installed["id"])
            .unwrap_or_else(|| panic!("{} missing from provider.list: {plist}", installed["id"]));
        assert!(
            entry["icon"]
                .as_str()
                .is_some_and(|s| s.starts_with("data:image/svg+xml;base64,")),
            "{} icon missing or not SVG data URL: {entry}",
            installed["id"]
        );

        let id = format!("test.replay-{}", p.name);
        let manifest = core.tmp.path().join(format!("{}.toml", p.name));
        std::fs::write(&manifest, replay_manifest(p, &id)).unwrap();
        core.install_files(
            &bins,
            &format!("replay-{}", p.name),
            &[("plugin.toml", &manifest)],
        );

        for (stem, path) in transcripts(p) {
            let expected = p.dir.join("tests/expected").join(format!("{stem}.json"));
            let mut answers = recorded_decisions(&path).into_iter();
            let topic = core.send(&ws, &format!("{id}/{stem}"), "replay");
            let deadline = Instant::now() + DEADLINE;
            let mut kinds = Vec::new();
            loop {
                let e = core.event(&topic, deadline);
                let kind = e["kind"].as_str().unwrap().to_owned();
                if kind == "approval.requested" {
                    let answer = answers
                        .next()
                        .unwrap_or_else(|| panic!("{stem}: an approval no one recorded"));
                    let approval = e["data"]["approval"]["id"].clone();
                    core.call(
                        "thread.respondApproval",
                        json!({ "approval": approval, "decision": answer }),
                    );
                }
                kinds.push(kind.clone());
                if kind == "turn.ended" {
                    assert_eq!(e["data"]["outcome"], "done", "{stem}: {e}");
                    break;
                }
            }
            assert_eq!(kinds, expected_kinds(&expected), "{stem}");
        }
    }
}

/// One prompt through the real CLI of `name`, which must answer with the asked words.
fn live(name: &str) {
    let bins = Bins::locate();
    let mut core = Core::start(&bins, None);
    core.install_provider_acp(&bins);
    let p = providers(&repo_root())
        .unwrap()
        .into_iter()
        .find(|p| p.name == name)
        .unwrap();
    let installed = core.install_provider(&bins, &p);
    let provider = format!(
        "{}/{}",
        installed["id"].as_str().unwrap(),
        installed["contributes"]["providers"][0]["id"]
            .as_str()
            .unwrap()
    );
    let ws = core.open_workspace();
    let topic = core.send(
        &ws,
        &provider,
        "Reply with exactly the words: hello from kumikit. Do not use any tools.",
    );
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut text = String::new();
    loop {
        let e = core.event(&topic, deadline);
        match e["kind"].as_str() {
            Some("text.done") => text = e["data"]["text"].as_str().unwrap_or_default().to_owned(),
            Some("turn.ended") => {
                assert_eq!(e["data"]["outcome"], "done", "{e}");
                break;
            }
            _ => {}
        }
    }
    assert!(
        text.to_lowercase().contains("hello from kumikit"),
        "{name} said {text:?}"
    );
}

#[test]
#[ignore = "live: needs the Antigravity CLI (agy) and its sign-in"]
fn live_antigravity() {
    live("antigravity");
}

#[test]
#[ignore = "live: needs GitHub Copilot CLI and its sign-in"]
fn live_copilot() {
    live("copilot");
}

#[test]
#[ignore = "live: needs Cursor CLI and its sign-in"]
fn live_cursor() {
    live("cursor");
}

#[test]
#[ignore = "live: needs OpenCode"]
fn live_opencode() {
    live("opencode");
}

fn claude_recorded_decisions(
    transcript: &Path,
) -> Vec<(&'static str, Option<serde_json::Map<String, Value>>)> {
    let mut out = Vec::new();
    for line in std::fs::read_to_string(transcript)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
    {
        let e: Value = serde_json::from_str(line).unwrap();
        let m = &e["message"];
        if e["from"] == "client" && m["type"] == "control_response" {
            let resp = &m["response"]["response"];
            let decision = match resp["behavior"].as_str() {
                Some("allow") if resp.get("updatedPermissions").is_some() => "allow_always",
                Some("allow") => "allow",
                _ => "deny",
            };
            let answers = resp["updatedInput"]["answers"].as_object().cloned();
            out.push((decision, answers));
        }
    }
    out
}

#[test]
fn claude_provider_and_deepseek_example_run_end_to_end() {
    let bins = Bins::locate();
    let root = repo_root();
    let claude_dir = root.join("providers/claude");
    let claude_wasm = root.join("target/wasm32-wasip2/release/kumikit_provider_claude.wasm");
    assert!(
        claude_wasm.is_file(),
        "{} is missing: run `cargo build --target wasm32-wasip2 --release -p kumikit-provider-claude`",
        claude_wasm.display()
    );

    let mut core = Core::start(&bins, bins.fake_agent.parent());
    let ws = core.open_workspace();

    // 1. Pack, install and enable kumikit.provider-claude.
    let claude_manifest = claude_dir.join("plugin.toml");
    let claude_schema = claude_dir.join("claude.schema.json");
    let claude_readme = claude_dir.join("README.md");
    let claude_icon = claude_dir.join("icon.svg");
    let installed = core.install_files(
        &bins,
        "provider-claude",
        &[
            ("plugin.toml", &claude_manifest),
            ("claude.schema.json", &claude_schema),
            ("README.md", &claude_readme),
            ("icon.svg", &claude_icon),
            ("plugin.wasm", &claude_wasm),
        ],
    );
    assert_eq!(installed["id"], "kumikit.provider-claude");
    assert!(
        installed["contributes"]["providers"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "provider-claude registered no direct provider: {installed}"
    );
    let plist_claude = core.call("provider.list", json!({}));
    let claude_entry = plist_claude["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "kumikit.provider-claude/claude")
        .unwrap();
    assert!(
        claude_entry["icon"]
            .as_str()
            .is_some_and(|s| s.starts_with("data:image/svg+xml;base64,")),
        "provider-claude icon missing: {claude_entry}"
    );

    // 2. Pack, install and enable the DeepSeek community example (delegated `claude` backend).
    let ds_dir = claude_dir.join("examples/deepseek");
    let ds_manifest = ds_dir.join("plugin.toml");
    let ds_settings = ds_dir.join("settings.schema.json");
    let ds_readme = ds_dir.join("README.md");
    let ds = core.install_files(
        &bins,
        "provider-deepseek",
        &[
            ("plugin.toml", &ds_manifest),
            ("settings.schema.json", &ds_settings),
            ("README.md", &ds_readme),
        ],
    );
    assert_eq!(ds["id"], "community.provider-deepseek");
    assert_eq!(ds["contributes"]["settings"], true);
    let plist = core.call("provider.list", json!({}));
    assert!(
        plist["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "community.provider-deepseek/deepseek"),
        "deepseek not in provider.list: {plist}"
    );
    let ds_models = core.call(
        "provider.models",
        json!({ "provider": "community.provider-deepseek/deepseek" }),
    );
    assert!(
        ds_models["models"]
            .as_array()
            .is_some_and(|m| m.iter().any(|x| x["id"] == "deepseek-chat")),
        "deepseek models missing: {ds_models}"
    );
    let schema = core.call(
        "settings.schema",
        json!({ "plugin": "community.provider-deepseek" }),
    );
    assert_eq!(
        schema["schema"]["properties"]["apiKey"]["x-secret"],
        "deepseek-api-key"
    );

    // 3. Replay every recorded Claude Code stream-json transcript end-to-end through the
    //    `claude` backend and `fake-acp-agent replay`.
    let tdir = claude_dir.join("tests/transcripts");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&tdir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    assert!(!files.is_empty());

    let mut entries = Vec::new();
    for path in &files {
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let file = std::fs::canonicalize(path)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "\\\\");
        entries.push(format!(
            "  {{ id = \"{stem}\", name = \"{stem}\", claude = {{ command = \"fake-acp-agent\", args = [\"replay\", \"{file}\"] }} }},"
        ));
    }
    let replay_manifest = core.tmp.path().join("claude-replay.toml");
    std::fs::write(
        &replay_manifest,
        format!(
            "id = \"test.replay-claude\"\nname = \"Replay Claude\"\nversion = \"0.1.0\"\nkind = [\"provider\"]\napi = \"^0.2\"\n\
             [permissions]\nspawn = [\"fake-acp-agent\"]\ntools = true\n[contributes]\nproviders = [\n{}\n]\n",
            entries.join("\n")
        ),
    )
    .unwrap();
    core.install_files(&bins, "replay-claude", &[("plugin.toml", &replay_manifest)]);

    for path in &files {
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let expected = claude_dir
            .join("tests/expected")
            .join(format!("{stem}.json"));
        let mut answers = claude_recorded_decisions(path).into_iter();
        let topic = core.send(&ws, &format!("test.replay-claude/{stem}"), "replay");
        let deadline = Instant::now() + DEADLINE;
        let mut kinds = Vec::new();
        loop {
            let e = core.event(&topic, deadline);
            let kind = e["kind"].as_str().unwrap().to_owned();
            if kind == "approval.requested" {
                let (decision, recorded_answers) = answers
                    .next()
                    .unwrap_or_else(|| panic!("{stem}: unexpected approval"));
                let approval_obj = &e["data"]["approval"];
                let approval = approval_obj["id"].clone();
                let mut params = json!({ "approval": approval, "decision": decision });
                if let Some(props) = approval_obj["form"]["properties"].as_object()
                    && !props.is_empty()
                    && let Some(map) = recorded_answers
                {
                    let mut values = serde_json::Map::new();
                    for (id, schema) in props {
                        let text = schema["description"].as_str().unwrap();
                        let raw = map.get(text).and_then(Value::as_str).unwrap_or_default();
                        let val = if schema["type"] == "array" {
                            Value::Array(
                                raw.split(", ")
                                    .map(|s| Value::String(s.to_owned()))
                                    .collect(),
                            )
                        } else {
                            Value::String(raw.to_owned())
                        };
                        values.insert(id.clone(), val);
                    }
                    params["values"] = Value::Object(values);
                }
                core.call("thread.respondApproval", params);
            }
            kinds.push(kind.clone());
            if kind == "turn.ended" {
                assert_eq!(e["data"]["outcome"], "done", "{stem}: {e}");
                break;
            }
        }
        assert_eq!(kinds, expected_kinds(&expected), "{stem}");
    }

    // 4. Mid-turn steering through `provider-claude` and `fake-acp-agent replay`.
    let steer_transcript = core.tmp.path().join("claude-steer.jsonl");
    let steer_lines = [
        json!({"from": "client", "message": {"type": "control_request", "request_id": "req-1", "request": {"subtype": "initialize"}}}),
        json!({"from": "agent", "message": {"type": "control_response", "response": {"subtype": "success", "request_id": "req-1", "response": {}}}}),
        json!({"from": "client", "message": {"type": "user", "message": {"role": "user", "content": "start"}}}),
        json!({"from": "agent", "message": {"type": "stream_event", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "working"}}}}),
        json!({"from": "client", "message": {"type": "user", "message": {"role": "user", "content": "go left"}}}),
        json!({"from": "agent", "message": {"type": "stream_event", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "steered ok"}}}}),
        json!({"from": "agent", "message": {"type": "result", "subtype": "success", "is_error": false, "usage": {"input_tokens": 5, "output_tokens": 2}}}),
    ];
    std::fs::write(
        &steer_transcript,
        steer_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let steer_file = steer_transcript.to_string_lossy().replace('\\', "\\\\");
    let steer_manifest = core.tmp.path().join("claude-steer.toml");
    std::fs::write(
        &steer_manifest,
        format!(
            "id = \"test.steer-claude\"\nname = \"Steer Claude\"\nversion = \"0.1.0\"\nkind = [\"provider\"]\napi = \"^0.2\"\n\
             [permissions]\nspawn = [\"fake-acp-agent\"]\n[contributes]\nproviders = [\n\
               {{ id = \"steer\", name = \"Steer\", claude = {{ command = \"fake-acp-agent\", args = [\"replay\", \"{steer_file}\"] }} }},\n\
             ]\n"
        ),
    )
    .unwrap();
    core.install_files(&bins, "steer-claude", &[("plugin.toml", &steer_manifest)]);
    let models = core.call(
        "provider.models",
        json!({ "provider": "test.steer-claude/steer" }),
    );
    assert!(
        models["models"][0]["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|x| x == "steer")),
        "provider-claude models must report steer capability: {models}"
    );
    let model_options = models["models"][0]["options"]
        .as_array()
        .expect("provider-claude models must report effort and speed options");
    assert!(
        model_options
            .iter()
            .any(|o| o["id"] == "effort" && o["kind"] == "effort"),
        "missing effort option: {models}"
    );
    assert!(
        model_options
            .iter()
            .any(|o| o["id"] == "speed" && o["kind"] == "speed"),
        "missing speed option: {models}"
    );
    let created = core.call(
        "thread.create",
        json!({
            "workspace": ws,
            "provider": "test.steer-claude/steer",
            "options": { "effort": "high", "speed": "fast" },
        }),
    );
    assert_eq!(created["thread"]["options"]["effort"], "high");
    assert_eq!(created["thread"]["options"]["speed"], "fast");
    let thread = created["thread"]["id"].as_str().unwrap().to_owned();
    let topic = format!("thread:{thread}");
    core.call("events.subscribe", json!({ "topic": topic, "after": 0 }));
    core.call(
        "thread.send",
        json!({ "thread": thread, "input": { "text": "start" } }),
    );
    let deadline = Instant::now() + DEADLINE;
    loop {
        let e = core.event(&topic, deadline);
        if e["kind"] == "text.delta" && e["data"]["text"] == "working" {
            break;
        }
    }
    let steered = core.call(
        "thread.steer",
        json!({ "thread": thread, "input": { "text": "go left" } }),
    );
    assert_eq!(steered["status"], "accepted", "{steered}");
    let mut after = Vec::new();
    let mut final_text = String::new();
    loop {
        let e = core.event(&topic, deadline);
        let kind = e["kind"].as_str().unwrap().to_owned();
        if kind == "text.done" {
            final_text = e["data"]["text"].as_str().unwrap_or_default().to_owned();
        }
        after.push(kind.clone());
        if kind == "turn.ended" {
            assert_eq!(e["data"]["outcome"], "done", "{e}");
            break;
        }
    }
    assert_eq!(
        after,
        [
            "input.steered",
            "text.delta",
            "text.done",
            "usage",
            "turn.ended"
        ]
    );
    assert_eq!(final_text, "steered ok");
}

#[test]
#[ignore = "live: needs Claude Code (`claude`) and its sign-in"]
fn live_claude() {
    let bins = Bins::locate();
    let root = repo_root();
    let claude_dir = root.join("providers/claude");
    let claude_wasm = root.join("target/wasm32-wasip2/release/kumikit_provider_claude.wasm");
    let mut core = Core::start(&bins, None);
    let claude_manifest = claude_dir.join("plugin.toml");
    let claude_schema = claude_dir.join("claude.schema.json");
    let claude_readme = claude_dir.join("README.md");
    let claude_icon = claude_dir.join("icon.svg");
    core.install_files(
        &bins,
        "provider-claude",
        &[
            ("plugin.toml", &claude_manifest),
            ("claude.schema.json", &claude_schema),
            ("README.md", &claude_readme),
            ("icon.svg", &claude_icon),
            ("plugin.wasm", &claude_wasm),
        ],
    );
    let ws = core.open_workspace();
    let topic = core.send(
        &ws,
        "kumikit.provider-claude/claude",
        "Reply with exactly the words: hello from kumikit. Do not use any tools.",
    );
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut text = String::new();
    loop {
        let e = core.event(&topic, deadline);
        match e["kind"].as_str() {
            Some("text.done") => text = e["data"]["text"].as_str().unwrap_or_default().to_owned(),
            Some("turn.ended") => {
                assert_eq!(e["data"]["outcome"], "done", "{e}");
                break;
            }
            _ => {}
        }
    }
    assert!(
        text.to_lowercase().contains("hello from kumikit"),
        "claude said {text:?}"
    );
}

#[cfg(unix)]
fn write_fake_bin(dir: &Path, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn antigravity_limits_reader_parses_report_and_gates_old_cli() {
    let bins = Bins::locate();
    let root = repo_root();
    let p = providers(&root)
        .unwrap()
        .into_iter()
        .find(|p| p.name == "antigravity")
        .unwrap();

    // 1. Supported version (1.5.19) returns grouped plan limit windows on refresh.
    let bin_dir = TempDir::new().unwrap();
    write_fake_bin(
        bin_dir.path(),
        "agy",
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "1.5.19"
  exit 0
fi
cat <<'EOF'
{"status":"SUCCESS","num_turns":0,"usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0.74,"reset_time":"2026-11-28T18:00:00Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","window":"weekly","remaining_fraction":0.15,"reset_time":"2026-12-05T00:00:00Z"}]}]}}}
EOF
"#,
    );
    let mut core = Core::start(&bins, Some(bin_dir.path()));
    core.install_provider_acp(&bins);
    core.install_provider(&bins, &p);

    let plist = core.call("provider.list", json!({}));
    let entry = plist["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == "kumikit.provider-antigravity/antigravity")
        .unwrap();
    assert_eq!(entry["readsLimits"], true, "expected readsLimits: {entry}");
    assert_eq!(entry["backend"], "kumikit.provider-acp", "{entry}");

    let plugins = core.call("plugin.list", json!({}));
    let agy_plugin = plugins["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == "kumikit.provider-antigravity")
        .unwrap();
    let provides = agy_plugin["contracts"]["provides"].as_array().unwrap();
    assert!(
        provides.iter().any(|c| {
            c["id"] == "kumikit.usage@1"
                && c["methods"]
                    .as_array()
                    .is_some_and(|m| m.iter().any(|x| x == "read-limits"))
        }),
        "provider-antigravity must provide kumikit.usage@1/read-limits: {agy_plugin}"
    );

    let refreshed = core.call(
        "usage.refresh",
        json!({ "provider": "kumikit.provider-antigravity/antigravity" }),
    );
    let windows = refreshed["limits"]["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2, "{refreshed}");
    assert_eq!(windows[0]["group"], "Gemini Models");
    assert_eq!(windows[0]["label"], "5 hours");
    assert!((windows[0]["usedPercent"].as_f64().unwrap() - 26.0).abs() < 0.1);
    assert_eq!(windows[1]["group"], "Claude and GPT models");
    assert_eq!(windows[1]["label"], "Weekly");
    assert!((windows[1]["usedPercent"].as_f64().unwrap() - 85.0).abs() < 0.1);

    // Also exercise `plugins.call` with the qualified provider id through `kumikit.usage`
    // when the bundled `usage` plugin is present in KUMIKIT_DIR.
    if core.install_usage_if_available(&bins) {
        let limits_topic = "contract:kumikit.usage@1/limits";
        core.call(
            "events.subscribe",
            json!({ "topic": limits_topic, "after": 0 }),
        );
        let via_contract = core.call(
            "kumikit.usage/kumikit.usage@1/refresh",
            json!({ "provider": "kumikit.provider-antigravity/antigravity" }),
        );
        assert_eq!(
            via_contract["provider"],
            "kumikit.provider-antigravity/antigravity"
        );
        let cwin = via_contract["limits"]["windows"].as_array().unwrap();
        assert_eq!(cwin.len(), 2, "{via_contract}");
        assert!((cwin[0]["usedPercent"].as_f64().unwrap() - 26.0).abs() < 0.1);
        assert!((cwin[1]["usedPercent"].as_f64().unwrap() - 85.0).abs() < 0.1);
        let bus_ev = core.event(limits_topic, Instant::now() + DEADLINE);
        assert_eq!(bus_ev["kind"], "bus.message", "{bus_ev}");
        assert_eq!(bus_ev["data"]["publisher"], "kumikit.usage");
        assert_eq!(
            bus_ev["data"]["data"]["provider"],
            "kumikit.provider-antigravity/antigravity"
        );
    }

    // 2. Old CLI (1.1.10) stops at the version gate and never runs /usage.
    let old_dir = TempDir::new().unwrap();
    let marker = old_dir.path().join("ran-usage");
    write_fake_bin(
        old_dir.path(),
        "agy",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  echo \"1.1.10\"\n  exit 0\nfi\ntouch \"{}\"\nexit 1\n",
            marker.display()
        ),
    );
    let mut old_core = Core::start(&bins, Some(old_dir.path()));
    old_core.install_provider_acp(&bins);
    old_core.install_provider(&bins, &p);
    let old_refreshed = old_core.call(
        "usage.refresh",
        json!({ "provider": "kumikit.provider-antigravity/antigravity" }),
    );
    assert!(old_refreshed["limits"].is_null(), "{old_refreshed}");
    assert!(!marker.exists(), "version gate must not invoke /usage");
}

#[cfg(unix)]
#[test]
fn claude_usage_limits_pushed_during_turn_and_read_on_refresh() {
    let bins = Bins::locate();
    let root = repo_root();
    let claude_dir = root.join("providers/claude");
    let claude_wasm = root.join("target/wasm32-wasip2/release/kumikit_provider_claude.wasm");

    let bin_dir = TempDir::new().unwrap();
    // Copy fake-acp-agent directory onto PATH by delegating via fake `claude` script.
    write_fake_bin(
        bin_dir.path(),
        "claude",
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"req-1","response":{"account":{"subscriptionType":"max","email":"dev@example.com"},"commands":[{"name":"compact","description":"Compact conversation"}]}}}'
      ;;
    *'"subtype":"get_usage"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"req-usage-1","response":{"subscription_type":"max","rate_limits":{"five_hour":{"utilization":42.0,"resets_at":"2026-11-28T18:00:00Z"},"seven_day":{"utilization":65.0,"resets_at":"2026-12-04T00:00:00Z"}}}}}'
      exit 0
      ;;
    *'"type":"user"'*)
      echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.26,"resetsAt":1795888800}}'
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}}'
      echo '{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.051,"usage":{"input_tokens":100,"cache_read_input_tokens":200,"output_tokens":80},"model_usage_since_last_result":{"claude-opus-4-6":{"inputTokens":100,"cacheCreationInputTokens":0,"cacheReadInputTokens":200,"outputTokens":80,"costUSD":0.05},"claude-haiku-4-5":{"inputTokens":40,"cacheCreationInputTokens":0,"cacheReadInputTokens":10,"outputTokens":20,"costUSD":0.001}}}'
      ;;
  esac
done
"#,
    );

    let mut core = Core::start(&bins, Some(bin_dir.path()));
    let ws = core.open_workspace();
    let claude_manifest = claude_dir.join("plugin.toml");
    let claude_schema = claude_dir.join("claude.schema.json");
    let claude_readme = claude_dir.join("README.md");
    let claude_icon = claude_dir.join("icon.svg");
    core.install_files(
        &bins,
        "provider-claude",
        &[
            ("plugin.toml", &claude_manifest),
            ("claude.schema.json", &claude_schema),
            ("README.md", &claude_readme),
            ("icon.svg", &claude_icon),
            ("plugin.wasm", &claude_wasm),
        ],
    );

    let plist = core.call("provider.list", json!({}));
    let entry = plist["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == "kumikit.provider-claude/claude")
        .unwrap();
    assert_eq!(entry["readsLimits"], true, "{entry}");

    let plugins = core.call("plugin.list", json!({}));
    let claude_plugin = plugins["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "kumikit.provider-claude")
        .unwrap();
    let provides = claude_plugin["contracts"]["provides"].as_array().unwrap();
    assert!(
        provides.iter().any(|c| {
            c["id"] == "kumikit.usage@1"
                && c["topics"]
                    .as_array()
                    .is_some_and(|t| t.iter().any(|x| x == "limits"))
                && c["methods"]
                    .as_array()
                    .is_some_and(|m| m.iter().any(|x| x == "read-limits"))
        }),
        "provider-claude must provide kumikit.usage@1: {claude_plugin}"
    );
    assert!(
        provides.iter().any(|c| {
            c["id"] == "kumikit.agent-commands@1"
                && c["topics"]
                    .as_array()
                    .is_some_and(|t| t.iter().any(|x| x == "commands"))
        }),
        "provider-claude must provide kumikit.agent-commands@1: {claude_plugin}"
    );

    let limits_topic = "contract:kumikit.usage@1/limits";
    let cmd_topic = format!("contract:kumikit.agent-commands@1/commands/{ws}");
    core.call(
        "events.subscribe",
        json!({ "topic": limits_topic, "after": 0 }),
    );
    core.call(
        "events.subscribe",
        json!({ "topic": cmd_topic, "after": 0 }),
    );
    core.call("events.subscribe", json!({ "topic": "usage", "after": 0 }));
    let topic = core.send(&ws, "kumikit.provider-claude/claude", "hi");
    let deadline = Instant::now() + DEADLINE;
    loop {
        let e = core.event(&topic, deadline);
        if e["kind"] == "turn.ended" {
            assert_eq!(e["data"]["outcome"], "done", "{e}");
            break;
        }
    }

    // Slash commands published on `contract:kumikit.agent-commands@1/commands/<ws>`.
    let cmd_ev = core.event(&cmd_topic, deadline);
    assert_eq!(cmd_ev["kind"], "bus.message", "{cmd_ev}");
    assert_eq!(cmd_ev["data"]["publisher"], "kumikit.provider-claude");
    assert_eq!(cmd_ev["data"]["data"]["commands"][0]["name"], "compact");

    // Pushed rate_limit_event published a 26% 5h snapshot on `contract:kumikit.usage@1/limits`.
    let lim_ev = core.event(limits_topic, deadline);
    assert_eq!(lim_ev["kind"], "bus.message", "{lim_ev}");
    assert_eq!(lim_ev["data"]["publisher"], "kumikit.provider-claude");
    assert_eq!(
        lim_ev["data"]["data"]["provider"],
        "kumikit.provider-claude/claude"
    );
    let snap = &lim_ev["data"]["data"]["limits"];
    assert_eq!(snap["plan"], "Max");
    assert_eq!(snap["account"], "dev@example.com");
    assert!((snap["windows"][0]["usedPercent"].as_f64().unwrap() - 26.0).abs() < 0.1);

    // Multi-model breakdown recorded in usage.summary.
    let summary = core.call(
        "usage.summary",
        json!({ "provider": "kumikit.provider-claude/claude", "days": 30, "tzOffsetMinutes": 0 }),
    );
    let models = summary["models"].as_array().unwrap();
    assert_eq!(models.len(), 2, "{summary}");
    assert_eq!(summary["totals"]["cachedInputTokens"], 210);

    // On-demand refresh runs `kumikit.usage@1/read-limits` (get_usage) and returns 42% / 65%.
    let refreshed = core.call(
        "usage.refresh",
        json!({ "provider": "kumikit.provider-claude/claude" }),
    );
    let rwin = refreshed["limits"]["windows"].as_array().unwrap();
    assert_eq!(rwin.len(), 2, "{refreshed}");
    assert!((rwin[0]["usedPercent"].as_f64().unwrap() - 42.0).abs() < 0.1);
    assert!((rwin[1]["usedPercent"].as_f64().unwrap() - 65.0).abs() < 0.1);
}

#[test]
#[ignore = "live: reads Claude Code plan limits with your sign-in"]
fn live_claude_limits() {
    let bins = Bins::locate();
    let root = repo_root();
    let claude_dir = root.join("providers/claude");
    let claude_wasm = root.join("target/wasm32-wasip2/release/kumikit_provider_claude.wasm");
    let mut core = Core::start(&bins, None);
    let claude_manifest = claude_dir.join("plugin.toml");
    let claude_schema = claude_dir.join("claude.schema.json");
    let claude_readme = claude_dir.join("README.md");
    let claude_icon = claude_dir.join("icon.svg");
    core.install_files(
        &bins,
        "provider-claude",
        &[
            ("plugin.toml", &claude_manifest),
            ("claude.schema.json", &claude_schema),
            ("README.md", &claude_readme),
            ("icon.svg", &claude_icon),
            ("plugin.wasm", &claude_wasm),
        ],
    );
    let refreshed = core.call(
        "usage.refresh",
        json!({ "provider": "kumikit.provider-claude/claude" }),
    );
    assert!(refreshed["observedAt"].is_string(), "{refreshed}");
}

#[test]
#[ignore = "live: reads Antigravity plan limits via agy -p /usage with your sign-in"]
fn live_antigravity_limits() {
    let bins = Bins::locate();
    let root = repo_root();
    let p = providers(&root)
        .unwrap()
        .into_iter()
        .find(|p| p.name == "antigravity")
        .unwrap();
    let mut core = Core::start(&bins, None);
    core.install_provider_acp(&bins);
    core.install_provider(&bins, &p);
    let refreshed = core.call(
        "usage.refresh",
        json!({ "provider": "kumikit.provider-antigravity/antigravity" }),
    );
    assert!(refreshed["observedAt"].is_string(), "{refreshed}");
}

#[cfg(unix)]
#[test]
fn codex_provider_runs_turn_with_approval_models_steering_and_limits_end_to_end() {
    let bins = Bins::locate();
    let root = repo_root();
    let codex_dir = root.join("providers/codex");
    let codex_wasm = root.join("target/wasm32-wasip2/release/kumikit_provider_codex.wasm");
    assert!(
        codex_wasm.is_file(),
        "{} is missing: run `cargo build --target wasm32-wasip2 --release -p kumikit-provider-codex`",
        codex_wasm.display()
    );
    let fake_server = root.join("harness/fake-codex-app-server.py");
    assert!(fake_server.is_file(), "missing {}", fake_server.display());

    let bin_dir = TempDir::new().unwrap();
    write_fake_bin(
        bin_dir.path(),
        "codex",
        &format!(
            "#!/bin/sh\nexec python3 \"{}\" \"$@\"\n",
            fake_server.display()
        ),
    );

    let mut core = Core::start(&bins, Some(bin_dir.path()));
    let ws = core.open_workspace();

    // 1. Pack, install and enable kumikit.provider-codex as published.
    let manifest = codex_dir.join("plugin.toml");
    let readme = codex_dir.join("README.md");
    let icon = codex_dir.join("icon.svg");
    let installed = core.install_files(
        &bins,
        "provider-codex",
        &[
            ("plugin.toml", &manifest),
            ("README.md", &readme),
            ("icon.svg", &icon),
            ("plugin.wasm", &codex_wasm),
        ],
    );
    assert_eq!(installed["id"], "kumikit.provider-codex");

    let plist = core.call("provider.list", json!({}));
    let entry = plist["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "kumikit.provider-codex/codex")
        .unwrap();
    assert!(
        entry["icon"]
            .as_str()
            .is_some_and(|s| s.starts_with("data:image/svg+xml;base64,")),
        "provider-codex icon missing: {entry}"
    );
    assert_eq!(entry["readsLimits"], true, "{entry}");

    let plugins = core.call("plugin.list", json!({}));
    let codex_plugin = plugins["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "kumikit.provider-codex")
        .unwrap();
    let provides = codex_plugin["contracts"]["provides"].as_array().unwrap();
    assert!(
        provides.iter().any(|c| {
            c["id"] == "kumikit.usage@1"
                && c["topics"]
                    .as_array()
                    .is_some_and(|t| t.iter().any(|x| x == "limits"))
                && c["methods"]
                    .as_array()
                    .is_some_and(|m| m.iter().any(|x| x == "read-limits"))
        }),
        "provider-codex must provide kumikit.usage@1: {codex_plugin}"
    );
    assert!(
        provides.iter().any(|c| {
            c["id"] == "kumikit.agent-commands@1"
                && c["topics"]
                    .as_array()
                    .is_some_and(|t| t.iter().any(|x| x == "commands"))
        }),
        "provider-codex must provide kumikit.agent-commands@1: {codex_plugin}"
    );

    // 2. Discover models with effort option and default preselected, plus steer capability.
    let models = core.call(
        "provider.models",
        json!({ "provider": "kumikit.provider-codex/codex" }),
    );
    let first = &models["models"][0];
    assert_eq!(first["id"], "gpt-6-luna", "{models}");
    assert!(
        first["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|x| x == "steer") && c.iter().any(|x| x == "images")),
        "provider-codex models must report steer and images: {models}"
    );
    let effort = first["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "effort" && o["kind"] == "effort")
        .expect("missing effort option");
    assert_eq!(effort["default"], "medium", "{effort}");

    // 3. On-demand plan limits reader (`account/rateLimits/read`).
    let refreshed = core.call(
        "usage.refresh",
        json!({ "provider": "kumikit.provider-codex/codex" }),
    );
    let rwin = refreshed["limits"]["windows"].as_array().unwrap();
    assert_eq!(rwin.len(), 2, "{refreshed}");
    assert_eq!(rwin[0]["label"], "5 hours");
    assert!((rwin[0]["usedPercent"].as_f64().unwrap() - 35.0).abs() < 0.1);
    assert_eq!(rwin[1]["label"], "Weekly");
    assert!((rwin[1]["usedPercent"].as_f64().unwrap() - 52.0).abs() < 0.1);

    // 4. End-to-end turn with command approval, file change, usage, and pushed limits.
    let created = core.call(
        "thread.create",
        json!({
            "workspace": ws,
            "provider": "kumikit.provider-codex/codex",
            "model": "gpt-6-luna",
            "options": { "effort": "high" },
        }),
    );
    assert_eq!(created["thread"]["options"]["effort"], "high");
    let thread = created["thread"]["id"].as_str().unwrap().to_owned();
    let topic = format!("thread:{thread}");
    let limits_topic = "contract:kumikit.usage@1/limits";
    let cmd_topic = format!("contract:kumikit.agent-commands@1/commands/{ws}");
    core.call(
        "events.subscribe",
        json!({ "topic": limits_topic, "after": 0 }),
    );
    core.call(
        "events.subscribe",
        json!({ "topic": cmd_topic, "after": 0 }),
    );
    core.call("events.subscribe", json!({ "topic": topic, "after": 0 }));
    core.call(
        "thread.send",
        json!({ "thread": thread, "input": { "text": "run echo hello" } }),
    );
    let deadline = Instant::now() + DEADLINE;
    let mut kinds = Vec::new();
    let mut final_text = String::new();
    let mut saw_file_change = false;
    loop {
        let e = core.event(&topic, deadline);
        let kind = e["kind"].as_str().unwrap().to_owned();
        if kind == "approval.requested" {
            assert_eq!(e["data"]["approval"]["kind"], "command", "{e}");
            let approval = e["data"]["approval"]["id"].clone();
            core.call(
                "thread.respondApproval",
                json!({ "approval": approval, "decision": "allow" }),
            );
        } else if kind == "file.changed" {
            assert_eq!(e["data"]["path"], "hello.txt", "{e}");
            saw_file_change = true;
        } else if kind == "text.done" {
            final_text = e["data"]["text"].as_str().unwrap_or_default().to_owned();
        }
        kinds.push(kind.clone());
        if kind == "turn.ended" {
            assert_eq!(e["data"]["outcome"], "done", "{e}");
            break;
        }
    }
    assert!(saw_file_change, "expected file.changed event: {kinds:?}");
    assert_eq!(final_text, "Ran echo hello.");
    assert!(
        kinds.contains(&"approval.requested".to_owned()),
        "{kinds:?}"
    );
    assert!(kinds.contains(&"approval.resolved".to_owned()), "{kinds:?}");
    assert!(kinds.contains(&"tool.started".to_owned()), "{kinds:?}");
    assert!(kinds.contains(&"tool.output".to_owned()), "{kinds:?}");
    assert!(kinds.contains(&"tool.finished".to_owned()), "{kinds:?}");
    assert!(kinds.contains(&"usage".to_owned()), "{kinds:?}");

    // Slash commands published on `contract:kumikit.agent-commands@1/commands/<ws>`.
    let cmd_ev = core.event(&cmd_topic, deadline);
    assert_eq!(cmd_ev["kind"], "bus.message", "{cmd_ev}");
    assert_eq!(cmd_ev["data"]["publisher"], "kumikit.provider-codex");
    assert_eq!(cmd_ev["data"]["data"]["thread"], thread);
    assert!(
        cmd_ev["data"]["data"]["commands"]
            .as_array()
            .is_some_and(|c| !c.is_empty()),
        "expected slash commands: {cmd_ev}"
    );

    // Pushed account/rateLimits/updated published 22% / 48% on `contract:kumikit.usage@1/limits`.
    let lim_ev = core.event(limits_topic, deadline);
    assert_eq!(lim_ev["kind"], "bus.message", "{lim_ev}");
    assert_eq!(lim_ev["data"]["publisher"], "kumikit.provider-codex");
    assert_eq!(
        lim_ev["data"]["data"]["provider"],
        "kumikit.provider-codex/codex"
    );
    let snap = &lim_ev["data"]["data"]["limits"];
    assert_eq!(snap["plan"], "Plus");
    assert!((snap["windows"][0]["usedPercent"].as_f64().unwrap() - 22.0).abs() < 0.1);

    // 5. Mid-turn steering through `turn/steer`.
    core.call(
        "thread.send",
        json!({ "thread": thread, "input": { "text": "steer-test" } }),
    );
    loop {
        let e = core.event(&topic, deadline);
        if e["kind"] == "text.delta" && e["data"]["text"] == "working" {
            break;
        }
    }
    let steered = core.call(
        "thread.steer",
        json!({ "thread": thread, "input": { "text": "go left" } }),
    );
    assert_eq!(steered["status"], "accepted", "{steered}");
    let mut saw_steered = false;
    let mut steered_text = String::new();
    loop {
        let e = core.event(&topic, deadline);
        match e["kind"].as_str() {
            Some("input.steered") => saw_steered = true,
            Some("text.done") => {
                steered_text = e["data"]["text"].as_str().unwrap_or_default().to_owned()
            }
            Some("turn.ended") => {
                assert_eq!(e["data"]["outcome"], "done", "{e}");
                break;
            }
            _ => {}
        }
    }
    assert!(saw_steered, "expected input.steered event");
    assert_eq!(steered_text, "steered ok");
}

#[test]
#[ignore = "live: needs OpenAI Codex CLI (`codex`) and its sign-in"]
fn live_codex() {
    let bins = Bins::locate();
    let root = repo_root();
    let codex_dir = root.join("providers/codex");
    let codex_wasm = root.join("target/wasm32-wasip2/release/kumikit_provider_codex.wasm");
    let mut core = Core::start(&bins, None);
    let manifest = codex_dir.join("plugin.toml");
    let readme = codex_dir.join("README.md");
    let icon = codex_dir.join("icon.svg");
    core.install_files(
        &bins,
        "provider-codex",
        &[
            ("plugin.toml", &manifest),
            ("README.md", &readme),
            ("icon.svg", &icon),
            ("plugin.wasm", &codex_wasm),
        ],
    );
    let ws = core.open_workspace();
    let topic = core.send(
        &ws,
        "kumikit.provider-codex/codex",
        "Reply with exactly the words: hello from kumikit. Do not use any tools.",
    );
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut text = String::new();
    loop {
        let e = core.event(&topic, deadline);
        match e["kind"].as_str() {
            Some("text.done") => text = e["data"]["text"].as_str().unwrap_or_default().to_owned(),
            Some("turn.ended") => {
                assert_eq!(e["data"]["outcome"], "done", "{e}");
                break;
            }
            _ => {}
        }
    }
    assert!(
        text.to_lowercase().contains("hello from kumikit"),
        "codex said {text:?}"
    );
}

#[test]
#[ignore = "live: reads Codex plan limits with your sign-in"]
fn live_codex_limits() {
    let bins = Bins::locate();
    let root = repo_root();
    let codex_dir = root.join("providers/codex");
    let codex_wasm = root.join("target/wasm32-wasip2/release/kumikit_provider_codex.wasm");
    let mut core = Core::start(&bins, None);
    let manifest = codex_dir.join("plugin.toml");
    let readme = codex_dir.join("README.md");
    let icon = codex_dir.join("icon.svg");
    core.install_files(
        &bins,
        "provider-codex",
        &[
            ("plugin.toml", &manifest),
            ("README.md", &readme),
            ("icon.svg", &icon),
            ("plugin.wasm", &codex_wasm),
        ],
    );
    let refreshed = core.call(
        "usage.refresh",
        json!({ "provider": "kumikit.provider-codex/codex" }),
    );
    assert!(refreshed["observed"].is_string(), "{refreshed}");
}
