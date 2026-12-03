//! Agents the main session hands work to: saved agents by @-mention with `crew ask`, and sub-agents a
//! session starts itself with `crew subagent`, after DeepSeek Harness's subagent tools (MIT;
//! github.com/deepseek-ai/deepseek-harness, packages/subagent). Each run is the agent's CLI in its
//! non-interactive mode in the caller's folder; its events become a live card in the window, and its
//! final answer goes back to the caller: printed for `crew ask`, or delivered to the caller's session
//! as a new message when a sub-agent settles.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crew_core::roster::{self, RosterAgent};
use crew_core::{Config, agents, env, providers};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::bridge::Reply;
use crate::ssh::now;
use crate::{Event, Service, install};

/// Delegation depth when the setting isn't there: the main session delegates, its sub-agents don't.
const DEFAULT_MAX_DEPTH: i64 = 1;
/// Sub-agents running at once for custom models, when the setting isn't there.
const DEFAULT_MAX_PARALLEL: usize = 8;
/// Safety caps for subscription CLIs to avoid rate-limit / quota spikes.
pub const CLAUDE_MAX_PARALLEL: usize = 2;
pub const CODEX_MAX_PARALLEL: usize = 3;
pub const AGY_MAX_PARALLEL: usize = 3;
const WAIT_MS: u64 = 9 * 60_000; // how long ask / wait block before saying "still running"

/// Request for CrewApp to run a subscription-CLI sub-agent (Claude / Codex / Antigravity)
/// inside a normal interactive PTY session rather than headless `-p` / `exec` mode.
#[derive(Clone, Debug)]
pub struct PtyRunRequest {
    pub run_id: String,
    pub name: String,
    pub cli: String,
    pub model: String,
    pub effort: String,
    pub cwd: String,
    pub task: String,
    pub caller: String,
    pub resume_session_id: Option<String>,
}

/// What the window shows of a run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PublicRun {
    pub id: String,
    /// The saved agent's name, or the sub-agent's.
    pub agent: String,
    /// What its caller calls it: unique among the caller's sub-agents ("agent-1", "reviewer").
    pub name: String,
    /// Whether its result is delivered to the caller's session as a new message when it settles.
    pub notify: bool,
    pub cli: String,
    pub task: String,
    pub cwd: String,
    pub caller: String,
    pub status: String,
    pub activity: String,
    pub started_at: i64,
    pub ended_at: i64,
    pub result: String,
    pub error: String,
    pub session_id: Option<String>,
}

struct RunState {
    public: PublicRun,
    engine: String,
    last_text: String,
    /// Antigravity streams its reply in pieces, a step at a time: the step being written.
    agy_step: Option<i64>,
    pid: Option<u32>,
    /// The session whose tree it belongs to, for the parallel limit.
    root: String,
    /// What it was started as, to continue it with a follow-up.
    agent: RosterAgent,
}

/// How a run starts beyond its agent and task.
#[derive(Clone, Default)]
pub(crate) struct Launch {
    pub name: String,
    pub notify: bool,
    /// The CLI's own session to continue: a follow-up to a finished sub-agent.
    pub resume: Option<String>,
    /// A Claude session whose conversation so far the sub-agent starts from.
    pub fork: Option<String>,
}

/// What a sub-agent that may delegate further is told: it has no session to receive notices in, so
/// it waits for its own sub-agents.
const NESTED_GUIDANCE: &str = "You may hand independent parts of this task to sub-agents with crew subagent (see crew --help): start them with --bg, keep working, then crew wait <names> for their answers before you give yours.";

/// The delegation guidance a main session starts with, after DeepSeek Harness's tool guidance. One
/// line, without quotes or apostrophes, so it also passes as a Codex -c value.
pub fn session_guidance(max_parallel: usize) -> String {
    format!(
        "Sub-agents (Crew): you can hand self-contained parts of a task to sub-agents with the crew subagent command (run crew --help for the options). \
Use them when the work splits into independent parts, such as separate modules, research in parallel, or a review while you implement, and whenever the user asks for sub-agents or names one with @. \
A sub-agent starts fresh in this folder and does not see this conversation (unless started with --fork): give it the complete task, with the files and context it needs. \
Start independent sub-agents together and keep doing useful work while they run; safety limits: at most {CLAUDE_MAX_PARALLEL} Claude sub-agents, {CODEX_MAX_PARALLEL} Codex or Antigravity sub-agents, and up to {max_parallel} custom-model sub-agents run at once. \
crew subagent returns at once with the sub-agent name; when one finishes, Crew delivers its result to you as a new message, so when only waiting remains, end your turn instead of sleeping or polling. \
Collect the results you need before giving the user a final answer. \
Sub-agents can overwrite each other: decide who changes which files, then review the final diff and run the relevant tests. \
Also: crew list shows your sub-agents, crew send <name> <message> gives a finished one a follow-up, crew stop <name> stops one, crew models lists the models you may pick with --model, and crew agents lists saved agents to start with --agent <name>."
    )
}

pub fn max_depth(config: &Config) -> i64 {
    config.raw().get("subagentMaxDepth").and_then(Value::as_i64).filter(|d| *d >= 0).unwrap_or(DEFAULT_MAX_DEPTH)
}

pub fn max_parallel(config: &Config) -> usize {
    config.raw().get("subagentMaxParallel").and_then(Value::as_u64).filter(|n| *n > 0).map_or(DEFAULT_MAX_PARALLEL, |n| n as usize)
}

/// Effective concurrency limit for a given CLI: built-in subscription CLIs have fixed safety caps
/// (Claude <= 2, Codex <= 3, Antigravity <= 3); custom providers follow `subagentMaxParallel`.
pub fn max_parallel_for(config: &Config, cli: &str) -> usize {
    match cli {
        "claude" => CLAUDE_MAX_PARALLEL,
        "codex" => CODEX_MAX_PARALLEL,
        "agy" => AGY_MAX_PARALLEL,
        _ => max_parallel(config),
    }
}

/// A sub-agent's name: 1-32 lower-case letters, digits or hyphens, starting with a letter, not `lead`.
fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && name != "lead"
}

pub(crate) struct Run {
    state: Mutex<RunState>,
    done: watch::Sender<bool>,
}

#[derive(Default)]
pub struct Runs {
    list: Mutex<HashMap<String, Arc<Run>>>,
    order: Mutex<Vec<String>>,
    seq: AtomicU64,
}

fn short(s: &str, n: usize) -> String {
    let t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() > n { format!("{}…", t.chars().take(n - 1).collect::<String>()) } else { t }
}

fn base(p: &str) -> String {
    Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// What the agent is doing now, from one of its tool calls.
fn describe_tool(name: &str, input: &Value) -> String {
    let text = |k: &str| input.get(k).and_then(Value::as_str);
    let f = text("file_path").or_else(|| text("path")).or_else(|| text("notebook_path"));
    match (name, f) {
        ("Read" | "View", Some(f)) => format!("Reading {}", base(f)),
        ("Edit" | "MultiEdit" | "Write" | "NotebookEdit", Some(f)) => format!("Editing {}", base(f)),
        ("Grep" | "Glob", _) => format!("Searching {}", short(text("pattern").unwrap_or(""), 40)),
        ("Task" | "Agent", _) => "Delegating a subtask".into(),
        ("Bash", _) if text("command").is_some() => format!("Running {}", short(text("command").unwrap_or(""), 60)),
        (n, _) if n.starts_with("Web") => format!("Looking up {}", short(text("query").or_else(|| text("url")).unwrap_or(""), 50)),
        (n, _) => format!("Using {n}"),
    }
}

/// The access setting, as each CLI's own permission flags.
pub(crate) fn claude_args(a: &RosterAgent, prompt_file: Option<&str>) -> Vec<String> {
    let mode = match a.access.as_str() {
        "edit" => "auto",
        "full" => "bypassPermissions",
        _ => "dontAsk",
    };
    let mut args: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose", "--permission-mode", mode].map(String::from).to_vec();
    if a.access == "read" || a.access.is_empty() {
        args.extend(["--disallowedTools", "Edit", "Write", "NotebookEdit"].map(String::from));
    }
    if !a.model.is_empty() {
        args.extend(["--model".to_string(), a.model.clone()]);
    }
    if !a.effort.is_empty() {
        args.extend(["--effort".to_string(), a.effort.clone()]);
    }
    if let Some(p) = prompt_file {
        args.extend(["--append-system-prompt-file".to_string(), p.to_string()]);
    }
    args
}

pub(crate) fn codex_args(a: &RosterAgent, cwd: &str) -> Vec<String> {
    let mut args: Vec<String> = ["exec", "--json", "--skip-git-repo-check", "-C", cwd].map(String::from).to_vec();
    if a.access == "full" {
        args.push("--dangerously-bypass-approvals-and-sandbox".into());
    } else {
        args.extend(["--sandbox".to_string(), if a.access == "edit" { "workspace-write" } else { "read-only" }.to_string()]);
    }
    if !a.model.is_empty() {
        args.extend(["-m".to_string(), a.model.clone()]);
    }
    if !a.effort.is_empty() {
        args.extend(["-c".to_string(), format!("model_reasoning_effort={}", a.effort)]);
    }
    args.push("-".into()); // the prompt comes on stdin
    args
}

/// Antigravity reads the task as stream-JSON on stdin and reports in stream-JSON. Headless, it can't
/// ask for permission, so the access level picks its mode: plan only, edits allowed, or everything.
pub(crate) fn agy_args(a: &RosterAgent) -> Vec<String> {
    let mut args: Vec<String> = ["--input-format", "stream-json", "--output-format", "stream-json"].map(String::from).to_vec();
    match a.access.as_str() {
        "full" => args.push("--dangerously-skip-permissions".into()),
        "edit" => args.extend(["--mode".to_string(), "accept-edits".to_string()]),
        _ => args.extend(["--mode".to_string(), "plan".to_string()]),
    }
    if !a.model.is_empty() {
        args.extend(["--model".to_string(), a.model.clone()]);
    }
    if !a.effort.is_empty() {
        args.extend(["--effort".to_string(), a.effort.clone()]);
    }
    args
}

/// The task as Antigravity's stream input takes it: one user message per line.
pub(crate) fn agy_input(text: &str) -> String {
    format!("{}\n", serde_json::json!({ "event": "user", "message": { "role": "user", "content": text } }))
}

/// Whether agents may pick a sub-agent's model (on unless turned off).
fn model_choice(config: &Config) -> bool {
    config.raw().get("subagentModelChoice").and_then(Value::as_bool).unwrap_or(true)
}

/// The models agents may pick for sub-agents, as (cli, model): "claude/claude-opus-5-5" entries.
pub fn allowed_models(config: &Config) -> Vec<(String, String)> {
    config.list("subagentModels").iter().filter_map(|e| e.split_once('/').map(|(c, m)| (c.to_string(), m.to_string()))).collect()
}

fn elapsed(r: &PublicRun) -> String {
    let end = if r.ended_at > 0 { r.ended_at } else { now() };
    let s = ((end - r.started_at).max(0) as f64 / 1000.).round() as i64;
    if s < 60 { format!("{s}s") } else { format!("{}m {}s", s / 60, s % 60) }
}

fn report(r: &PublicRun) -> String {
    let timing = if r.status == "running" { String::new() } else { format!(" · {}", elapsed(r)) };
    let who = if r.name.is_empty() || r.name == r.agent { r.agent.clone() } else { r.name.clone() };
    let head = format!("=== {who} ({}) · {}{timing} ===", r.id, r.status);
    match r.status.as_str() {
        "running" => format!("{head}\nStill running ({}). Check again with: crew wait {}", r.activity, r.id),
        "done" => format!("{head}\n{}", r.result.trim()),
        _ => format!("{head}\n{}{}", r.error, if r.result.is_empty() { String::new() } else { format!("\n{}", r.result.trim()) }),
    }
}

impl Service {
    fn notify_run(&self, run: &Run) {
        let public = run.state.lock().unwrap().public.clone();
        self.remote_on_run(&public);
        self.send(Event::Run(public));
    }

    fn finish_run(&self, run: &Run, status: &str, result: Option<String>, error: Option<String>) {
        {
            let mut s = run.state.lock().unwrap();
            if s.public.status != "running" {
                return;
            }
            s.public.status = status.to_string();
            s.public.ended_at = now();
            if let Some(r) = result {
                s.public.result = r;
            }
            if let Some(e) = error {
                s.public.error = e;
            }
            s.public.activity = match status {
                "done" => "Done".into(),
                "stopped" => "Stopped".into(),
                _ => short(if s.public.error.is_empty() { "Failed" } else { &s.public.error }, 120),
            };
        }
        // send_replace: a plain send drops the value when nobody is waiting yet, and a later wait would sit out its timeout.
        run.done.send_replace(true);
        self.notify_run(run);
    }

    /// One line of the CLI's JSON event stream.
    fn on_run_event(&self, run: &Run, line: &str) {
        let Ok(e) = serde_json::from_str::<Value>(line) else { return };
        let kind = e.get("type").and_then(Value::as_str).unwrap_or("");
        let text = |k: &str| e.get(k).and_then(Value::as_str).map(str::to_string);
        let mut activity = None;
        let engine = run.state.lock().unwrap().engine.clone();
        if engine == "agy" {
            // {"event":"step_update","step_update":{…}}, then {"event":"result","result":{…}}.
            let event = e.get("event").and_then(Value::as_str).unwrap_or("");
            let Some(body) = e.get(event) else { return };
            let field = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("");
            if !field("conversation_id").is_empty() {
                run.state.lock().unwrap().public.session_id = Some(field("conversation_id").to_string());
            }
            if event == "step_update" {
                let step = body.get("step_index").and_then(Value::as_i64);
                match field("step_type") {
                    "agent_response" => {
                        let mut s = run.state.lock().unwrap();
                        if s.agy_step != step {
                            s.agy_step = step;
                            s.last_text.clear();
                        }
                        s.last_text.push_str(field("text_delta"));
                        let text = s.last_text.trim().to_string();
                        drop(s);
                        if !text.is_empty() {
                            activity = Some(short(&text, 90));
                        }
                    }
                    "user_input" | "" => {}
                    other => {
                        // A tool step: "run_command" is "Run command".
                        let words = other.replace('_', " ");
                        let mut c = words.chars();
                        activity = c.next().map(|f| f.to_uppercase().chain(c).collect());
                    }
                }
            }
            if event == "result" {
                let response = field("response").trim().to_string();
                if field("status") == "SUCCESS" {
                    let last = run.state.lock().unwrap().last_text.trim().to_string();
                    self.finish_run(run, "done", Some(if response.is_empty() { last } else { response }), None);
                } else {
                    let why = Some(field("error")).filter(|e| !e.is_empty()).map_or_else(|| "Antigravity stopped with an error".to_string(), str::to_string);
                    self.finish_run(run, "failed", Some(response), Some(short(&why, 300)));
                }
                return;
            }
        } else if engine == "claude" {
            if kind == "system" {
                if let Some(id) = text("session_id") {
                    run.state.lock().unwrap().public.session_id = Some(id);
                }
            }
            if kind == "assistant" {
                for c in e.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                    match c.get("type").and_then(Value::as_str) {
                        Some("tool_use") => activity = Some(describe_tool(c.get("name").and_then(Value::as_str).unwrap_or(""), c.get("input").unwrap_or(&Value::Null))),
                        Some("text") => {
                            let t = c.get("text").and_then(Value::as_str).unwrap_or("");
                            if !t.trim().is_empty() {
                                run.state.lock().unwrap().last_text = t.to_string();
                                activity = Some(short(t, 90));
                            }
                        }
                        _ => {}
                    }
                }
            }
            if kind == "result" {
                if let Some(id) = text("session_id") {
                    run.state.lock().unwrap().public.session_id = Some(id);
                }
                let result = text("result").unwrap_or_default();
                let failed = e.get("is_error").and_then(Value::as_bool).unwrap_or(false) || text("subtype").as_deref() != Some("success");
                if failed {
                    let why = if result.is_empty() { text("subtype").unwrap_or_else(|| "The agent stopped with an error".into()) } else { result.clone() };
                    self.finish_run(run, "failed", Some(result), Some(short(&why, 300)));
                } else {
                    let last = run.state.lock().unwrap().last_text.clone();
                    self.finish_run(run, "done", Some(if result.is_empty() { last } else { result }), None);
                }
                return;
            }
        } else {
            if kind == "thread.started" {
                if let Some(id) = text("thread_id") {
                    run.state.lock().unwrap().public.session_id = Some(id);
                }
            }
            if let Some(item) = e.get("item").filter(|_| kind == "item.started" || kind == "item.completed") {
                let field = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("");
                match field("type") {
                    "command_execution" => activity = Some(format!("Running {}", short(field("command"), 60))),
                    "file_change" => {
                        let names: Vec<String> = item.get("changes").and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("path").and_then(Value::as_str)).map(base).filter(|n| !n.is_empty()).take(3).collect();
                        activity = Some(format!("Editing {}", if names.is_empty() { "files".to_string() } else { names.join(", ") }));
                    }
                    "web_search" => activity = Some(format!("Looking up {}", short(field("query"), 50))),
                    "agent_message" if kind == "item.completed" && !field("text").is_empty() => {
                        run.state.lock().unwrap().last_text = field("text").to_string();
                        activity = Some(short(field("text"), 90));
                    }
                    "reasoning" => activity = Some("Thinking…".into()),
                    _ => {}
                }
            }
            if kind == "turn.failed" || kind == "error" {
                let why = e.pointer("/error/message").and_then(Value::as_str).map(str::to_string).or_else(|| text("message")).unwrap_or_else(|| "Codex stopped with an error".into());
                self.finish_run(run, "failed", None, Some(short(&why, 300)));
                return;
            }
            if kind == "turn.completed" {
                let last = run.state.lock().unwrap().last_text.clone();
                self.finish_run(run, "done", Some(last), None);
                return;
            }
        }
        if let Some(a) = activity {
            let changed = {
                let mut s = run.state.lock().unwrap();
                let changed = s.public.activity != a;
                s.public.activity = a;
                changed
            };
            if changed {
                self.notify_run(run);
            }
        }
    }

    /// The session at the top of a caller's tree: a sub-agent's caller is `run:<id>`.
    fn root_of(&self, caller: &str) -> String {
        caller
            .strip_prefix("run:")
            .and_then(|id| self.0.runs.list.lock().unwrap().get(id).map(|r| r.state.lock().unwrap().root.clone()))
            .unwrap_or_else(|| caller.to_string())
    }

    fn running_in_tree(&self, root: &str) -> usize {
        self.0.runs.list.lock().unwrap().values().filter(|r| {
            let s = r.state.lock().unwrap();
            s.public.status == "running" && s.root == root
        }).count()
    }

    /// The caller's (or its team tree's) newest run by that name, or the run with that id.
    fn find_child(&self, caller: &str, name: &str) -> Option<Arc<Run>> {
        let root = self.root_of(caller);
        let order = self.0.runs.order.lock().unwrap().clone();
        let list = self.0.runs.list.lock().unwrap();
        if let Some(r) = list.get(name) {
            return Some(r.clone());
        }
        order.iter().rev().filter_map(|id| list.get(id)).find(|r| {
            let s = r.state.lock().unwrap();
            (s.public.caller == caller || s.root == root) && s.public.name == name
        }).cloned()
    }

    fn start_run(&self, agent: &RosterAgent, task: &str, cwd: &str, caller: &str, depth: i64, how: Launch) -> Arc<Run> {
        let id = format!("r{}", self.0.runs.seq.fetch_add(1, Ordering::Relaxed) + 1);
        let (done, _) = watch::channel(false);
        let root = self.root_of(caller);
        let name = if how.name.is_empty() { agent.name.clone() } else { how.name.clone() };
        let run = Arc::new(Run {
            state: Mutex::new(RunState {
                public: PublicRun { id: id.clone(), agent: agent.name.clone(), name, notify: how.notify, cli: agent.cli.clone(), task: task.to_string(), cwd: cwd.to_string(), caller: caller.to_string(), status: "running".into(), activity: "Starting…".into(), started_at: now(), ..PublicRun::default() },
                engine: agent.cli.clone(),
                last_text: String::new(),
                agy_step: None,
                pid: None,
                root,
                agent: agent.clone(),
            }),
            done,
        });
        self.0.runs.list.lock().unwrap().insert(id.clone(), run.clone());
        self.0.runs.order.lock().unwrap().push(id.clone());

        // Subscription CLIs (Claude / Codex / Antigravity) ALWAYS run in a normal interactive
        // PTY session managed by CrewApp (including scheduled tasks) — never headless `-p`.
        if matches!(agent.cli.as_str(), "claude" | "codex" | "agy") {
            let member_name = run.state.lock().unwrap().public.name.clone();
            let root_id = run.state.lock().unwrap().root.clone();
            if !caller.starts_with("schedule:") {
                let _ = crew_core::teams::upsert_member(
                    self.paths(),
                    &root_id,
                    crew_core::teams::TeamMember {
                        id: id.clone(),
                        name: member_name.clone(),
                        cli: agent.cli.clone(),
                        model: agent.model.clone(),
                        effort: agent.effort.clone(),
                        cwd: cwd.to_string(),
                        session_id: how.resume.clone(),
                        created_at: now(),
                    },
                );
            }
            run.state.lock().unwrap().public.activity = "Starting interactive session…".into();
            self.notify_run(&run);
            let _ = self.0.events.try_send(Event::SpawnPtyRun(PtyRunRequest {
                run_id: id,
                name: member_name,
                cli: agent.cli.clone(),
                model: agent.model.clone(),
                effort: agent.effort.clone(),
                cwd: cwd.to_string(),
                task: task.to_string(),
                caller: caller.to_string(),
                resume_session_id: how.resume.clone(),
            }));
            return run;
        }

        // Hard compliance guard: never spawn subscription Claude in headless `-p` mode.
        // Custom API-key providers use `agent.cli == "provider:<id>"` and remain unaffected.
        if agent.cli == "claude" {
            self.finish_run(
                &run,
                "failed",
                None,
                Some("Subscription Claude cannot run in headless `-p` mode for compliance; use an interactive session or a custom API provider.".into()),
            );
            return run;
        }

        let paths = self.paths().clone();
        let config = Config::load(&paths);
        // Its own sub-agents name it as their caller.
        let mut environment = install::session_env(&paths, &self.0.bridge, env::clean_env(), &format!("run:{id}"), &agent.cli);
        environment.insert("CREW_DEPTH".into(), (depth + 1).to_string());
        environment.insert("CREW_RUN_ID".into(), id.clone());
        // A custom provider's agent runs on the CLI that speaks its protocol, in its own home.
        let mut engine = agent.cli.clone();
        let mut pre = Vec::new();
        let mut opts = agent.clone();
        if let Some(provider) = agent.cli.strip_prefix("provider:") {
            let Some(l) = providers::launch(&paths, provider, Some(&agent.model), Some(&agent.effort)) else {
                self.finish_run(&run, "failed", None, Some("Its model provider no longer exists in Crew.".into()));
                return run;
            };
            engine = l.cli.clone();
            pre = l.args;
            providers::apply_env(&mut environment, &l.env);
            opts.model.clear();
            opts.effort.clear();
        }
        run.state.lock().unwrap().engine = engine.clone();
        let command = |key: &str, default: &str| {
            let c = config.str(key).trim();
            if c.is_empty() { default.to_string() } else { c.to_string() }
        };
        // A sub-agent that may delegate further is told how; at the limit it isn't.
        let nested = depth + 1 < max_depth(&config);
        let instructions = match (agent.instructions.trim(), nested) {
            ("", false) => String::new(),
            ("", true) => NESTED_GUIDANCE.to_string(),
            (i, false) => i.to_string(),
            (i, true) => format!("{i}\n\n{NESTED_GUIDANCE}"),
        };
        let mut prompt_file = None;
        let (argv, input) = if engine == "agy" {
            let mut argv = vec![command("agyCommand", "agy")];
            argv.extend(pre);
            argv.extend(agy_args(&opts));
            if let Some(conversation) = &how.resume {
                argv.extend(["--conversation".to_string(), conversation.clone()]);
            }
            let instructions = if how.resume.is_some() { "" } else { instructions.as_str() };
            let text = if instructions.is_empty() {
                task.to_string()
            } else {
                format!("You are {}, an agent another agent handed a task to through Crew. Do the task, then end with your answer: it's returned to them as is.\n\n{instructions}\n\n---\n\nYour task:\n{task}", agent.name)
            };
            (argv, agy_input(&text))
        } else if engine == "codex" {
            install::write_codex_rules(&paths, true); // lets crew-ssh and crew out of Codex's sandbox
            let mut argv = vec![command("codexCommand", "codex")];
            argv.extend(pre);
            argv.extend(codex_args(&opts, cwd));
            if let Some(thread) = &how.resume {
                // `codex exec <its flags> resume <thread> -`
                argv.pop();
                argv.extend(["resume".to_string(), thread.clone(), "-".to_string()]);
            }
            let instructions = if how.resume.is_some() { "" } else { instructions.as_str() };
            (argv, if instructions.is_empty() { task.to_string() } else { format!("{instructions}\n\n---\n\nYour task:\n{task}") })
        } else {
            let instructions = if how.resume.is_some() { "" } else { instructions.as_str() };
            if !instructions.is_empty() {
                let f = std::env::temp_dir().join(format!("crew-agent-{id}-{}.md", std::process::id()));
                let text = format!("You are {}, an agent another agent handed a task to through Crew. Do the task, then end with your answer: it's returned to them as is.\n\n{instructions}\n", agent.name);
                if std::fs::write(&f, text).is_ok() {
                    prompt_file = Some(f);
                }
            }
            let mut argv = vec![command("claudeCommand", "claude")];
            argv.extend(pre);
            argv.extend(claude_args(&opts, prompt_file.as_ref().and_then(|p| p.to_str())));
            match (&how.resume, &how.fork) {
                (Some(session), _) => argv.extend(["--resume".to_string(), session.clone()]),
                (None, Some(parent)) => argv.extend(["--resume".to_string(), parent.clone(), "--fork-session".to_string()]),
                _ => {}
            }
            (argv, task.to_string())
        };
        let launch = agents::shell_command(&argv);
        environment.extend(launch.env);
        let mut cmd = Command::new(&launch.program);
        cmd.args(&launch.args).current_dir(cwd).env_clear().envs(&environment).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.finish_run(&run, "failed", None, Some(e.to_string()));
                return run;
            }
        };
        run.state.lock().unwrap().pid = Some(child.id());
        if let Some(mut stdin) = child.stdin.take() {
            std::thread::spawn(move || {
                let _ = stdin.write_all(input.as_bytes());
            });
        }
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut err) = child.stderr.take() {
            let tail = stderr.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail.lock().unwrap();
                    t.push_str(&String::from_utf8_lossy(&buf[..n]));
                    let extra = t.len().saturating_sub(4000);
                    if extra > 0 {
                        let cut = (extra..t.len()).find(|i| t.is_char_boundary(*i)).unwrap_or(0);
                        t.drain(..cut);
                    }
                }
            });
        }
        let stdout = child.stdout.take();
        let (service, watched, label) = (self.clone(), run.clone(), agent.cli.clone());
        std::thread::spawn(move || {
            if let Some(out) = stdout {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    let line = line.trim();
                    if !line.is_empty() {
                        service.on_run_event(&watched, line);
                    }
                }
            }
            let code = child.wait().ok().and_then(|s| s.code());
            if let Some(f) = prompt_file {
                let _ = std::fs::remove_file(f);
            }
            let (result, last, running) = {
                let s = watched.state.lock().unwrap();
                (s.public.result.clone(), s.last_text.clone(), s.public.status == "running")
            };
            if !running {
                return;
            }
            if code == Some(0) && (!result.is_empty() || !last.is_empty()) {
                service.finish_run(&watched, "done", Some(if result.is_empty() { last } else { result }), None);
            } else {
                let tail = stderr.lock().unwrap().clone();
                let why = tail.lines().filter(|l| !l.trim().is_empty()).next_back().map(str::to_string).unwrap_or_else(|| format!("{label} exited with code {}", code.unwrap_or(-1)));
                service.finish_run(&watched, "failed", None, Some(why));
            }
        });
        self.notify_run(&run);
        run
    }

    pub fn stop_run(&self, id: &str) {
        let run = self.0.runs.list.lock().unwrap().get(id).cloned();
        if let Some(run) = run {
            self.stop(&run);
        }
    }

    pub fn set_run_session(&self, id: &str, session_id: String) {
        let run = self.0.runs.list.lock().unwrap().get(id).cloned();
        if let Some(run) = run {
            let root = {
                let mut s = run.state.lock().unwrap();
                s.public.session_id = Some(session_id.clone());
                s.root.clone()
            };
            let _ = crew_core::teams::update_member_session(self.paths(), &root, id, &session_id);
            self.notify_run(&run);
        }
    }

    /// Cold-resumes a persisted team member after a Crew restart by starting an interactive
    /// child PTY (resuming its saved CLI conversation if available).
    pub fn revive_team_member(&self, root_id: &str, member: &crew_core::teams::TeamMember, task: &str) -> String {
        let agent = RosterAgent {
            name: member.name.clone(),
            cli: member.cli.clone(),
            model: member.model.clone(),
            effort: member.effort.clone(),
            ..Default::default()
        };
        let how = Launch {
            name: member.name.clone(),
            notify: !task.trim().is_empty(),
            resume: member.session_id.clone(),
            fork: None,
        };
        let run = self.start_run(&agent, task, &member.cwd, root_id, 0, how);
        run.state.lock().unwrap().public.id.clone()
    }

    pub fn set_run_activity(&self, id: &str, activity: String) {
        let run = self.0.runs.list.lock().unwrap().get(id).cloned();
        if let Some(run) = run {
            let mut s = run.state.lock().unwrap();
            if s.public.status == "running" && s.public.activity != activity {
                s.public.activity = activity;
                drop(s);
                self.notify_run(&run);
            }
        }
    }

    /// Marks an existing live interactive child run as `"running"` again when it receives
    /// a new task assignment or team message, so the top-right status card, sidebar, and
    /// Agent Team popover immediately reflect its live progress.
    pub fn reactivate_external_run(&self, id: &str, task: Option<String>, activity: String) {
        let run = self.0.runs.list.lock().unwrap().get(id).cloned();
        if let Some(run) = run {
            let mut s = run.state.lock().unwrap();
            let was_running = s.public.status == "running";
            s.public.status = "running".into();
            if !was_running {
                s.public.started_at = now();
                s.public.ended_at = 0;
            }
            if let Some(t) = task.filter(|t| !t.trim().is_empty()) {
                s.public.task = t;
            }
            s.public.activity = activity;
            drop(s);
            let _ = run.done.send_replace(false);
            self.notify_run(&run);
        }
    }

    pub fn finish_external_run(&self, id: &str, status: &str, result: Option<String>, error: Option<String>) {
        let run = self.0.runs.list.lock().unwrap().get(id).cloned();
        if let Some(run) = run {
            let running = run.state.lock().unwrap().public.status == "running";
            if running {
                self.finish_run(&run, status, result, error);
            }
        }
    }

    /// Starts a one-off or scheduled automation run through Crew's headless agent runner and
    /// returns the new run ID so the UI can display live progress or stop it.
    pub fn start_scheduled_run(
        &self,
        task_id: &str,
        name: &str,
        cli: &str,
        model: &str,
        cwd: &str,
        prompt: &str,
    ) -> String {
        let agent = RosterAgent {
            id: format!("schedule-{task_id}"),
            name: name.to_string(),
            cli: cli.to_string(),
            model: model.to_string(),
            effort: String::new(),
            access: "edit".into(),
            instructions: String::new(),
        };
        let run = self.start_run(
            &agent,
            prompt,
            cwd,
            &format!("schedule:{task_id}"),
            0,
            Launch { name: name.to_string(), notify: false, resume: None, fork: None },
        );
        let id = run.state.lock().unwrap().public.id.clone();
        id
    }

    /// Starts a cross-CLI Agent Team member under `caller` (uses interactive PTY for Claude/Codex/Agy
    /// and headless runner for custom providers).
    pub fn start_team_member_run(
        &self,
        caller: &str,
        name: &str,
        cli: &str,
        cwd: &str,
        prompt: &str,
    ) -> String {
        let agent = RosterAgent {
            id: format!("team-{name}"),
            name: name.to_string(),
            cli: cli.to_string(),
            model: String::new(),
            effort: String::new(),
            access: "edit".into(),
            instructions: String::new(),
        };
        let run = self.start_run(
            &agent,
            prompt,
            cwd,
            caller,
            0,
            Launch { name: name.to_string(), notify: true, resume: None, fork: None },
        );
        let id = run.state.lock().unwrap().public.id.clone();
        id
    }

    fn stop(&self, run: &Run) {
        let (running, pid) = {
            let s = run.state.lock().unwrap();
            (s.public.status == "running", s.pid)
        };
        if !running {
            return;
        }
        // Said first: the process going away shouldn't read as a failure.
        self.finish_run(run, "stopped", None, Some("Stopped by the user".into()));
        // The CLI runs under cmd.exe: stop the whole tree, not just the shell.
        if let Some(pid) = pid {
            let mut kill = Command::new("taskkill");
            kill.args(["/pid", &pid.to_string(), "/T", "/F"]).stdout(Stdio::null()).stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                kill.creation_flags(0x0800_0000);
            }
            let _ = kill.status();
        }
    }

    pub fn stop_all_runs(&self) {
        let all: Vec<Arc<Run>> = self.0.runs.list.lock().unwrap().values().cloned().collect();
        for r in all {
            self.stop(&r);
        }
    }

    pub fn list_runs(&self) -> Vec<PublicRun> {
        let order = self.0.runs.order.lock().unwrap().clone();
        let list = self.0.runs.list.lock().unwrap();
        order.iter().filter_map(|id| list.get(id)).map(|r| r.state.lock().unwrap().public.clone()).collect()
    }

    async fn wait_for(run: &Run, ms: u64) -> bool {
        let mut rx = run.done.subscribe();
        tokio::time::timeout(Duration::from_millis(ms), rx.wait_for(|d| *d)).await.is_ok_and(|r| r.is_ok())
    }

    /// The `crew` command's requests. False when `op` isn't one of them.
    pub(crate) async fn run_agent_op(&self, op: &str, m: &Value, reply: &Reply) -> bool {
        let text = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let timeout = m.get("timeout").and_then(Value::as_u64).filter(|t| *t > 0).unwrap_or(WAIT_MS).min(WAIT_MS);
        match op {
            "agents" => {
                let list: Vec<Value> = roster::list(self.paths()).iter().map(|a| json!({"name": a.name, "cli": a.cli, "model": a.model, "effort": a.effort, "access": if a.access.is_empty() { "read" } else { &a.access }, "instructions": a.instructions})).collect();
                reply.send(json!({"type": "result", "agents": list})).await;
            }
            "ask" => {
                let wanted = text("agent");
                let Some(a) = roster::find(self.paths(), &wanted) else {
                    let names = roster::list(self.paths()).iter().map(|x| x.name.clone()).collect::<Vec<_>>().join(", ");
                    let names = if names.is_empty() { "none yet (add them under Agents in Crew)".to_string() } else { names };
                    reply.fail(&format!("No agent named \"{}\". Agents: {names}.", roster::clean_name(&wanted))).await;
                    return true;
                };
                let depth = m.get("depth").and_then(Value::as_i64).unwrap_or(0);
                if let Err(why) = self.may_delegate(&text("session"), depth) {
                    reply.fail(&why).await;
                    return true;
                }
                let (task, cwd) = (text("task"), text("cwd"));
                if task.trim().is_empty() {
                    reply.fail("No task given.").await;
                    return true;
                }
                if cwd.is_empty() || !Path::new(&cwd).exists() {
                    reply.fail("The working folder was not found.").await;
                    return true;
                }
                let run = self.start_run(&a, &task, &cwd, &text("session"), depth, Launch::default());
                let id = run.state.lock().unwrap().public.id.clone();
                reply.status(&format!("started {} as {id}", a.name)).await;
                if m.get("bg").and_then(Value::as_bool).unwrap_or(false) {
                    reply.out(format!("{id}\n").as_bytes()).await;
                    reply.exit(0).await;
                    return true;
                }
                let finished = Self::wait_for(&run, timeout).await;
                let public = run.state.lock().unwrap().public.clone();
                reply.out(format!("{}\n", report(&public)).as_bytes()).await;
                reply.exit(if !finished { 3 } else if public.status == "done" { 0 } else { 1 }).await;
            }
            "subagent" => self.start_subagent(m, reply, timeout).await,
            "subagent_send" => self.follow_up(m, reply).await,
            "subagent_list" => {
                let session = text("session");
                let root = self.root_of(&session);
                let mut live_names: Vec<String> = Vec::new();
                let mut mine: Vec<String> = {
                    let order = self.0.runs.order.lock().unwrap().clone();
                    let list = self.0.runs.list.lock().unwrap();
                    order
                        .iter()
                        .filter_map(|id| list.get(id))
                        .filter_map(|r| {
                            let s = r.state.lock().unwrap();
                            if s.public.caller == session || s.root == root {
                                let r = &s.public;
                                let nm = if r.name.is_empty() { &r.agent } else { &r.name };
                                live_names.push(nm.to_ascii_lowercase());
                                Some(format!("{nm}\t{}\t{}\t{}\t{}", r.status, r.cli, elapsed(r), short(&r.task, 60)))
                            } else {
                                None
                            }
                        })
                        .collect()
                };
                for m in crew_core::teams::load(self.paths(), &root).members {
                    if !live_names.contains(&m.name.to_ascii_lowercase()) {
                        mine.push(format!("{}\toffline\t{}\t-\t(persisted team member; message to wake)", m.name, m.cli));
                    }
                }
                let body = if mine.is_empty() { "No sub-agents yet.".to_string() } else { mine.join("\n") };
                reply.out(format!("{body}\n").as_bytes()).await;
                reply.exit(0).await;
            }
            "team" => {
                let config = Config::load(self.paths());
                if !config.raw().get("agentTeamEnabled").and_then(Value::as_bool).unwrap_or(true) {
                    reply.fail("TEAM_DISABLED: enable Agent Teams in Crew > Plugins > Built-in tools before using the task board").await;
                    return true;
                }
                let session = text("session");
                let root = self.root_of(&session);
                let sub = text("sub");
                let paths = self.paths();
                let session_run_id = session.strip_prefix("run:").unwrap_or(&session);
                let caller = {
                    let is_child = !session.is_empty() && session != root;
                    if !is_child {
                        crew_core::teams::TeamCaller::lead(&root)
                    } else {
                        let name = self
                            .0
                            .runs
                            .list
                            .lock()
                            .unwrap()
                            .values()
                            .find_map(|r| {
                                let s = r.state.lock().unwrap();
                                (s.public.id == session_run_id || s.public.session_id.as_deref() == Some(session.as_str()))
                                    .then(|| if s.public.name.is_empty() { s.public.agent.clone() } else { s.public.name.clone() })
                            })
                            .unwrap_or_else(|| session_run_id.to_string());
                        crew_core::teams::TeamCaller::member(session_run_id, name)
                    }
                };
                let str_list = |key: &str| -> Option<Vec<String>> {
                    m.get(key).and_then(Value::as_array).map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                };
                match sub.as_str() {
                    "policy" => {
                        reply.out(format!("{}\n", crew_core::teams::TEAM_POLICY).as_bytes()).await;
                        reply.exit(0).await;
                    }
                    "list" | "tasks" | "" => {
                        let status = text("status");
                        let status = if status.is_empty() {
                            None
                        } else {
                            match crew_core::teams::TeamTaskStatus::parse(&status) {
                                Some(s) => Some(s),
                                None => {
                                    reply.fail(&format!("TEAM_INVALID_ARGUMENT: unknown status {status:?}")).await;
                                    return true;
                                }
                            }
                        };
                        let filter = crew_core::teams::TaskListFilter {
                            status,
                            owner: m.get("owner").and_then(Value::as_str).map(str::to_string),
                            unowned: m.get("unowned").and_then(Value::as_bool),
                            ready: m.get("ready").and_then(Value::as_bool),
                        };
                        match crew_core::teams::list_tasks(paths, &root, &filter) {
                            Ok(tasks) => {
                                let out = serde_json::to_string(&json!({"tasks": tasks})).unwrap_or_else(|_| "{\"tasks\":[]}".into());
                                reply.out(format!("{out}\n").as_bytes()).await;
                                reply.exit(0).await;
                            }
                            Err(e) => reply.fail(&e.to_string()).await,
                        }
                    }
                    "get" => {
                        let id = text("id");
                        match crew_core::teams::get_task(paths, &root, &id) {
                            Ok(task) => {
                                let out = serde_json::to_string(&task).unwrap_or_default();
                                reply.out(format!("{out}\n").as_bytes()).await;
                                reply.exit(0).await;
                            }
                            Err(e) => reply.fail(&e.to_string()).await,
                        }
                    }
                    "create" | "add" => {
                        let subject = {
                            let s = text("subject");
                            if s.is_empty() { text("title") } else { s }
                        };
                        let description = text("description");
                        let req = crew_core::teams::CreateTaskRequest {
                            subject,
                            description,
                            blocked_by: str_list("blockedBy").unwrap_or_default(),
                            write_scopes: str_list("writeScopes").unwrap_or_default(),
                        };
                        match crew_core::teams::create_task(paths, &root, req) {
                            Ok(t) => {
                                let _ = self.0.events.try_send(Event::Activity("team".into()));
                                let out = serde_json::to_string(&t).unwrap_or_default();
                                reply.out(format!("{out}\n").as_bytes()).await;
                                reply.exit(0).await;
                            }
                            Err(e) => reply.fail(&e.to_string()).await,
                        }
                    }
                    "update" => {
                        let id = text("id");
                        let action_str = text("action");
                        let Some(action) = crew_core::teams::TeamTaskAction::parse(&action_str) else {
                            reply.fail("TEAM_INVALID_ARGUMENT: action must be one of claim, release, edit, set_dependencies, complete, reopen, reassign, delete").await;
                            return true;
                        };
                        let expected_revision = m
                            .get("expectedRevision")
                            .and_then(Value::as_u64)
                            .unwrap_or_else(|| {
                                crew_core::teams::get_task(paths, &root, &id)
                                    .map(|t| t.revision)
                                    .unwrap_or(1)
                            });
                        let owner_raw = m.get("owner").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                        let (owner_id, owner_name) = match owner_raw {
                            None => (None, None),
                            Some("lead") => (Some(root.clone()), Some("lead".to_string())),
                            Some(name) => {
                                let matched = self.0.runs.list.lock().unwrap().values().find_map(|r| {
                                    let s = r.state.lock().unwrap();
                                    let in_tree = s.root == root || s.public.caller == root;
                                    let hit = s.public.id == name || s.public.name == name || s.public.agent == name;
                                    (in_tree && hit).then(|| {
                                        let label = if s.public.name.is_empty() { s.public.agent.clone() } else { s.public.name.clone() };
                                        (s.public.id.clone(), label)
                                    })
                                });
                                match matched {
                                    Some((oid, oname)) => (Some(oid), Some(oname)),
                                    None => (Some(name.to_string()), Some(name.to_string())),
                                }
                            }
                        };
                        let req = crew_core::teams::UpdateTaskRequest {
                            task_id: id,
                            expected_revision,
                            action,
                            subject: m.get("subject").and_then(Value::as_str).map(str::to_string),
                            description: m.get("description").and_then(Value::as_str).map(str::to_string),
                            blocked_by: str_list("blockedBy"),
                            write_scopes: str_list("writeScopes"),
                            owner_id,
                            owner_name,
                        };
                        match crew_core::teams::update_task(paths, &root, &caller, req) {
                            Ok(t) => {
                                if t.status == crew_core::teams::TeamTaskStatus::InProgress {
                                    if let Some(ref oid) = t.owner_id {
                                        self.reactivate_external_run(
                                            oid,
                                            Some(t.subject.clone()),
                                            format!("Working on {}: {}", t.id, short(&t.subject, 50)),
                                        );
                                    }
                                }
                                let _ = self.0.events.try_send(Event::Activity("team".into()));
                                let out = serde_json::to_string(&t).unwrap_or_default();
                                reply.out(format!("{out}\n").as_bytes()).await;
                                reply.exit(0).await;
                            }
                            Err(e) => reply.fail(&e.to_string()).await,
                        }
                    }
                    "msg" => {
                        let to = text("to");
                        let body = text("body");
                        let from = text("from");
                        let from = if from.is_empty() { caller.name.clone() } else { from };
                        if to.trim().is_empty() || body.trim().is_empty() {
                            reply.fail("usage: crew team msg <to|all> \"<message>\"").await;
                            return true;
                        }
                        match crew_core::teams::post_message(paths, &root, &from, &to, &body) {
                            Ok(msg) => {
                                let to_trimmed = to.trim();
                                let mut deliver_to_lead = false;
                                let mut target_run_ids: Vec<String> = Vec::new();
                                if to_trimmed.eq_ignore_ascii_case("lead") {
                                    deliver_to_lead = !caller.is_lead;
                                } else if to_trimmed.eq_ignore_ascii_case("all") {
                                    deliver_to_lead = !caller.is_lead;
                                    let list = self.0.runs.list.lock().unwrap();
                                    for r in list.values() {
                                        let s = r.state.lock().unwrap();
                                        let in_tree = s.root == root || s.public.caller == root;
                                        let is_sender = s.public.id == session_run_id
                                            || s.public.session_id.as_deref() == Some(session.as_str())
                                            || (!from.is_empty() && s.public.name.eq_ignore_ascii_case(&from));
                                        if in_tree && !is_sender && !target_run_ids.contains(&s.public.id) {
                                            target_run_ids.push(s.public.id.clone());
                                        }
                                    }
                                } else {
                                    let list = self.0.runs.list.lock().unwrap();
                                    for r in list.values() {
                                        let s = r.state.lock().unwrap();
                                        let in_tree = s.root == root || s.public.caller == root;
                                        let hit = s.public.id.eq_ignore_ascii_case(to_trimmed)
                                            || s.public.name.eq_ignore_ascii_case(to_trimmed)
                                            || s.public.agent.eq_ignore_ascii_case(to_trimmed);
                                        if in_tree && hit && !target_run_ids.contains(&s.public.id) {
                                            target_run_ids.push(s.public.id.clone());
                                        }
                                    }
                                }
                                let mut revived = 0usize;
                                if !deliver_to_lead && target_run_ids.is_empty() && !to_trimmed.eq_ignore_ascii_case("all") {
                                    let persisted = crew_core::teams::load(paths, &root).members;
                                    if let Some(pm) = persisted.iter().find(|pm| {
                                        pm.name.eq_ignore_ascii_case(to_trimmed) || pm.id.eq_ignore_ascii_case(to_trimmed)
                                    }) {
                                        let prompt = format!(
                                            "[Crew Team] Message from {from} (to {to_trimmed}):\n\n{}\n\n(Reply with: crew team msg {from} \"<reply>\")",
                                            body.trim()
                                        );
                                        self.revive_team_member(&root, pm, &prompt);
                                        revived = 1;
                                    }
                                }
                                let n_targets = target_run_ids.len() + usize::from(deliver_to_lead);
                                if n_targets > 0 {
                                    self.send(Event::TeamMessage(crate::TeamMessageDelivery {
                                        root_id: root.clone(),
                                        from: from.clone(),
                                        to: to_trimmed.to_string(),
                                        target_run_ids,
                                        deliver_to_lead,
                                        body: body.clone(),
                                    }));
                                }
                                let _ = self.0.events.try_send(Event::Activity("team".into()));
                                let note = if revived > 0 {
                                    " (cold-resumed persisted member)".to_string()
                                } else if n_targets > 0 {
                                    format!(" (queued for live delivery to {n_targets} recipient(s))")
                                } else {
                                    " (saved to team inbox)".to_string()
                                };
                                reply.out(format!("sent {} to {}{note}\n", msg.id, msg.to).as_bytes()).await;
                                reply.exit(0).await;
                            }
                            Err(e) => reply.fail(&e.to_string()).await,
                        }
                    }
                    "inbox" => {
                        let st = crew_core::teams::load(paths, &root);
                        let body = if st.messages.is_empty() {
                            "No team messages yet.".to_string()
                        } else {
                            st.messages
                                .iter()
                                .rev()
                                .take(20)
                                .rev()
                                .map(|m| format!("[{}] {} -> {}: {}", m.id, m.from, m.to, m.body))
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                        reply.out(format!("{body}\n").as_bytes()).await;
                        reply.exit(0).await;
                    }
                    other => reply.fail(&format!("unknown team subcommand: {other}")).await,
                }
            }
            "subagent_models" => {
                let config = Config::load(self.paths());
                let body = if !model_choice(&config) {
                    "Choosing models for sub-agents is off in Crew: start them without --model; they use their CLI's default.".to_string()
                } else {
                    let allowed = allowed_models(&config);
                    if allowed.is_empty() {
                        "No models are allowed for sub-agents yet (Crew > Plugins > Sub-agents).".to_string()
                    } else {
                        allowed.iter().map(|(cli, model)| format!("--cli {cli} --model {model}")).collect::<Vec<_>>().join("\n")
                    }
                };
                reply.out(format!("{body}\n").as_bytes()).await;
                reply.exit(0).await;
            }
            "wait" | "result" => {
                let timeout = if op == "result" { 1 } else { timeout };
                let ids: Vec<String> = m.get("ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
                let session = text("session");
                let list: Vec<Option<Arc<Run>>> = ids.iter().map(|id| self.find_child(&session, id)).collect();
                if list.is_empty() || list.iter().any(Option::is_none) {
                    let known = self.0.runs.order.lock().unwrap().join(", ");
                    reply.fail(&format!("Unknown run id. Runs: {}.", if known.is_empty() { "none" } else { &known })).await;
                    return true;
                }
                let start = std::time::Instant::now();
                for r in list.iter().flatten() {
                    Self::wait_for(r, timeout.saturating_sub(start.elapsed().as_millis() as u64)).await;
                }
                let publics: Vec<PublicRun> = list.iter().flatten().map(|r| r.state.lock().unwrap().public.clone()).collect();
                let body = publics.iter().map(report).collect::<Vec<_>>().join("\n\n");
                reply.out(format!("{body}\n").as_bytes()).await;
                let code = if publics.iter().any(|r| r.status == "running") { 3 } else if publics.iter().all(|r| r.status == "done") { 0 } else { 1 };
                reply.exit(code).await;
            }
            "stop" => {
                let id = text("id");
                let Some(run) = self.find_child(&text("session"), &id) else {
                    reply.fail(&format!("No sub-agent or run named {id}.")).await;
                    return true;
                };
                self.stop(&run);
                let public = run.state.lock().unwrap().public.clone();
                reply.out(format!("{}\n", report(&public)).as_bytes()).await;
                reply.exit(0).await;
            }
            "runs" => {
                let session = text("session");
                let mine: Vec<String> = self
                    .list_runs()
                    .iter()
                    .filter(|r| session.is_empty() || r.caller == session)
                    .map(|r| format!("{}\t{}\t{}\t{}\t{}", r.id, r.agent, r.status, elapsed(r), short(&r.task, 60)))
                    .collect();
                let body = if mine.is_empty() { "No agent runs yet.".to_string() } else { mine.join("\n") };
                reply.out(format!("{body}\n").as_bytes()).await;
                reply.exit(0).await;
            }
            _ => return false,
        }
        true
    }

    fn running_in_tree_for_cli(&self, root: &str, cli: &str) -> usize {
        self.0
            .runs
            .list
            .lock()
            .unwrap()
            .values()
            .filter(|r| {
                let s = r.state.lock().unwrap();
                s.public.status == "running" && s.root == root && s.public.cli == cli
            })
            .count()
    }

    fn may_delegate(&self, caller: &str, depth: i64) -> Result<(), String> {
        self.may_delegate_for(caller, depth, "")
    }

    /// Whether a caller at this depth may start another run for `cli` in its tree.
    fn may_delegate_for(&self, caller: &str, depth: i64, cli: &str) -> Result<(), String> {
        let config = Config::load(self.paths());
        let max = max_depth(&config);
        if depth >= max {
            return Err(format!("Delegation depth: current {depth}, maximum {max}. Do not start sub-agents at this depth; carry out the work directly."));
        }
        let root = self.root_of(caller);
        let cli_limit = max_parallel_for(&config, cli);
        let running_cli = if matches!(cli, "claude" | "codex" | "agy") {
            self.running_in_tree_for_cli(&root, cli)
        } else {
            self.running_in_tree(&root)
        };
        if running_cli >= cli_limit {
            return Err(format!(
                "{running_cli} {cli} sub-agents are already running (safety limit is {cli_limit}). Wait for one to finish (crew wait <name>), or do this part yourself."
            ));
        }
        Ok(())
    }

    /// `crew subagent`: a sub-agent the caller starts itself, by default on its own CLI. It returns at
    /// once with the sub-agent's name; the result reaches the caller's session as a new message.
    async fn start_subagent(&self, m: &Value, reply: &Reply, timeout: u64) {
        let text = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let (session, task, cwd) = (text("session"), text("task"), text("cwd"));
        let depth = m.get("depth").and_then(Value::as_i64).unwrap_or(0);
        if task.is_empty() {
            return reply.fail("No task given.").await;
        }
        if cwd.is_empty() || !Path::new(&cwd).exists() {
            return reply.fail("The working folder was not found.").await;
        }
        // A saved agent is a preset; otherwise the caller's own CLI, or the one asked for.
        let preset = text("preset");
        let mut agent = if preset.is_empty() {
            let cli = Some(text("cli")).filter(|c| !c.is_empty()).or_else(|| Some(text("parent_cli")).filter(|c| ["claude", "codex", "agy"].contains(&c.as_str()))).unwrap_or_else(|| "claude".into());
            if !(["claude", "codex", "agy"].contains(&cli.as_str()) || cli.starts_with("provider:")) {
                return reply.fail(&format!("Unknown --cli {cli}: use claude, codex or agy.")).await;
            }
            RosterAgent { name: String::new(), cli, access: "edit".into(), ..RosterAgent::default() }
        } else {
            let Some(a) = roster::find(self.paths(), &preset) else {
                let names = roster::list(self.paths()).iter().map(|x| x.name.clone()).collect::<Vec<_>>().join(", ");
                return reply.fail(&format!("No saved agent named {preset}. Saved agents: {}.", if names.is_empty() { "none" } else { &names })).await;
            };
            a
        };
        if let Err(why) = self.may_delegate_for(&session, depth, &agent.cli) {
            return reply.fail(&why).await;
        }
        let access = text("access");
        if !access.is_empty() {
            if !["read", "edit", "full"].contains(&access.as_str()) {
                return reply.fail("--access is read, edit or full.").await;
            }
            agent.access = access;
        }
        let (model, effort) = (text("model"), text("effort"));
        if !effort.is_empty() && model.is_empty() {
            return reply.fail("--effort needs --model in the same call (crew models lists them).").await;
        }
        if !model.is_empty() {
            let config = Config::load(self.paths());
            if !model_choice(&config) {
                return reply.fail("Choosing models for sub-agents is off in Crew: leave out --model.").await;
            }
            if !allowed_models(&config).iter().any(|(c, x)| *c == agent.cli && *x == model) {
                return reply.fail(&format!("{} / {model} is not one of the models allowed for sub-agents. Run crew models.", agent.cli)).await;
            }
            agent.model = model;
            agent.effort = effort;
        }
        // Its name: the one asked for, the saved agent's, or the first free agent-N.
        let taken: Vec<String> = self.list_runs().iter().filter(|r| r.caller == session).map(|r| r.name.clone()).collect();
        let mut name = text("name").to_lowercase();
        if name.is_empty() && !preset.is_empty() {
            name = agent.name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        }
        if name.is_empty() {
            name = (1..).map(|n| format!("agent-{n}")).find(|n| !taken.contains(n)).unwrap_or_default();
        } else if !valid_name(&name) {
            return reply.fail("A name is 1-32 lower-case letters, digits or hyphens, starting with a letter (and not lead).").await;
        } else if taken.contains(&name) {
            return reply.fail(&format!("You already have a sub-agent named {name}: pick another name, or give it a follow-up with crew send {name}.")).await;
        }
        // The card in the window is titled by its description when it has one.
        if agent.name.is_empty() {
            agent.name = Some(text("description")).filter(|d| !d.is_empty()).unwrap_or_else(|| name.clone());
        }
        // A fork starts from the caller's conversation so far: a Claude session, into a Claude child.
        let fork = m.get("fork").and_then(Value::as_bool).unwrap_or(false);
        if fork && (agent.cli != "claude" || text("parent_cli") != "claude" || session.is_empty() || session.starts_with("run:")) {
            return reply.fail("--fork works from a Claude session into a Claude sub-agent only. Start it without --fork and give it the context it needs.").await;
        }
        let wait = m.get("wait").and_then(Value::as_bool).unwrap_or(false);
        // A sub-agent's own sub-agents can't post into a session: they're waited for.
        let notify = !wait && !session.is_empty() && !session.starts_with("run:");
        let how = Launch { name: name.clone(), notify, resume: None, fork: fork.then(|| session.clone()) };
        let run = self.start_run(&agent, &task, &cwd, &session, depth, how);
        if !wait {
            let id = run.state.lock().unwrap().public.id.clone();
            let next = if notify { "its result will be delivered to you when it finishes" } else { "crew wait it for its answer" };
            reply.out(format!("started subagent {name} ({id}); {next}\n").as_bytes()).await;
            return reply.exit(0).await;
        }
        let finished = Self::wait_for(&run, timeout).await;
        let public = run.state.lock().unwrap().public.clone();
        reply.out(format!("{}\n", report(&public)).as_bytes()).await;
        reply.exit(if !finished { 3 } else if public.status == "done" { 0 } else { 1 }).await;
    }

    /// `crew send <name> <message>`: continues a finished sub-agent's own conversation.
    async fn follow_up(&self, m: &Value, reply: &Reply) {
        let text = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let (session, name, message) = (text("session"), text("name"), text("message"));
        if message.is_empty() {
            return reply.fail("No message given.").await;
        }
        let Some(run) = self.find_child(&session, &name) else {
            return reply.fail(&format!("No sub-agent named {name}. Run crew list.")).await;
        };
        let (public, agent) = {
            let s = run.state.lock().unwrap();
            (s.public.clone(), s.agent.clone())
        };
        if public.status == "running" {
            return reply.fail(&format!("{name} is still running: wait for its result, then send the follow-up.")).await;
        }
        if matches!(agent.cli.as_str(), "claude" | "codex" | "agy") {
            let root = self.root_of(&session);
            let from = if session == root || session.is_empty() { "lead".to_string() } else { session.clone() };
            let to = if public.name.is_empty() { public.agent.clone() } else { public.name.clone() };
            if let Err(e) = crew_core::teams::post_message(self.paths(), &root, &from, &to, &message) {
                return reply.fail(&e.to_string()).await;
            }
            self.send(Event::TeamMessage(crate::TeamMessageDelivery {
                root_id: root,
                from,
                to: to.clone(),
                target_run_ids: vec![public.id.clone()],
                deliver_to_lead: false,
                body: message,
            }));
            let _ = self.0.events.try_send(Event::Activity("team".into()));
            reply.out(format!("delivered follow-up directly to {to}'s interactive session\n").as_bytes()).await;
            reply.exit(0).await;
            return;
        }
        let Some(conversation) = public.session_id.clone() else {
            return reply.fail(&format!("{name} left no conversation to continue: start a new sub-agent with the full context.")).await;
        };
        let depth = m.get("depth").and_then(Value::as_i64).unwrap_or(0);
        if let Err(why) = self.may_delegate(&session, depth) {
            return reply.fail(&why).await;
        }
        let how = Launch { name: public.name.clone(), notify: public.notify, resume: Some(conversation), fork: None };
        let next = self.start_run(&agent, &message, &public.cwd, &session, depth, how);
        let id = next.state.lock().unwrap().public.id.clone();
        reply.out(format!("sent to {name} ({id}); its answer will come like its first one\n").as_bytes()).await;
        reply.exit(0).await;
    }

    /// Codex's models for this account, from its app-server. Blocks; None when it can't say.
    pub fn codex_models(&self) -> Option<Vec<CodexModel>> {
        let config = Config::load(self.paths());
        let c = config.str("codexCommand");
        let launch = agents::shell_command(&[if c.is_empty() { "codex".to_string() } else { c.to_string() }, "app-server".to_string()]);
        let mut cmd = Command::new(&launch.program);
        cmd.args(&launch.args).env_clear().envs(env::clean_env()).envs(launch.env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd.spawn().ok()?;
        let pid = child.id();
        let mut stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let _ = writeln!(stdin, "{}", json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"crew","title":"Crew","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}}));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut out = None;
        while let Ok(line) = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
            match m.get("id").and_then(Value::as_i64) {
                Some(1) => {
                    let _ = writeln!(stdin, "{}", json!({"method":"initialized"}));
                    let _ = writeln!(stdin, "{}", json!({"id":2,"method":"model/list","params":{}}));
                }
                Some(2) => {
                    let list: Vec<CodexModel> = m
                        .pointer("/result/data")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|x| !x.get("hidden").and_then(Value::as_bool).unwrap_or(false))
                        .filter_map(|x| {
                            let id = x.get("id").and_then(Value::as_str)?;
                            Some(CodexModel {
                                value: x.get("model").and_then(Value::as_str).unwrap_or(id).to_string(),
                                label: x.get("displayName").and_then(Value::as_str).unwrap_or(id).to_string(),
                                is_default: x.get("isDefault").and_then(Value::as_bool).unwrap_or(false),
                                efforts: x.get("supportedReasoningEfforts").and_then(Value::as_array).into_iter().flatten().filter_map(|e| e.get("reasoningEffort").and_then(Value::as_str)).map(str::to_string).collect(),
                                default_effort: x.get("defaultReasoningEffort").and_then(Value::as_str).unwrap_or("").to_string(),
                            })
                        })
                        .collect();
                    if !list.is_empty() {
                        out = Some(list);
                    }
                    break;
                }
                _ => {}
            }
        }
        drop(stdin);
        let mut kill = Command::new("taskkill");
        kill.args(["/pid", &pid.to_string(), "/T", "/F"]).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            kill.creation_flags(0x0800_0000);
        }
        let _ = kill.status();
        let _ = child.wait();
        out
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CodexModel {
    pub value: String,
    pub label: String,
    pub is_default: bool,
    pub efforts: Vec<String>,
    pub default_effort: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_becomes_each_clis_flags() {
        let read = RosterAgent { access: "read".into(), model: "opus".into(), ..Default::default() };
        let args = claude_args(&read, Some("p.md"));
        assert!(args.windows(2).any(|w| w == ["--permission-mode", "dontAsk"]));
        assert!(args.contains(&"--disallowedTools".to_string()) && args.contains(&"--append-system-prompt-file".to_string()));
        let full = RosterAgent { access: "full".into(), ..Default::default() };
        assert!(claude_args(&full, None).windows(2).any(|w| w == ["--permission-mode", "bypassPermissions"]));
        assert!(codex_args(&full, "C:/x").contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        let edit = RosterAgent { access: "edit".into(), effort: "high".into(), ..Default::default() };
        let args = codex_args(&edit, "C:/x");
        assert!(args.windows(2).any(|w| w == ["--sandbox", "workspace-write"]));
        assert!(args.contains(&"model_reasoning_effort=high".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn says_what_a_tool_is_doing() {
        assert_eq!(describe_tool("Read", &json!({"file_path":"C:/a/b.rs"})), "Reading b.rs");
        assert_eq!(describe_tool("Bash", &json!({"command":"ls   -la"})), "Running ls -la");
        assert_eq!(describe_tool("Other", &json!({})), "Using Other");
    }

    #[test]
    fn a_report_says_how_it_went() {
        let mut r = PublicRun { id: "r1".into(), agent: "A".into(), name: "A".into(), notify: false, cli: "claude".into(), task: "t".into(), cwd: "c".into(), caller: "".into(), status: "running".into(), activity: "Thinking…".into(), started_at: now(), ended_at: 0, result: "".into(), error: "".into(), session_id: None };
        assert!(report(&r).contains("crew wait r1"));
        r.status = "done".into();
        r.ended_at = r.started_at + 65_000;
        r.result = " answer ".into();
        assert!(report(&r).contains("· 1m 5s") && report(&r).ends_with("answer"));
    }
}
