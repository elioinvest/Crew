//! Custom model sessions: Crew's own chat for DeepSeek Harness's agent, drawn after Harness's chat
//! (MIT; github.com/deepseek-ai/deepseek-harness, packages/client/ui-chat, ui-conversation,
//! ui-permission-presets, ui-approval, ui-trajectory), with its wording. A header with the title, the
//! agent mode and the Conversation / Trajectory tabs; your messages as bubbles with their time; each
//! turn's steps folded under one row ("已完成，用时 12s", "处理失败"); failures with Harness's code; the
//! answer as Markdown; approvals and questions as cards; and Harness's composer: attachments, the
//! permission mode, the model, send or stop, and the turn and step count. No terminal: the agent runs
//! in a `dsh --profile sdk` process per session, spoken to over JSON-RPC.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use base64::Engine;
use crew_core::composer::{self, TriggerKind};
use crew_core::files;
use crew_core::harness::{self, Incoming, Launch, Runtime};
use crew_core::harness_chat::{self as hc, Chat, Ending, Step, Turn};
use gpui::{ExternalPaths, ScrollHandle, Subscription, deferred};
use gpui_component::text::TextView;

use super::*;
use crate::i18n::zh;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Chat,
    Trajectory,
}

struct Approval {
    id: Value,
    tool: String,
    reason: String,
}

struct Question {
    id: Value,
    request_id: String,
    questions: Vec<Value>,
    /// Chosen option labels by question id.
    chosen: HashMap<String, Vec<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SuggestIcon {
    Command,
    File,
    Folder,
    Conversation,
}

#[derive(Clone)]
struct HarnessSuggestItem {
    icon: SuggestIcon,
    label: String,
    description: String,
    insert: String,
    name: String,
    rel: String,
}

struct HarnessSuggest {
    kind: TriggerKind,
    start: usize,
    caret: usize,
    items: Vec<HarnessSuggestItem>,
    index: usize,
    loading: bool,
    scroll: ScrollHandle,
}

static HARNESS_FILE_SEARCH: AtomicU64 = AtomicU64::new(0);

/// DeepSeek Harness native slash commands (from @deepseek-ai/dsh-*).
const HARNESS_COMMANDS: [(&str, &str, &str, &str); 6] = [
    ("plan", "[off|message]", "Enter or leave plan mode", "进入或退出计划模式（先规划再执行）"),
    ("goal", "[objective|clear|pause|resume]", "Set or view a long-running task goal", "设置、查看、暂停或恢复长程任务目标"),
    ("compact", "", "Compact older conversation history", "压缩较早的对话上下文"),
    ("permission", "<read-only|workspace-write|danger-full-access>", "Switch the permission preset", "切换权限预设"),
    ("feedback", "<text>", "Record feedback about this session", "记录当前会话的反馈"),
    ("export", "", "Export this session log", "导出当前会话日志"),
];

pub(super) struct HarnessChat {
    pub(super) key: u64,
    pub(super) id: String,
    pub(super) cwd: PathBuf,
    /// When it was opened (ms): a new session's card sorts by it until Harness keeps it.
    created: f64,
    chat: Chat,
    events: Vec<Value>,
    runtime: Option<Arc<Runtime>>,
    starting: bool,
    loading: bool,
    tx: Sender<Incoming>,
    rx: Receiver<Incoming>,
    running: bool,
    busy_since: Option<Instant>,
    active_subagents: HashSet<String>,
    provider: String,
    model: String,
    error: Option<String>,
    approvals: Vec<Approval>,
    questions: Vec<Question>,
    input: Entity<TextareaState>,
    images: Vec<PathBuf>,
    suggest: Option<HarnessSuggest>,
    tab: Tab,
    /// Turns opened (by index) and steps opened (turn index, step index).
    open_turns: HashSet<usize>,
    open_steps: HashSet<(usize, usize)>,
    scroll: ScrollHandle,
    /// Sent, not yet in the log: shown at once.
    sent: Vec<(String, usize)>,
    /// Calls waiting for the runtime to be up.
    queued: Vec<(String, Value)>,
    /// Reasoning effort the runtime starts with; empty for the model's default.
    effort: String,
    /// Turns whose usage details, changed files and action cards are opened or set aside.
    open_usage: HashSet<usize>,
    open_files: HashSet<(usize, usize)>,
    dismissed_cards: HashSet<usize>,
    todos_open: bool,
    _input_events: Subscription,
}

use crew_core::harness::{save_route, saved_route};

fn clock(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    let t = chrono::DateTime::from_timestamp_millis(ms).map(|d| d.with_timezone(&chrono::Local));
    t.map_or_else(String::new, |d| d.format("%H:%M").to_string())
}

fn took(ms: i64) -> String {
    let s = (ms.max(0) as f64 / 1000.).round() as i64;
    if s < 60 { format!("{s}s") } else if s < 3600 { format!("{}m {}s", s / 60, s % 60) } else { format!("{}h {}m", s / 3600, s % 3600 / 60) }
}

/// Harness's wording for a step, done or under way.
fn step_label(kind: &str, done: bool) -> &'static str {
    match (kind, done, zh()) {
        ("read", true, true) => "已读取文件",
        ("read", false, true) => "正在读取文件",
        ("readImage", true, true) => "已读取图片",
        ("readImage", false, true) => "正在读取图片",
        ("write", true, true) => "已写入文件",
        ("write", false, true) => "正在写入文件",
        ("edit", true, true) => "修改了文件",
        ("edit", false, true) => "正在编辑文件",
        ("search", true, true) => "已搜索代码",
        ("search", false, true) => "正在搜索代码",
        ("commands", true, true) => "执行了命令",
        ("commands", false, true) => "正在运行命令",
        ("webSearch", true, true) => "已搜索网页",
        ("webSearch", false, true) => "正在搜索网页",
        ("webFetch", true, true) => "已访问网页",
        ("webFetch", false, true) => "正在访问网页",
        ("subagents", true, true) => "已协调子智能体",
        ("subagents", false, true) => "正在协调子智能体",
        ("plan", true, true) => "更新了计划",
        ("plan", false, true) => "正在更新计划",
        ("questions", true, true) => "向用户提出了问题",
        ("questions", false, true) => "等待你的操作",
        (_, true, true) => "已调用工具",
        (_, false, true) => "正在调用工具",
        ("read", true, false) => "Read files",
        ("read", false, false) => "Reading files",
        ("write", true, false) => "Wrote files",
        ("edit", true, false) => "Edited files",
        ("search", true, false) => "Searched code",
        ("commands", true, false) => "Ran commands",
        ("commands", false, false) => "Running commands",
        ("webFetch", true, false) => "Visited pages",
        ("subagents", true, false) => "Coordinated subagents",
        ("plan", true, false) => "Updated the plan",
        ("questions", true, false) => "Asked you",
        (_, true, false) => "Called tools",
        (_, false, false) => "Working",
    }
}

/// Reasoning effort choices: the value Harness takes, and its label.
const EFFORTS: [(&str, &str, &str); 5] = [
    ("", "默认", "Default"),
    ("low", "低", "Low"),
    ("medium", "中", "Medium"),
    ("high", "高", "High"),
    ("xhigh", "超高", "Extra high"),
];

fn effort_label(effort: &str) -> &'static str {
    EFFORTS.iter().find(|(v, ..)| *v == effort).map_or(EFFORTS[0].1, |(_, z, e)| if zh() { z } else { e })
}

fn zh_or(zh_text: &'static str, en: &'static str) -> &'static str {
    if zh() { zh_text } else { en }
}

/// A tool call's one line: its file, command or query.
fn step_detail(name: &str, arguments: &str) -> String {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let pick = ["file_path", "path", "command", "pattern", "query", "url", "description", "prompt"].iter().find_map(|k| args.get(*k).and_then(Value::as_str));
    let text = pick.unwrap_or(name).lines().next().unwrap_or("").trim().to_string();
    if (text.contains('\\') || text.starts_with('/')) && !text.contains(' ') {
        return text.rsplit(['\\', '/']).find(|p| !p.is_empty()).unwrap_or(&text).to_string();
    }
    text
}

fn preset_label(preset: &str) -> &'static str {
    match preset {
        "danger-full-access" => zh_or("完全权限", "Full access"),
        "read-only" => zh_or("仅可查看", "Read only"),
        _ => zh_or("工作区内修改", "Workspace write"),
    }
}

impl CrewApp {
    fn chat_index(&self, key: u64) -> Option<usize> {
        self.harness_chats.iter().position(|c| c.key == key)
    }

    pub(super) fn harness_chat_key(&self, id: &str) -> Option<u64> {
        self.harness_chats.iter().find(|c| c.id == id).map(|c| c.key)
    }

    pub(super) fn is_harness_key(&self, key: u64) -> bool {
        self.chat_index(key).is_some()
    }

    pub(super) fn close_harness_chat(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let chat = self.harness_chats.remove(i);
        self.forget_session_tray(key);
        if let Some(rt) = chat.runtime {
            rt.kill();
        }
        self.layout.forget(key);
        cx.notify();
    }

    pub(super) fn set_harness_title(&mut self, id: &str, title: &str) {
        for s in self.harness_sessions.iter_mut().filter(|s| s.id == id) {
            s.title = title.to_string();
        }
        for c in self.harness_chats.iter_mut().filter(|c| c.id == id) {
            c.chat.title = title.to_string();
        }
    }

    pub(super) fn active_harness_session(&self) -> Option<(String, PathBuf)> {
        let key = self.layout.focused_session()?;
        let c = self.harness_chats.iter().find(|c| c.key == key)?;
        Some((c.id.clone(), c.cwd.clone()))
    }

    pub(super) fn active_harness_header(&self) -> Option<(u64, String, String)> {
        let key = self.layout.focused_session()?;
        let c = self.harness_chats.iter().find(|c| c.key == key)?;
        let title = if c.chat.title.is_empty() { t("New session").to_string() } else { c.chat.title.clone() };
        let path = c.cwd.file_name().map_or_else(|| c.cwd.to_string_lossy().to_string(), |n| n.to_string_lossy().to_string());
        Some((c.key, title, path))
    }

    pub(super) fn harness_title(&self, key: u64) -> Option<String> {
        let c = self.harness_chats.iter().find(|c| c.key == key)?;
        Some(if c.chat.title.is_empty() { t("New session").to_string() } else { c.chat.title.clone() })
    }

    /// How a custom model session's card shows: (shown in the focused pane, working).
    pub(super) fn harness_card_state(&self, id: &str) -> (bool, bool) {
        let chat = self.harness_chats.iter().find(|c| c.id == id);
        let active = chat.is_some_and(|c| self.layout.focused_session() == Some(c.key));
        (active, chat.is_some_and(|c| c.running))
    }

    /// The model a custom model (Crew provider) runs: the default set in its settings.
    fn provider_model(&self, provider: &str) -> Option<String> {
        let p = self.providers.iter().find(|p| p.id == provider)?;
        Some(if p.default_model.is_empty() { p.models.first().map(|m| m.id.clone()).unwrap_or_default() } else { p.default_model.clone() })
    }

    /// The custom model a new session starts on: the one used last, else the first one.
    fn default_route(&self) -> Option<(String, String)> {
        let routes = harness::routes(&self.paths);
        let last = self.config.str("harnessProvider").to_string();
        let (provider, _, models) = routes.iter().find(|(p, ..)| *p == last).or_else(|| routes.first())?;
        // The model picked last for it, else its default.
        let last_model = self.config.str("harnessModel").to_string();
        let model = if *provider == last && models.iter().any(|(m, _)| *m == last_model) { last_model } else { self.provider_model(provider)? };
        Some((provider.clone(), model))
    }

    /// Open sessions not yet in Harness's list (nothing said yet) get their cards too.
    pub(super) fn sync_harness_cards(&mut self) {
        let mut list = self.harness_sessions.clone();
        for c in &self.harness_chats {
            if let Some(s) = list.iter_mut().find(|s| s.id == c.id) {
                s.running = c.running;
                if !c.provider.is_empty() {
                    s.provider = Some(c.provider.clone());
                }
                continue;
            }
            list.push(harness::HarnessSession {
                id: c.id.clone(),
                title: if c.chat.title.is_empty() { t("New session").to_string() } else { c.chat.title.clone() },
                cwd: c.cwd.to_string_lossy().to_string(),
                running: c.running,
                updated_at: c.created,
                provider: Some(c.provider.clone()).filter(|p| !p.is_empty()),
            });
        }
        harness::merge_into(&mut self.projects, &list);
    }

    fn new_chat(&mut self, id: String, cwd: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> u64 {
        let key = self.next_key;
        self.next_key += 1;
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(zh_or("发消息或创建任务, / 调用指令, @ 文件或对话", "Send a message or create a task, / for commands, @ for files or conversations"))
                .auto_grow(1, 10)
                .submit_on_enter(true)
        });
        let events = cx.subscribe_in(&input, window, move |app, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { shift: false, .. } => app.harness_send(key, window, cx),
            InputEvent::Change => {
                app.update_harness_suggest(key, cx);
                cx.notify();
            }
            _ => {}
        });
        let (provider, model) = saved_route(&self.paths, &id).or_else(|| self.default_route()).unwrap_or_default();
        let (tx, rx) = channel();
        self.harness_chats.push(HarnessChat {
            key,
            id,
            cwd,
            created: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0., |d| d.as_millis() as f64),
            chat: Chat::default(),
            events: Vec::new(),
            runtime: None,
            starting: false,
            loading: false,
            tx,
            rx,
            running: false,
            busy_since: None,
            active_subagents: HashSet::new(),
            provider,
            model,
            error: None,
            approvals: Vec::new(),
            questions: Vec::new(),
            input,
            images: Vec::new(),
            suggest: None,
            tab: Tab::Chat,
            open_turns: HashSet::new(),
            open_steps: HashSet::new(),
            scroll: ScrollHandle::new(),
            sent: Vec::new(),
            queued: Vec::new(),
            effort: self.config.str("harnessEffort").to_string(),
            open_usage: HashSet::new(),
            open_files: HashSet::new(),
            dismissed_cards: HashSet::new(),
            todos_open: true,
            _input_events: events,
        });
        if self.harness_pump.is_none() {
            self.harness_pump = Some(cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(120)).await;
                    if this.update(cx, |app, cx| app.harness_pump(cx)).is_err() {
                        break;
                    }
                }
            }));
        }
        key
    }

    fn show_chat(&mut self, key: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.show(key, window, cx);
        if let Some(i) = self.chat_index(key) {
            let input = self.harness_chats[i].input.clone();
            input.update(cx, |s, cx| s.focus(window, cx));
            self.current_project = Some(self.harness_chats[i].cwd.clone());
        }
    }

    /// Opens a custom model session from the sidebar, with its history.
    pub(super) fn open_harness_session(&mut self, id: &str, cwd: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(key) = self.harness_chat_key(id) {
            return self.show_chat(key, window, cx);
        }
        let key = self.new_chat(id.to_string(), cwd, window, cx);
        self.load_harness_history(key, cx);
        self.show_chat(key, window, cx);
    }

    /// Starts a new custom model session in a folder.
    pub(super) fn new_harness_session(&mut self, folder: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if !harness::installed(&self.paths) {
            return self.offer_harness_install(window, cx);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let key = self.new_chat(id.clone(), folder, window, cx);
        if let Some(i) = self.chat_index(key) {
            let (provider, model) = (self.harness_chats[i].provider.clone(), self.harness_chats[i].model.clone());
            if !provider.is_empty() {
                save_route(&self.paths, &id, &provider, &model);
            }
        }
        self.sync_harness_cards();
        self.show_chat(key, window, cx);
    }

    fn load_harness_history(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        self.harness_chats[i].loading = true;
        let (paths, id) = (self.paths.clone(), self.harness_chats[i].id.clone());
        let work = cx.background_spawn(async move { harness::log_file(&paths, &id).map(|f| harness::read_events(&f)).unwrap_or_default() });
        cx.spawn(async move |this, cx| {
            let events = work.await;
            let _ = this.update(cx, |app, cx| {
                let Some(i) = app.chat_index(key) else { return };
                let c = &mut app.harness_chats[i];
                c.loading = false;
                // Live events may have arrived meanwhile: history goes first.
                let live = std::mem::take(&mut c.events);
                let last = events.last().and_then(|e| e.get("seq")).and_then(Value::as_i64).unwrap_or(-1);
                c.events = events;
                c.events.extend(live.into_iter().filter(|e| e.get("seq").and_then(Value::as_i64).unwrap_or(i64::MAX) > last));
                c.chat = hc::build(&c.events);
                c.scroll.scroll_to_bottom();
                cx.notify();
            });
        })
        .detach();
    }

    /// Starts the session's runtime, resuming the session if it has history; queued calls follow.
    fn ensure_runtime(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let c = &mut self.harness_chats[i];
        if c.runtime.is_some() || c.starting {
            return;
        }
        if c.provider.is_empty() || c.model.is_empty() {
            c.error = Some(zh_or("请先选择模型。", "Choose a model first.").to_string());
            return;
        }
        c.starting = true;
        c.error = None;
        let (paths, cwd, provider, model, id, tx, effort) = (self.paths.clone(), c.cwd.clone(), c.provider.clone(), c.model.clone(), c.id.clone(), c.tx.clone(), c.effort.clone());
        let resume = !c.events.is_empty();
        let work = cx.background_spawn(async move {
            let runtime = Runtime::start(&paths, Launch { cwd: &cwd, provider: &provider, model: &model, effort: Some(effort.as_str()).filter(|e| !e.is_empty()) }, tx)?;
            if resume || harness::log_file(&paths, &id).is_some() {
                runtime.call("session/resume", json!({ "sessionId": id }), Duration::from_secs(120))?;
            }
            Ok::<_, String>(runtime)
        });
        cx.spawn(async move |this, cx| {
            let started = work.await;
            let _ = this.update(cx, |app, cx| {
                let Some(i) = app.chat_index(key) else { return };
                let c = &mut app.harness_chats[i];
                c.starting = false;
                match started {
                    Ok(runtime) => {
                        c.runtime = Some(runtime);
                        let queued = std::mem::take(&mut c.queued);
                        for (method, params) in queued {
                            app.harness_call(key, method, params, cx);
                        }
                    }
                    Err(why) => {
                        c.error = Some(why);
                        c.sent.clear();
                        c.queued.clear();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Calls the runtime away from the window's thread, starting it first if need be.
    fn harness_call(&mut self, key: u64, method: String, params: Value, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let Some(runtime) = self.harness_chats[i].runtime.clone() else {
            self.harness_chats[i].queued.push((method, params));
            return self.ensure_runtime(key, cx);
        };
        let work = cx.background_spawn(async move { runtime.call(&method, params, Duration::from_secs(600)) });
        cx.spawn(async move |this, cx| {
            let res = work.await;
            let _ = this.update(cx, |app, cx| {
                if let Some(i) = app.chat_index(key) {
                    match res {
                        Ok(v) => {
                            // Native slash commands return kind="command" without emitting a user/message event.
                            if v.get("kind").and_then(Value::as_str) == Some("command") {
                                if !app.harness_chats[i].sent.is_empty() {
                                    app.harness_chats[i].sent.remove(0);
                                }
                            }
                        }
                        Err(why) => {
                            app.harness_chats[i].error = Some(why);
                            app.harness_chats[i].sent.clear();
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn harness_send(&mut self, key: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let c = &mut self.harness_chats[i];
        let text = c.input.read(cx).value().trim().to_string();
        let images = std::mem::take(&mut c.images);
        if text.is_empty() && images.is_empty() {
            return;
        }
        c.suggest = None;
        c.input.update(cx, |s, cx| s.set_value("", window, cx));
        let mut blocks = Vec::new();
        for path in &images {
            let Ok(bytes) = std::fs::read(path) else { continue };
            let mime = match path.extension().and_then(|e| e.to_str()).map(str::to_lowercase).as_deref() {
                Some("jpg" | "jpeg") => "image/jpeg",
                Some("gif") => "image/gif",
                Some("webp") => "image/webp",
                _ => "image/png",
            };
            blocks.push(json!({ "type": "image", "data": base64::engine::general_purpose::STANDARD.encode(bytes), "mimeType": mime }));
        }
        if !text.is_empty() {
            blocks.push(json!({ "type": "text", "text": text }));
        }
        c.sent.push((text, images.len()));
        c.error = None;
        c.scroll.scroll_to_bottom();
        let mut params = json!({ "sessionId": c.id, "contentBlocks": blocks });
        // Only a real zone: Harness refuses anything else, and samples its own when there's none.
        if let Some(zone) = iana_zone() {
            params["timeZone"] = json!(zone);
        }
        self.harness_call(key, "session/query".into(), params, cx);
        cx.notify();
    }

    /// Stops the turn: the runtime goes; Harness repairs the turn when the session is next used.
    fn harness_stop(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let c = &mut self.harness_chats[i];
        if let Some(r) = c.runtime.take() {
            r.kill();
        }
        c.running = false;
        c.busy_since = None;
        c.approvals.clear();
        c.questions.clear();
        self.sync_session_activity(key, false);
        cx.notify();
    }

    fn toggle_plan_mode(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let id = self.harness_chats[i].id.clone();
        let next = !self.harness_chats[i].chat.plan_mode;
        self.harness_chats[i].chat.plan_mode = next;
        let cmd = if next { "/plan" } else { "/plan off" };
        let params = json!({ "sessionId": id, "contentBlocks": [{ "type": "text", "text": cmd }] });
        self.harness_call(key, "session/query".into(), params, cx);
        cx.notify();
    }

    fn clear_harness_goal(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let id = self.harness_chats[i].id.clone();
        self.harness_chats[i].chat.goal = None;
        let params = json!({ "sessionId": id, "contentBlocks": [{ "type": "text", "text": "/goal clear" }] });
        self.harness_call(key, "session/query".into(), params, cx);
        cx.notify();
    }

    fn set_preset(&mut self, key: u64, preset: &str, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let id = self.harness_chats[i].id.clone();
        self.harness_chats[i].chat.preset = preset.to_string();
        let params = json!({ "sessionId": id, "contentBlocks": [{ "type": "text", "text": format!("/permission {preset}") }] });
        self.harness_call(key, "session/query".into(), params, cx);
        cx.notify();
    }

    /// The reasoning effort for the session's model; it's the runtime's, so the next message starts one.
    fn set_effort(&mut self, key: u64, effort: &str, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let c = &mut self.harness_chats[i];
        if c.effort == effort {
            return;
        }
        c.effort = effort.to_string();
        if !c.running {
            if let Some(r) = c.runtime.take() {
                r.shutdown();
            }
        }
        self.save_setting("harnessEffort", json!(effort));
        cx.notify();
    }

    /// Scrolls the chat to a turn (Harness's turn navigation).
    fn jump_to_turn(&mut self, key: u64, at: usize, cx: &mut Context<Self>) {
        if let Some(i) = self.chat_index(key) {
            self.harness_chats[i].scroll.scroll_to_item(at);
            cx.notify();
        }
    }

    /// Takes up an action card the agent offered: it hears so in the next message.
    fn accept_card(&mut self, key: u64, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let Some(card) = self.harness_chats[i].chat.turns.get(at).and_then(|t| t.card.clone()) else { return };
        self.harness_chats[i].dismissed_cards.insert(at);
        let text = if zh() { format!("好的，请执行：{}", card.title) } else { format!("Yes, go ahead: {}", card.title) };
        let input = self.harness_chats[i].input.clone();
        input.update(cx, |s, cx| s.set_value(text, window, cx));
        self.harness_send(key, window, cx);
    }

    /// Opens a file a turn changed in Crew's file view.
    fn open_changed_file(&mut self, key: u64, path: &str, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let cwd = self.harness_chats[i].cwd.clone();
        let full = if Path::new(path).is_absolute() { PathBuf::from(path) } else { cwd.join(path) };
        let (root, rel) = match full.strip_prefix(&cwd) {
            Ok(rel) => (cwd.clone(), rel.to_string_lossy().replace('\\', "/")),
            Err(_) => (full.parent().map(Path::to_path_buf).unwrap_or_default(), full.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()),
        };
        self.show_file(root, rel, None, cx);
    }

    fn set_route(&mut self, key: u64, provider: String, model: String, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let c = &mut self.harness_chats[i];
        if c.provider == provider && c.model == model {
            return;
        }
        save_route(&self.paths, &c.id, &provider, &model);
        c.provider = provider.clone();
        c.model = model.clone();
        // The model is the runtime's: the next message starts one on the new model.
        if !c.running {
            if let Some(r) = c.runtime.take() {
                r.shutdown();
            }
        }
        self.save_setting("harnessProvider", json!(provider));
        self.save_setting("harnessModel", json!(model));
        self.sync_harness_cards();
        cx.notify();
    }

    /// Asks the session's custom API (else every custom API) for its models, and keeps them.
    fn refresh_harness_models(&mut self, key: u64, cx: &mut Context<Self>) {
        if self.harness_refreshing {
            return;
        }
        let current = self.chat_index(key).map(|i| self.harness_chats[i].provider.clone()).unwrap_or_default();
        let ids: Vec<String> = harness::routes(&self.paths).into_iter().map(|(p, ..)| p).filter(|p| current.is_empty() || *p == current).collect();
        if ids.is_empty() {
            return;
        }
        self.harness_refreshing = true;
        self.notice = Some(zh_or("正在刷新模型列表…", "Refreshing the model list…").into());
        cx.notify();
        let paths = self.paths.clone();
        let work = cx.background_spawn(async move {
            ids.iter().map(|id| crew_core::providers::refresh_models(&paths, id).map(|m| m.len())).collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let results = work.await;
            let _ = this.update(cx, |app, cx| {
                app.harness_refreshing = false;
                app.providers = crew_core::providers::list(&app.paths);
                let found: usize = results.iter().filter_map(|r| r.as_ref().ok()).sum();
                let failed = results.iter().find_map(|r| r.as_ref().err().cloned());
                app.notice = Some(match failed {
                    Some(why) if found == 0 => format!("{} {why}", zh_or("无法刷新模型列表：", "Couldn't refresh the models:")).into(),
                    _ => if zh() { format!("已刷新：{found} 个模型") } else { format!("Refreshed: {found} models") }.into(),
                });
                // A model the API no longer lists: the session moves to the provider's default.
                if let Some(i) = app.chat_index(key) {
                    let (provider, model) = (app.harness_chats[i].provider.clone(), app.harness_chats[i].model.clone());
                    let still = app.providers.iter().any(|p| p.id == provider && p.models.iter().any(|m| m.id == model));
                    if !still {
                        if let Some(default) = app.provider_model(&provider) {
                            app.set_route(key, provider, default, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn harness_pump(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        let mut sessions_changed = false;
        let mut tray_updates: Vec<(u64, bool)> = Vec::new();
        for c in self.harness_chats.iter_mut() {
            let incoming: Vec<Incoming> = c.rx.try_iter().collect();
            if c.running {
                changed = true; // the clock
            }
            for m in incoming {
                changed = true;
                match m {
                    Incoming::Notification { method, params } => {
                        match method.as_str() {
                            "subagent.started" => {
                                if params.get("parentSessionId").and_then(Value::as_str) == Some(c.id.as_str()) {
                                    if let Some(child) = params.get("childSessionId").and_then(Value::as_str) {
                                        c.active_subagents.insert(child.to_string());
                                    }
                                }
                                continue;
                            }
                            "subagent.finished" => {
                                if params.get("parentSessionId").and_then(Value::as_str) == Some(c.id.as_str()) {
                                    if let Some(child) = params.get("childSessionId").and_then(Value::as_str) {
                                        c.active_subagents.remove(child);
                                    }
                                    let said: String = params
                                        .get("lastAssistantMessage")
                                        .and_then(Value::as_array)
                                        .into_iter()
                                        .flatten()
                                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join(" ");
                                    let who = params.get("agentId").and_then(Value::as_str).unwrap_or("subagent");
                                    let ok = params.get("status").and_then(Value::as_str) == Some("ok");
                                    let head = if zh() { format!("子智能体 {who} {}", if ok { "已完成" } else { "失败" }) } else { format!("Subagent {who} {}", if ok { "finished" } else { "failed" }) };
                                    let preview: String = said.chars().take(160).collect();
                                    let text = if preview.is_empty() { head } else { format!("{head}：{preview}") };
                                    if let Some(turn) = c.chat.turns.last_mut() {
                                        turn.steps.push(Step::Notice { text, error: !ok });
                                    }
                                }
                                continue;
                            }
                            "user-question.cancelled" => {
                                if params.get("sessionId").and_then(Value::as_str) == Some(c.id.as_str()) {
                                    if let Some(req_id) = params.get("requestId").and_then(Value::as_str) {
                                        c.questions.retain(|q| q.request_id != req_id);
                                    }
                                }
                                continue;
                            }
                            _ => {}
                        }
                        if params.get("sessionId").and_then(Value::as_str) != Some(c.id.as_str()) {
                            continue;
                        }
                        match method.as_str() {
                            "session.event" => {
                                let Some(event) = params.get("event").cloned() else { continue };
                                let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
                                let from_user = ev_type == "user/message" && event.pointer("/data/source/kind").and_then(Value::as_str) == Some("user");
                                if (from_user || ev_type == "command/run" || ev_type == "command/done") && !c.sent.is_empty() {
                                    c.sent.remove(0);
                                }
                                if ev_type == "session/title" {
                                    sessions_changed = true;
                                }
                                hc::apply(&mut c.chat, &event);
                                c.events.push(event);
                                c.scroll.scroll_to_bottom();
                            }
                            "session.status" => {
                                let running = params.get("status").and_then(Value::as_str) == Some("running");
                                c.running = running;
                                c.busy_since = c.running.then(Instant::now);
                                if !c.running {
                                    c.active_subagents.clear();
                                }
                                tray_updates.push((c.key, running));
                                sessions_changed = true;
                            }
                            _ => {}
                        }
                    }
                    Incoming::Request { id, method, params } => match method.as_str() {
                        "approval/request" => c.approvals.push(Approval {
                            id,
                            tool: params.get("toolName").and_then(Value::as_str).unwrap_or("").to_string(),
                            reason: params.get("reason").and_then(Value::as_str).unwrap_or("").to_string(),
                        }),
                        "user-question/ask" => c.questions.push(Question {
                            id,
                            request_id: params.get("requestId").and_then(Value::as_str).unwrap_or("").to_string(),
                            questions: params.get("questions").and_then(Value::as_array).cloned().unwrap_or_default(),
                            chosen: HashMap::new(),
                        }),
                        _ => {
                            if let Some(r) = &c.runtime {
                                r.respond(&id, json!({}));
                            }
                        }
                    },
                    Incoming::Exited(why) => {
                        let expected = c.runtime.is_none();
                        c.runtime = None;
                        c.running = false;
                        c.busy_since = None;
                        c.approvals.clear();
                        tray_updates.push((c.key, false));
                        if !expected && !why.is_empty() {
                            c.error = Some(why);
                        }
                    }
                }
            }
        }
        for (k, r) in tray_updates {
            self.sync_session_activity(k, r);
        }
        if sessions_changed {
            self.refresh_harness_sessions(cx);
        }
        if changed {
            cx.notify();
        }
    }

    /// Reads the sessions again for the sidebar.
    pub(super) fn refresh_harness_sessions(&mut self, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        let work = cx.background_spawn(async move { harness::scan_sessions(&paths) });
        cx.spawn(async move |this, cx| {
            let list = work.await;
            let _ = this.update(cx, |app, cx| {
                if list != app.harness_sessions {
                    app.harness_sessions = list;
                    app.sync_harness_cards();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn answer_approval(&mut self, key: u64, at: usize, allow: bool, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let c = &mut self.harness_chats[i];
        if at >= c.approvals.len() {
            return;
        }
        let a = c.approvals.remove(at);
        if let Some(r) = &c.runtime {
            r.respond(&a.id, json!({ "outcome": if allow { "allowed-once" } else { "rejected" } }));
        }
        cx.notify();
    }

    fn answer_question(&mut self, key: u64, at: usize, skip: bool, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let c = &mut self.harness_chats[i];
        if at >= c.questions.len() {
            return;
        }
        let q = c.questions.remove(at);
        let result = if skip {
            json!({ "cancelled": true })
        } else {
            let answers: Vec<Value> = q
                .questions
                .iter()
                .map(|item| {
                    let id = item.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    json!({ "id": id, "selected": q.chosen.get(&id).cloned().unwrap_or_default() })
                })
                .collect();
            json!({ "answers": answers })
        };
        if let Some(r) = &c.runtime {
            r.respond(&q.id, result);
        }
        cx.notify();
    }

    fn pick_harness_images(&mut self, key: u64, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: None });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let _ = this.update(cx, |app, cx| {
                if let Some(i) = app.chat_index(key) {
                    app.harness_chats[i].images.extend(paths.into_iter().filter(|p| attachments::is_image_path(p)));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn paste_harness_images(&mut self, key: u64, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(i) = self.chat_index(key) else { return false };
        let Some((mut paths, text)) = self.read_clipboard_attachments(cx) else { return false };
        paths.retain(|path| attachments::is_image_path(path));
        if paths.is_empty() {
            return false;
        }
        let chat = &mut self.harness_chats[i];
        for path in paths {
            if !chat.images.contains(&path) {
                chat.images.push(path);
            }
        }
        if let Some(text) = text {
            chat.input.update(cx, |input, cx| input.insert(text, window, cx));
        }
        cx.notify();
        true
    }

    fn drop_harness_images(&mut self, key: u64, dropped: &ExternalPaths, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let chat = &mut self.harness_chats[i];
        let mut added = false;
        for path in dropped.paths() {
            if attachments::is_image_path(path) && !chat.images.contains(path) {
                chat.images.push(path.clone());
                added = true;
            }
        }
        if added {
            cx.notify();
        }
    }

    fn update_harness_suggest(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let (value, range) = {
            let input = self.harness_chats[i].input.read(cx);
            (input.value().to_string(), input.selected_range())
        };
        if !range.is_empty() {
            self.harness_chats[i].suggest = None;
            return;
        }
        let caret = range.end;
        let Some(trigger) = composer::trigger_at(&value, caret) else {
            self.harness_chats[i].suggest = None;
            return;
        };
        if trigger.kind == TriggerKind::Skill {
            self.harness_chats[i].suggest = None;
            return;
        }
        let query = trigger.query.to_lowercase();
        let (items, loading) = match trigger.kind {
            TriggerKind::Command => {
                let all: Vec<HarnessSuggestItem> = HARNESS_COMMANDS
                    .iter()
                    .map(|(name, hint, en, zh_desc)| HarnessSuggestItem {
                        icon: SuggestIcon::Command,
                        label: if hint.is_empty() { format!("/{name}") } else { format!("/{name} {hint}") },
                        description: if zh() { (*zh_desc).to_string() } else { (*en).to_string() },
                        insert: if hint.is_empty() { format!("/{name}") } else { format!("/{name} ") },
                        name: (*name).to_string(),
                        rel: String::new(),
                    })
                    .collect();
                (rank_harness_suggest(all, &query, 20), false)
            }
            TriggerKind::Path => {
                let cwd = self.harness_chats[i].cwd.clone();
                let current_id = self.harness_chats[i].id.clone();
                let convs: Vec<HarnessSuggestItem> = self
                    .harness_sessions
                    .iter()
                    .filter(|s| s.id != current_id && !s.title.is_empty() && same_folder(Path::new(&s.cwd), &cwd))
                    .take(20)
                    .map(|s| HarnessSuggestItem {
                        icon: SuggestIcon::Conversation,
                        label: s.title.clone(),
                        description: zh_or("历史对话", "Conversation").to_string(),
                        insert: format!("@[{}] ", s.title),
                        name: s.title.clone(),
                        rel: String::new(),
                    })
                    .collect();
                let convs = rank_harness_suggest(convs, &query, 6);
                let raw_query = trigger.query.clone();
                let seq = HARNESS_FILE_SEARCH.fetch_add(1, Ordering::SeqCst) + 1;
                let work = cx.background_spawn(async move { harness_file_rows(&cwd, &raw_query) });
                let shown = convs.clone();
                cx.spawn(async move |this, cx| {
                    let found = work.await;
                    if HARNESS_FILE_SEARCH.load(Ordering::SeqCst) != seq {
                        return;
                    }
                    let _ = this.update(cx, |app, cx| {
                        if let Some(i) = app.chat_index(key) {
                            if let Some(s) = app.harness_chats[i].suggest.as_mut().filter(|s| s.kind == TriggerKind::Path) {
                                s.items = found.into_iter().chain(shown).collect();
                                s.loading = false;
                                s.index = s.index.min(s.items.len().saturating_sub(1));
                                cx.notify();
                            }
                        }
                    });
                })
                .detach();
                (convs, true)
            }
            TriggerKind::Skill => return,
        };
        let same = self.harness_chats[i].suggest.as_ref().filter(|s| s.kind == trigger.kind && s.start == trigger.start);
        let index = same.map_or(0, |s| s.index.min(items.len().saturating_sub(1)));
        let scroll = same.map_or_else(ScrollHandle::new, |s| s.scroll.clone());
        self.harness_chats[i].suggest = Some(HarnessSuggest {
            kind: trigger.kind,
            start: trigger.start,
            caret,
            items,
            index,
            loading,
            scroll,
        });
    }

    fn pick_harness_suggest(&mut self, key: u64, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.chat_index(key) else { return };
        let Some(s) = self.harness_chats[i].suggest.take() else { return };
        let Some(it) = s.items.get(idx) else { return };
        let input = self.harness_chats[i].input.clone();
        let value = input.read(cx).value().to_string();
        let before = format!("{}{}", &value[..s.start.min(value.len())], it.insert);
        let rest = value.get(s.caret..).unwrap_or("");
        let rest = rest.trim_start_matches(|c: char| !c.is_whitespace());
        let rest = rest.strip_prefix(' ').unwrap_or(rest);
        let caret = before.len();
        let text = format!("{before}{rest}");
        input.update(cx, |c, cx| {
            c.set_value(text, window, cx);
            c.set_selected_range(caret..caret, cx);
            c.focus(window, cx);
        });
        cx.notify();
    }

    fn harness_suggest_key(&mut self, key: u64, action: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(i) = self.chat_index(key) else { return false };
        let Some(s) = self.harness_chats[i].suggest.as_mut() else { return false };
        let n = s.items.len();
        match action {
            "up" | "down" if n > 0 => {
                s.index = if action == "down" { (s.index + 1) % n } else { (s.index + n - 1) % n };
                s.scroll.scroll_to_item(s.index);
            }
            "enter" | "tab" if n > 0 => {
                let idx = s.index;
                self.pick_harness_suggest(key, idx, window, cx);
            }
            "escape" => self.harness_chats[i].suggest = None,
            _ => return false,
        }
        cx.notify();
        true
    }

    fn render_harness_suggest(&self, c: &HarnessChat, cx: &mut Context<Self>) -> Option<AnyElement> {
        let colors = self.colors;
        let s = c.suggest.as_ref()?;
        let key = c.key;
        let head = match s.kind {
            TriggerKind::Command => zh_or("指令", "Commands"),
            _ => zh_or("文件与对话", "Files and conversations"),
        };
        let empty = match (s.kind, s.loading) {
            (TriggerKind::Path, true) => zh_or("正在搜索文件…", "Searching files…"),
            (TriggerKind::Path, false) => zh_or("没有匹配的文件或对话。", "No matching files or conversations."),
            _ => zh_or("没有匹配的指令。", "No matching command."),
        };
        let rows: Vec<AnyElement> = s
            .items
            .iter()
            .enumerate()
            .map(|(idx, it)| {
                let icon: AnyElement = match it.icon {
                    SuggestIcon::Command => div().flex_none().text_color(colors.accent).child(Icon::new(IconName::Bot).size(px(13.))).into_any_element(),
                    SuggestIcon::File => div().flex_none().text_color(colors.muted).child(Icon::new(IconName::File).size(px(14.))).into_any_element(),
                    SuggestIcon::Folder => div().flex_none().text_color(colors.muted).child(Icon::empty().path(assets::FOLDER).size(px(14.))).into_any_element(),
                    SuggestIcon::Conversation => div().flex_none().text_color(colors.muted).child(Icon::new(IconName::Inbox).size(px(13.))).into_any_element(),
                };
                div()
                    .id(("hc-suggest-row", key as usize * 100 + idx))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_h(px(28.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .text_size(px(13.))
                    .when(idx == s.index, |d| d.bg(colors.hover))
                    .on_mouse_move(cx.listener(move |app, _, _, cx| {
                        if let Some(ci) = app.chat_index(key) {
                            if let Some(sg) = app.harness_chats[ci].suggest.as_mut().filter(|sg| sg.index != idx) {
                                sg.index = idx;
                                cx.notify();
                            }
                        }
                    }))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |app, _, window, cx| {
                        cx.stop_propagation();
                        app.pick_harness_suggest(key, idx, window, cx);
                    }))
                    .child(icon)
                    .child(div().flex_none().max_w(relative(0.5)).truncate().font_weight(gpui::FontWeight::SEMIBOLD).text_color(colors.text).child(it.label.clone()))
                    .child(div().flex_1().min_w(px(0.)).truncate().text_size(px(12.)).text_color(colors.muted).child(it.description.clone()))
                    .into_any_element()
            })
            .collect();
        Some(
            deferred(
                div()
                    .id(("hc-suggest", key as usize))
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_full()
                    .mb(px(6.))
                    .occlude()
                    .flex()
                    .flex_col()
                    .rounded(px(12.))
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.card)
                    .shadow_md()
                    .child(div().px(px(14.)).pt(px(8.)).pb(px(4.)).text_size(px(12.)).text_color(colors.muted).child(head))
                    .child(
                        div()
                            .id(("hc-suggest-list", key as usize))
                            .flex()
                            .flex_col()
                            .max_h(px(280.))
                            .overflow_y_scroll()
                            .track_scroll(&s.scroll)
                            .px(px(6.))
                            .pb(px(6.))
                            .when(rows.is_empty(), |d| d.child(div().px(px(8.)).py(px(6.)).text_size(px(13.)).text_color(colors.muted).child(empty)))
                            .children(rows),
                    ),
            )
            .into_any_element(),
        )
    }

    /// Harness isn't there yet: say so, and offer to install it into Crew's own folder.
    fn offer_harness_install(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.harness_installing {
            return;
        }
        self.harness_installing = true;
        self.notice = Some(t("Installing DeepSeek Harness into Crew's own folder (not globally)…").into());
        cx.notify();
        let paths = self.paths.clone();
        let work = cx.background_spawn(async move {
            let dir = harness::prepare_install(&paths).map_err(|e| e.to_string())?;
            let (_, args) = harness::install_command(&paths);
            let mut cmd = std::process::Command::new("cmd");
            cmd.args(["/C", "npm"]).args(&args).current_dir(&dir).stdin(std::process::Stdio::null());
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            let out = cmd.output().map_err(|e| format!("npm: {e}"))?;
            if out.status.success() && harness::installed(&paths) {
                Ok(())
            } else {
                let err = String::from_utf8_lossy(&out.stderr);
                Err(err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("npm failed").to_string())
            }
        });
        cx.spawn(async move |this, cx| {
            let done = work.await;
            let _ = this.update(cx, |app, cx| {
                app.harness_installing = false;
                app.notice = Some(match done {
                    Ok(()) => t("DeepSeek Harness is installed: start a custom model session again.").into(),
                    Err(why) => format!("{} {why}", t("Couldn't install DeepSeek Harness (it needs Node.js 24.9 or later):")).into(),
                });
                cx.notify();
            });
        })
        .detach();
    }

    // ---------- drawing ----------

    pub(super) fn render_harness_chat(&self, key: u64, cx: &mut Context<Self>) -> AnyElement {
        let Some(c) = self.harness_chats.iter().find(|c| c.key == key) else { return div().into_any_element() };
        let colors = self.colors;
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(colors.main_bg)
            .child(self.render_chat_header(c, cx))
            .child(match c.tab {
                Tab::Chat => self.render_chat_body(c, cx),
                Tab::Trajectory => self.render_trajectory(c),
            })
            .when(c.tab == Tab::Chat, |d| {
                d.children(self.todo_card(c, cx).map(|card| div().flex_none().w_full().max_w(px(900.)).mx_auto().px(px(24.)).pb(px(6.)).child(card)))
                    .child(self.render_chat_composer(c, cx))
            })
            .into_any_element()
    }

    fn render_chat_header(&self, c: &HarnessChat, cx: &mut Context<Self>) -> AnyElement {
        let colors = self.colors;
        let key = c.key;
        let title = if c.chat.title.is_empty() { t("New session").to_string() } else { c.chat.title.clone() };
        let tab = |id: &'static str, label: &'static str, which: Tab| {
            let on = c.tab == which;
            div()
                .id(id)
                .pb(px(8.))
                .cursor_pointer()
                .text_size(px(14.))
                .text_color(if on { colors.accent } else { colors.muted })
                .when(on, |d| d.border_b_2().border_color(colors.accent))
                .on_click(cx.listener(move |app, _, _, cx| {
                    if let Some(i) = app.chat_index(key) {
                        app.harness_chats[i].tab = which;
                    }
                    cx.notify();
                }))
                .child(label)
        };
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(10.))
            .px(px(24.))
            .pt(px(14.))
            .border_b_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(div().min_w(px(0.)).truncate().text_size(px(15.)).text_color(colors.text).child(title))
                    .child(
                        div()
                            .id(("hc-plan-toggle", key as usize))
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .text_size(px(12.5))
                            .text_color(if c.chat.plan_mode { colors.accent } else { colors.muted })
                            .when(c.chat.plan_mode, |d| d.bg(colors.accent.opacity(0.12)))
                            .hover(move |s| s.bg(colors.hover))
                            .on_click(cx.listener(move |app, _, _, cx| app.toggle_plan_mode(key, cx)))
                            .child(Icon::new(IconName::Bot).size(px(13.)))
                            .child(if c.chat.plan_mode { zh_or("计划模式", "Plan mode") } else { zh_or("标准模式", "Standard mode") }),
                    ),
            )
            .when_some(c.chat.goal.clone(), |d, goal| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(8.))
                        .bg(colors.accent.opacity(0.08))
                        .text_size(px(12.5))
                        .child(div().flex_none().font_weight(gpui::FontWeight::SEMIBOLD).text_color(colors.accent).child(zh_or("目标", "Goal")))
                        .child(div().flex_1().min_w(px(0.)).truncate().text_color(colors.text).child(goal))
                        .child(
                            div()
                                .id(("hc-goal-clear", key as usize))
                                .flex_none()
                                .cursor_pointer()
                                .text_color(colors.muted)
                                .hover(move |s| s.text_color(colors.text))
                                .on_click(cx.listener(move |app, _, _, cx| app.clear_harness_goal(key, cx)))
                                .child(Icon::new(IconName::Close).size(px(12.))),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(28.))
                    .child(tab("hc-tab-chat", zh_or("对话", "Conversation"), Tab::Chat))
                    .child(tab("hc-tab-trajectory", zh_or("轨迹", "Trajectory"), Tab::Trajectory))
                    .child(div().flex_1())
                    .when(c.chat.turns.iter().filter(|t| t.user.is_some()).count() > 1, |d| {
                        d.child(
                            div()
                                .id(("hc-turn-nav", key as usize))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .mb(px(8.))
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(6.))
                                .cursor_pointer()
                                .text_size(px(12.5))
                                .text_color(colors.muted)
                                .hover(move |s| s.bg(colors.hover).text_color(colors.text))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |app, e: &gpui::MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        let Some(i) = app.chat_index(key) else { return };
                                        let items = app.harness_chats[i]
                                            .chat
                                            .turns
                                            .iter()
                                            .enumerate()
                                            .filter_map(|(at, turn)| {
                                                let said = turn.user.as_ref()?.text.lines().next().unwrap_or("").chars().take(40).collect::<String>();
                                                let label = if zh() { format!("第 {} 轮 · {said}", at + 1) } else { format!("Turn {} · {said}", at + 1) };
                                                Some(overlays::entry(label, move |app, _, cx| app.jump_to_turn(key, at, cx)))
                                            })
                                            .collect();
                                        app.open_menu(e.position, items, cx);
                                    }),
                                )
                                .child(zh_or("轮次导航", "Turns"))
                                .child(Icon::new(IconName::ChevronDown).size(px(11.))),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_chat_body(&self, c: &HarnessChat, cx: &mut Context<Self>) -> AnyElement {
        let colors = self.colors;
        // Each turn is a child of its own, first, so turn navigation can scroll to one by its index.
        let mut items: Vec<AnyElement> = Vec::new();
        let last = c.chat.turns.len().saturating_sub(1);
        for (i, turn) in c.chat.turns.iter().enumerate() {
            items.push(self.render_turn(c, i, turn, i == last, cx));
        }
        let mut column = div().flex().flex_col().gap(px(6.));
        if c.loading && c.chat.turns.is_empty() {
            column = column.child(div().py(px(60.)).flex().justify_center().text_size(px(13.)).text_color(colors.muted).child(t("Loading the conversation…")));
        }
        for (text, images) in &c.sent {
            column = column.child(self.user_bubble(c.key, &format!("sent-{text}"), text, *images, 0, true, cx));
        }
        // Working, before the turn has a row of its own.
        if c.running && c.chat.turns.last().is_none_or(|t| t.ending.is_some()) || c.starting && !c.sent.is_empty() {
            column = column.child(self.live_row(c, None));
        }
        for (at, a) in c.approvals.iter().enumerate() {
            column = column.child(self.approval_card(c.key, at, a, cx));
        }
        for (at, q) in c.questions.iter().enumerate() {
            column = column.child(self.question_card(c.key, at, q, cx));
        }
        if let Some(e) = &c.error {
            column = column.child(self.failure_row(e, "", None));
        }
        items.push(column.into_any_element());
        let wrap = |el: AnyElement| div().w_full().max_w(px(900.)).mx_auto().px(px(24.)).child(el);
        div()
            .id(("hc-body", c.key as usize))
            .on_key_down({
                let key = c.key;
                cx.listener(move |app, e: &gpui::KeyDownEvent, window, cx| {
                    let Some(input) = app.harness_chats.iter().find(|c| c.key == key).map(|c| c.input.clone()) else { return };
                    if app.typing_to(&input, e, window, cx) {
                        cx.stop_propagation();
                    }
                })
            })
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&c.scroll)
            .flex()
            .flex_col()
            .gap(px(6.))
            .py(px(18.))
            .children(items.into_iter().map(wrap))
            .into_any_element()
    }

    /// A turn's changed-files card: each file, how it changed, and the change itself when opened.
    fn changed_files_card(&self, c: &HarnessChat, at: usize, turn: &Turn, cx: &mut Context<Self>) -> Option<AnyElement> {
        if turn.files.is_empty() || turn.ending.is_none() {
            return None;
        }
        let colors = self.colors;
        let key = c.key;
        let green = gpui::rgb(0x1a7f37);
        let red = gpui::rgb(0xcf222e);
        let mut card = div().flex().flex_col().mt(px(8.)).rounded(px(12.)).border_1().border_color(colors.border).bg(colors.card).overflow_hidden();
        let head = if zh() { format!("修改了 {} 个文件", turn.files.len()) } else { format!("Changed {} file(s)", turn.files.len()) };
        card = card.child(div().px(px(14.)).py(px(9.)).text_size(px(13.)).text_color(colors.muted).border_b_1().border_color(colors.border).child(head));
        for (fi, f) in turn.files.iter().enumerate() {
            let open = c.open_files.contains(&(at, fi));
            let (added, removed) = f.edits.iter().fold((0usize, 0usize), |(a, r), e| (a + e.new.lines().count(), r + e.old.lines().count()));
            let name = f.path.rsplit(['\\', '/']).next().unwrap_or(&f.path).to_string();
            let path = f.path.clone();
            card = card.child(
                div()
                    .id(("hc-file", (key as usize * 1000 + at) * 100 + fi))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(14.))
                    .py(px(7.))
                    .cursor_pointer()
                    .text_size(px(13.))
                    .hover(move |s| s.bg(colors.hover))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        if let Some(i) = app.chat_index(key) {
                            let set = &mut app.harness_chats[i].open_files;
                            if !set.remove(&(at, fi)) {
                                set.insert((at, fi));
                            }
                        }
                        cx.notify();
                    }))
                    .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).size(px(12.)).text_color(colors.muted))
                    .child(Icon::new(IconName::File).size(px(14.)).text_color(colors.muted))
                    .child(div().flex_none().text_color(colors.text).child(name))
                    .child(div().min_w(px(0.)).truncate().text_size(px(12.)).text_color(colors.muted).child(f.path.clone()))
                    .child(div().flex_1())
                    .when(f.written, |d| d.child(div().flex_none().text_size(px(11.5)).text_color(colors.muted).child(zh_or("写入", "written"))))
                    .child(div().flex_none().font_family(crate::terminal_view::FONT_FAMILY).text_size(px(12.)).text_color(green).child(format!("+{added}")))
                    .when(removed > 0, |d| d.child(div().flex_none().font_family(crate::terminal_view::FONT_FAMILY).text_size(px(12.)).text_color(red).child(format!("-{removed}"))))
                    .child(
                        div()
                            .id(("hc-file-open", (key as usize * 1000 + at) * 100 + fi))
                            .flex_none()
                            .px(px(6.))
                            .rounded(px(5.))
                            .text_size(px(12.))
                            .text_color(colors.accent)
                            .hover(move |s| s.bg(colors.hover))
                            .on_click(cx.listener(move |app, _, _, cx| {
                                cx.stop_propagation();
                                app.open_changed_file(key, &path, cx);
                            }))
                            .child(zh_or("打开", "Open")),
                    ),
            );
            if open {
                let mut diff = div().flex().flex_col().mx(px(14.)).mb(px(8.)).px(px(10.)).py(px(6.)).rounded(px(8.)).bg(colors.side_bg).font_family(crate::terminal_view::FONT_FAMILY).text_size(px(12.)).max_h(px(320.)).overflow_hidden();
                let mut shown = 0;
                'edits: for e in &f.edits {
                    for line in e.old.lines() {
                        if shown > 80 {
                            break 'edits;
                        }
                        diff = diff.child(div().text_color(red).bg(red.opacity(0.08)).child(format!("- {line}")));
                        shown += 1;
                    }
                    for line in e.new.lines() {
                        if shown > 80 {
                            break 'edits;
                        }
                        diff = diff.child(div().text_color(green).bg(green.opacity(0.08)).child(format!("+ {line}")));
                        shown += 1;
                    }
                    diff = diff.child(div().h(px(6.)));
                }
                card = card.child(diff);
            }
        }
        Some(card.into_any_element())
    }

    /// The turn's footer: its token use, opened for the details (Harness's turn usage).
    fn usage_row(&self, c: &HarnessChat, at: usize, turn: &Turn, cx: &mut Context<Self>) -> Option<AnyElement> {
        if turn.usage.is_empty() || turn.ending.is_none() {
            return None;
        }
        let colors = self.colors;
        let key = c.key;
        let u = &turn.usage;
        let k = |n: u64| if n >= 1000 { format!("{:.1}k", n as f64 / 1000.) } else { n.to_string() };
        let open = c.open_usage.contains(&at);
        let mut row = div().flex().flex_col().gap(px(4.)).pt(px(4.)).child(
            div()
                .id(("hc-usage", key as usize * 10_000 + at))
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .text_size(px(12.))
                .text_color(colors.muted)
                .hover(move |s| s.text_color(colors.text))
                .on_click(cx.listener(move |app, _, _, cx| {
                    if let Some(i) = app.chat_index(key) {
                        let set = &mut app.harness_chats[i].open_usage;
                        if !set.remove(&at) {
                            set.insert(at);
                        }
                    }
                    cx.notify();
                }))
                .child(if zh() { format!("用量 {}", k(u.total)) } else { format!("Usage {}", k(u.total)) })
                .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).size(px(11.))),
        );
        if open {
            let line = |label: &str, value: String| div().flex().gap(px(10.)).child(div().w(px(110.)).text_color(colors.muted).child(label.to_string())).child(div().text_color(colors.text).child(value));
            let uncached = u.input.saturating_sub(u.cache_read);
            let mut table = div().flex().flex_col().gap(px(2.)).px(px(10.)).py(px(8.)).rounded(px(8.)).bg(colors.side_bg).text_size(px(12.));
            table = table.child(div().pb(px(2.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(colors.text).child(zh_or("本轮用量", "This turn's usage")));
            if !turn.route.is_empty() {
                table = table.child(line(zh_or("提供方 / 模型", "Provider / model"), turn.route.clone()));
            }
            if u.input > 0 && u.cache_read > 0 {
                table = table.child(line(zh_or("缓存命中", "Cache hit"), format!("{:.0}%", u.cache_read as f64 * 100. / u.input as f64)));
            }
            table = table.child(line(zh_or("未缓存输入", "Uncached input"), k(uncached)));
            if u.cache_read > 0 {
                table = table.child(line(zh_or("缓存读取", "Cache read"), k(u.cache_read)));
            }
            if u.cache_write > 0 {
                table = table.child(line(zh_or("缓存写入", "Cache write"), k(u.cache_write)));
            }
            let output = if u.reasoning > 0 { if zh() { format!("{}（其中推理 {}）", k(u.output), k(u.reasoning)) } else { format!("{} ({} reasoning)", k(u.output), k(u.reasoning)) } } else { k(u.output) };
            table = table.child(line(zh_or("输出", "Output"), output));
            row = row.child(table);
        }
        Some(row.into_any_element())
    }

    /// An action card the agent offered: take it up, or set it aside.
    fn action_card(&self, c: &HarnessChat, at: usize, turn: &Turn, cx: &mut Context<Self>) -> Option<AnyElement> {
        let card = turn.card.as_ref().filter(|_| turn.ending.is_some() && !c.dismissed_cards.contains(&at))?;
        let colors = self.colors;
        let key = c.key;
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .mt(px(8.))
                .p(px(14.))
                .rounded(px(12.))
                .border_1()
                .border_color(colors.accent.opacity(0.35))
                .bg(colors.accent.opacity(0.05))
                .child(div().text_size(px(14.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(colors.text).child(card.title.clone()))
                .child(div().text_size(px(13.)).text_color(colors.muted).child(card.brief.clone()))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(self.button(SharedString::from(format!("hc-card-no-{key}-{at}")), zh_or("不用了", "Not now"), false).on_click(cx.listener(move |app, _, _, cx| {
                            if let Some(i) = app.chat_index(key) {
                                app.harness_chats[i].dismissed_cards.insert(at);
                            }
                            cx.notify();
                        })))
                        .child(self.button(SharedString::from(format!("hc-card-yes-{key}-{at}")), zh_or("采纳", "Accept"), true).on_click(cx.listener(move |app, _, window, cx| app.accept_card(key, at, window, cx)))),
                )
                .into_any_element(),
        )
    }

    /// Files the agent presented as its results.
    fn presented_files(&self, c: &HarnessChat, turn: &Turn, cx: &mut Context<Self>) -> Option<AnyElement> {
        if turn.presented.is_empty() || turn.ending.is_none() {
            return None;
        }
        let colors = self.colors;
        let key = c.key;
        Some(
            div()
                .flex()
                .flex_wrap()
                .gap(px(8.))
                .mt(px(8.))
                .children(turn.presented.iter().enumerate().map(|(pi, (path, description))| {
                    let open = path.clone();
                    let name = path.rsplit(['\\', '/']).next().unwrap_or(path).to_string();
                    div()
                        .id(SharedString::from(format!("hc-present-{key}-{pi}-{path}")))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.card)
                        .cursor_pointer()
                        .hover(move |s| s.bg(colors.hover))
                        .on_click(cx.listener(move |app, _, _, cx| app.open_changed_file(key, &open, cx)))
                        .child(Icon::new(IconName::File).size(px(16.)).text_color(colors.accent))
                        .child(div().flex().flex_col().child(div().text_size(px(13.)).text_color(colors.text).child(name)).when(!description.is_empty(), |d| d.child(div().text_size(px(12.)).text_color(colors.muted).child(description.clone()))))
                }))
                .into_any_element(),
        )
    }

    /// The agent's checklist above the box, as its last todo_write left it.
    fn todo_card(&self, c: &HarnessChat, cx: &mut Context<Self>) -> Option<AnyElement> {
        let todos = &c.chat.todos;
        if todos.is_empty() || todos.iter().all(|t| t.status == "completed") && !c.running {
            return None;
        }
        let colors = self.colors;
        let key = c.key;
        let done = todos.iter().filter(|t| t.status == "completed").count();
        let open = c.todos_open;
        let mut card = div().flex().flex_col().gap(px(4.)).px(px(14.)).py(px(8.)).rounded(px(12.)).border_1().border_color(colors.border).bg(colors.card).child(
            div()
                .id(("hc-todos", key as usize))
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .text_size(px(13.))
                .text_color(colors.text)
                .on_click(cx.listener(move |app, _, _, cx| {
                    if let Some(i) = app.chat_index(key) {
                        app.harness_chats[i].todos_open = !app.harness_chats[i].todos_open;
                    }
                    cx.notify();
                }))
                .child(Icon::new(IconName::CircleCheck).size(px(14.)).text_color(colors.accent))
                .child(div().flex_1().child(if zh() { format!("待办 {done}/{}", todos.len()) } else { format!("To-dos {done}/{}", todos.len()) }))
                .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronUp }).size(px(12.)).text_color(colors.muted)),
        );
        if open {
            for item in todos {
                let (mark, color) = match item.status.as_str() {
                    "completed" => ("✓", colors.muted),
                    "in_progress" => ("◐", colors.accent),
                    _ => ("○", colors.muted),
                };
                card = card.child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .text_size(px(13.))
                        .child(div().flex_none().w(px(14.)).text_color(color).child(mark))
                        .child(div().min_w(px(0.)).text_color(if item.status == "completed" { colors.muted } else { colors.text }).when(item.status == "completed", |d| d.line_through()).child(item.content.clone())),
                );
            }
        }
        Some(card.into_any_element())
    }

    fn user_bubble(&self, key: u64, id: &str, text: &str, images: usize, time: i64, pending: bool, cx: &mut Context<Self>) -> AnyElement {
        let colors = self.colors;
        let copy = text.to_string();
        div()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(6.))
            .pt(px(10.))
            .child(
                div()
                    .max_w(relative(0.75))
                    .px(px(14.))
                    .py(px(9.))
                    .rounded(px(14.))
                    .bg(colors.accent.opacity(0.09))
                    .text_size(px(14.))
                    .text_color(colors.text)
                    .when(pending, |d| d.opacity(0.7))
                    .when(images > 0, |d| d.child(div().text_size(px(12.)).text_color(colors.muted).child(if zh() { format!("{images} 张图片") } else { format!("{images} image(s)") })))
                    .when(!text.is_empty(), |d| d.child(TextView::markdown(SharedString::from(format!("hc-u-{key}-{id}")), hc::mask_secrets(text)).selectable(true))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.5))
                    .text_color(colors.muted)
                    .when(time > 0, |d| d.child(clock(time)))
                    .child(
                        div()
                            .id(SharedString::from(format!("hc-copy-{key}-{id}")))
                            .cursor_pointer()
                            .hover(move |s| s.text_color(colors.text))
                            .on_click(cx.listener(move |app, _, _, cx| app.copy_text(copy.clone(), cx)))
                            .child(Icon::new(IconName::Copy).size(px(14.))),
                    ),
            )
            .into_any_element()
    }

    fn render_turn(&self, c: &HarnessChat, at: usize, turn: &Turn, last: bool, cx: &mut Context<Self>) -> AnyElement {
        let colors = self.colors;
        let key = c.key;
        let mut d = div().flex().flex_col().gap(px(4.));
        if let Some(u) = &turn.user {
            d = d.child(self.user_bubble(key, &format!("{at}"), &u.text, u.images, u.time, false, cx));
        }
        let live = last && turn.ending.is_none() && (c.running || c.starting);
        let failed = matches!(turn.ending, Some(Ending::Failed { .. }));
        if turn.ending.is_some() || live {
            let open = c.open_turns.contains(&at) || failed || live;
            let head_text = match &turn.ending {
                Some(Ending::Failed { .. }) => zh_or("处理失败", "Failed").to_string(),
                Some(Ending::Stopped) => zh_or("已停止", "Stopped").to_string(),
                Some(Ending::Completed) if turn.ended > turn.started && turn.started > 0 => format!("{}{}", zh_or("已完成，用时 ", "Done in "), took(turn.ended - turn.started)),
                Some(Ending::Completed) => zh_or("已完成", "Done").to_string(),
                None => String::new(),
            };
            if !live {
                d = d.child(
                    div()
                        .id(("hc-turn", key as usize * 10_000 + at))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .mt(px(10.))
                        .pb(px(10.))
                        .border_b_1()
                        .border_color(colors.border)
                        .cursor_pointer()
                        .text_size(px(14.))
                        .text_color(colors.muted)
                        .hover(move |s| s.text_color(colors.text))
                        .on_click(cx.listener(move |app, _, _, cx| {
                            if let Some(i) = app.chat_index(key) {
                                let set = &mut app.harness_chats[i].open_turns;
                                if !set.remove(&at) {
                                    set.insert(at);
                                }
                            }
                            cx.notify();
                        }))
                        .child(head_text)
                        .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).size(px(13.))),
                );
            }
            if open {
                d = d.child(self.render_harness_steps(c, at, turn, live, cx));
            }
            if live {
                d = d.child(self.live_row(c, Some(turn)));
            }
        } else if !turn.steps.is_empty() {
            d = d.child(self.render_harness_steps(c, at, turn, false, cx));
        }
        if let Some(Ending::Failed { message, code }) = &turn.ending {
            d = d.child(self.failure_row(message, code, None));
        }
        if !turn.answer.is_empty() && (turn.ending.is_some() || !live) {
            d = d.child(div().pt(px(8.)).text_size(px(14.5)).text_color(colors.text).child(TextView::markdown(SharedString::from(format!("hc-a-{key}-{at}")), turn.answer.clone()).selectable(true)));
        } else if !turn.answer.is_empty() {
            d = d.child(div().pt(px(4.)).text_size(px(14.)).text_color(colors.muted).child(TextView::markdown(SharedString::from(format!("hc-a-{key}-{at}")), turn.answer.clone()).selectable(true)));
        }
        d = d.children(self.presented_files(c, turn, cx)).children(self.changed_files_card(c, at, turn, cx)).children(self.action_card(c, at, turn, cx)).children(self.usage_row(c, at, turn, cx));
        d.into_any_element()
    }

    fn render_harness_steps(&self, c: &HarnessChat, at: usize, turn: &Turn, live: bool, cx: &mut Context<Self>) -> AnyElement {
        let colors = self.colors;
        let key = c.key;
        let mut list = div().flex().flex_col().gap(px(2.)).pt(px(8.));
        for (si, step) in turn.steps.iter().enumerate() {
            let shown = c.open_steps.contains(&(at, si));
            let row = |label: String, detail: String, error: Option<String>, icon: IconName| {
                div()
                    .id(SharedString::from(format!("hc-step-{key}-{at}-{si}")))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .py(px(4.))
                    .cursor_pointer()
                    .text_size(px(14.))
                    .text_color(colors.muted)
                    .hover(move |s| s.text_color(colors.text))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        if let Some(i) = app.chat_index(key) {
                            let set = &mut app.harness_chats[i].open_steps;
                            if !set.remove(&(at, si)) {
                                set.insert((at, si));
                            }
                        }
                        cx.notify();
                    }))
                    .child(Icon::new(icon).size(px(14.)))
                    .child(div().flex_none().child(label))
                    .when(!detail.is_empty(), |d| d.child(div().min_w(px(0.)).truncate().text_size(px(13.)).child(detail)))
                    .when_some(error, |d, e| d.child(div().flex_none().ml_auto().font_family(crate::terminal_view::FONT_FAMILY).text_size(px(11.5)).text_color(gpui::rgb(0xd93d42)).child(e)))
            };
            let out = |text: String| {
                div()
                    .ml(px(22.))
                    .my(px(4.))
                    .px(px(10.))
                    .py(px(8.))
                    .max_h(px(280.))
                    .overflow_hidden()
                    .rounded(px(8.))
                    .bg(colors.side_bg)
                    .font_family(crate::terminal_view::FONT_FAMILY)
                    .text_size(px(12.))
                    .text_color(colors.text)
                    .child(text)
            };
            match step {
                Step::Context => list = list.child(row(zh_or("已注入上下文", "Context injected").into(), String::new(), None, IconName::Inbox)),
                Step::Thinking(text) => {
                    list = list.child(row(zh_or("已思考", "Thought").into(), text.lines().next().unwrap_or("").to_string(), None, IconName::Bot));
                    if shown {
                        list = list.child(out(text.clone()));
                    }
                }
                Step::Text(text) => list = list.child(div().pl(px(22.)).py(px(4.)).text_size(px(13.5)).text_color(colors.muted).child(TextView::markdown(SharedString::from(format!("hc-t-{key}-{at}-{si}")), text.clone()).selectable(true))),
                Step::Tool { name, arguments, result, error, .. } => {
                    let kind = hc::step_kind(name);
                    let done = result.is_some() || !live;
                    list = list.child(row(step_label(kind, done).into(), step_detail(name, arguments), error.clone(), if error.is_some() { IconName::CircleX } else if done { IconName::Check } else { IconName::LoaderCircle }));
                    if shown {
                        let mut text = format!("{name} {arguments}");
                        if let Some(r) = result {
                            text = format!("{text}\n\n{}", r.chars().take(4000).collect::<String>());
                        }
                        list = list.child(out(text));
                    }
                }
                Step::Notice { text, error } => {
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .py(px(4.))
                            .text_size(px(13.))
                            .text_color(if *error { gpui::rgb(0xd93d42).into() } else { colors.muted })
                            .child(Icon::new(if *error { IconName::CircleX } else { IconName::Check }).size(px(13.)))
                            .child(text.clone()),
                    );
                }
            }
        }
        list.into_any_element()
    }

    /// While the agent works: what it's doing now, in Harness's words, and the time so far.
    fn live_row(&self, c: &HarnessChat, turn: Option<&Turn>) -> AnyElement {
        let colors = self.colors;
        let doing = turn
            .and_then(|t| t.steps.iter().rev().find_map(|s| match s {
                Step::Tool { name, result: None, .. } => Some(step_label(hc::step_kind(name), false)),
                _ => None,
            }))
            .unwrap_or(if c.starting { zh_or("正在启动…", "Starting…") } else { zh_or("正在分析请求", "Analyzing the request") });
        let since = c.busy_since.map_or(0, |t| t.elapsed().as_millis() as i64);
        let subs = c.active_subagents.len();
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .py(px(8.))
            .text_size(px(14.))
            .text_color(colors.muted)
            .child(Spinner::new().color(colors.accent).xsmall())
            .child(doing)
            .when(subs > 0, |d| {
                d.child(div().text_size(px(12.5)).text_color(colors.accent).child(if zh() { format!("· {subs} 个子智能体运行中") } else { format!("· {subs} subagent(s)") }))
            })
            .when(since > 0, |d| d.child(div().text_size(px(12.5)).child(took(since))))
            .into_any_element()
    }

    fn failure_row(&self, message: &str, code: &str, _: Option<()>) -> AnyElement {
        let colors = self.colors;
        let red = gpui::rgb(0xd93d42);
        div()
            .flex()
            .items_start()
            .gap(px(8.))
            .py(px(6.))
            .child(div().flex_none().mt(px(7.)).size(px(7.)).rounded_full().bg(red))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(14.))
                    .text_color(colors.muted)
                    .child(div().flex().flex_wrap().gap(px(8.)).child(div().flex_none().font_weight(gpui::FontWeight::SEMIBOLD).text_color(red).child(zh_or("本轮运行失败", "This turn failed"))).child(div().min_w(px(0.)).overflow_hidden().child(breakable(message)))),
            )
            .when(!code.is_empty(), |d| d.child(div().flex_none().font_family(crate::terminal_view::FONT_FAMILY).text_size(px(11.5)).text_color(colors.muted).child(code.to_string())))
            .into_any_element()
    }

    fn approval_card(&self, key: u64, at: usize, a: &Approval, cx: &mut Context<Self>) -> AnyElement {
        let colors = self.colors;
        let title = if zh() { format!("工具 {} 请求越权执行", a.tool) } else { format!("{} asks to run beyond its permissions", a.tool) };
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .my(px(8.))
            .p(px(14.))
            .rounded(px(12.))
            .border_1()
            .border_color(colors.border)
            .bg(colors.card)
            .child(div().flex().items_center().gap(px(8.)).child(Spinner::new().color(colors.accent).xsmall()).child(div().text_size(px(13.)).text_color(colors.muted).child(zh_or("等待审批", "Waiting for approval"))))
            .child(div().text_size(px(14.)).text_color(colors.text).child(title))
            .when(!a.reason.is_empty(), |d| d.child(div().text_size(px(13.)).text_color(colors.muted).child(a.reason.clone())))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(self.button(SharedString::from(format!("hc-reject-{key}-{at}")), zh_or("拒绝", "Reject"), false).on_click(cx.listener(move |app, _, _, cx| app.answer_approval(key, at, false, cx))))
                    .child(self.button(SharedString::from(format!("hc-allow-{key}-{at}")), zh_or("允许一次", "Allow once"), true).on_click(cx.listener(move |app, _, _, cx| app.answer_approval(key, at, true, cx)))),
            )
            .into_any_element()
    }

    fn question_card(&self, key: u64, at: usize, q: &Question, cx: &mut Context<Self>) -> AnyElement {
        let colors = self.colors;
        let mut card = div().flex().flex_col().gap(px(10.)).my(px(8.)).p(px(14.)).rounded(px(12.)).border_1().border_color(colors.border).bg(colors.card);
        for (qi, item) in q.questions.iter().enumerate() {
            let qid = item.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let text = item.get("question").or_else(|| item.get("text")).or_else(|| item.get("header")).and_then(Value::as_str).unwrap_or("").to_string();
            let multi = item.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
            let chosen = q.chosen.get(&qid).cloned().unwrap_or_default();
            let mut options = div().flex().flex_wrap().gap(px(6.));
            for (oi, option) in item.get("options").and_then(Value::as_array).into_iter().flatten().enumerate() {
                let label = option.get("label").or_else(|| option.get("value")).and_then(Value::as_str).unwrap_or("").to_string();
                let on = chosen.contains(&label);
                let (qid, value) = (qid.clone(), label.clone());
                options = options.child(
                    div()
                        .id(SharedString::from(format!("hc-q-{key}-{at}-{qi}-{oi}")))
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(if on { colors.accent } else { colors.border })
                        .text_size(px(13.))
                        .text_color(if on { colors.accent } else { colors.text })
                        .cursor_pointer()
                        .on_click(cx.listener(move |app, _, _, cx| {
                            if let Some(i) = app.chat_index(key) {
                                if let Some(q) = app.harness_chats[i].questions.get_mut(at) {
                                    let list = q.chosen.entry(qid.clone()).or_default();
                                    if let Some(p) = list.iter().position(|v| *v == value) {
                                        list.remove(p);
                                    } else {
                                        if !multi {
                                            list.clear();
                                        }
                                        list.push(value.clone());
                                    }
                                }
                            }
                            cx.notify();
                        }))
                        .child(label),
                );
            }
            card = card.child(div().text_size(px(14.)).text_color(colors.text).child(text)).child(options);
        }
        card.child(
            div()
                .flex()
                .justify_end()
                .gap(px(8.))
                .child(self.button(SharedString::from(format!("hc-qskip-{key}-{at}")), zh_or("跳过", "Skip"), false).on_click(cx.listener(move |app, _, _, cx| app.answer_question(key, at, true, cx))))
                .child(self.button(SharedString::from(format!("hc-qsend-{key}-{at}")), zh_or("提交", "Submit"), true).on_click(cx.listener(move |app, _, _, cx| app.answer_question(key, at, false, cx)))),
        )
        .into_any_element()
    }

    fn render_trajectory(&self, c: &HarnessChat) -> AnyElement {
        let colors = self.colors;
        let mut list = div().w_full().max_w(px(900.)).mx_auto().px(px(24.)).py(px(14.)).flex().flex_col().gap(px(2.));
        for (i, e) in c.events.iter().enumerate() {
            let kind = e.get("type").and_then(Value::as_str).unwrap_or("");
            let (label, detail) = match kind {
                "system/message" => (zh_or("系统", "System"), String::new()),
                "user/message" if e.pointer("/data/source/kind").and_then(Value::as_str) == Some("user") => (zh_or("用户", "User"), hc::build(std::slice::from_ref(e)).turns.first().and_then(|t| t.user.as_ref()).map(|u| u.text.clone()).unwrap_or_default()),
                "user/message" => (zh_or("上下文", "Context"), String::new()),
                "assistant/message" => (zh_or("助手", "Assistant"), hc::build(std::slice::from_ref(e)).turns.first().map(|t| t.answer.clone()).unwrap_or_default()),
                "tool/call" => (zh_or("工具", "Tool"), format!("{} {}", e.pointer("/data/name").and_then(Value::as_str).unwrap_or(""), e.pointer("/data/arguments").and_then(Value::as_str).unwrap_or(""))),
                "tool/result" => (zh_or("工具", "Tool"), hc::build(&[json!({"type": "tool/call", "data": {"callId": "x", "name": ""}}), e.clone()]).turns.first().and_then(|t| t.steps.first()).and_then(|s| match s { Step::Tool { result, .. } => result.clone(), _ => None }).unwrap_or_default()),
                "turn/start" | "turn/end" | "step/start" | "step/end" => (zh_or("轮次", "Turn"), kind.to_string()),
                "compaction/summary" => (zh_or("已压缩", "Compacted"), String::new()),
                _ => continue,
            };
            let time = clock(e.get("time").and_then(Value::as_i64).unwrap_or(0));
            list = list.child(
                div()
                    .id(("hc-traj", i))
                    .flex()
                    .gap(px(12.))
                    .py(px(5.))
                    .border_b_1()
                    .border_color(colors.border.opacity(0.5))
                    .text_size(px(13.))
                    .child(div().flex_none().w(px(48.)).text_color(colors.muted).child(time))
                    .child(div().flex_none().w(px(56.)).text_color(colors.text).child(label))
                    .child(div().min_w(px(0.)).truncate().text_color(colors.muted).child(detail.lines().next().unwrap_or("").to_string())),
            );
        }
        div().id(("hc-traj-body", c.key as usize)).flex_1().min_h(px(0.)).overflow_y_scroll().child(list).into_any_element()
    }

    fn render_chat_composer(&self, c: &HarnessChat, cx: &mut Context<Self>) -> AnyElement {
        let colors = self.colors;
        let key = c.key;
        let empty = c.input.read(cx).value().trim().is_empty() && c.images.is_empty();
        let stop = c.running;
        let chosen = self.providers.iter().find(|p| p.id == c.provider && !c.model.is_empty());
        let model_label = chosen.map_or_else(|| zh_or("请选择模型", "Choose a model").to_string(), |_| c.model.clone());
        let model_icon = chosen.map(|p| self.provider_icon(p));
        let preset = if c.chat.preset.is_empty() { "workspace-write".to_string() } else { c.chat.preset.clone() };
        let chip = |id: &'static str| {
            div()
                .id(SharedString::from(format!("{id}-{key}")))
                .flex()
                .items_center()
                .gap(px(4.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(8.))
                .cursor_pointer()
                .text_size(px(13.5))
                .text_color(colors.text)
                .hover(move |s| s.bg(colors.hover))
        };
        let thumbs = div().flex().flex_wrap().gap(px(8.)).children(c.images.iter().enumerate().map(|(i, p)| {
            div()
                .id(("hc-img", key as usize * 100 + i))
                .relative()
                .size(px(56.))
                .rounded(px(10.))
                .overflow_hidden()
                .border_1()
                .border_color(colors.border)
                .child(img(p.clone()).size_full().object_fit(ObjectFit::Cover))
                .child(
                    div()
                        .id(("hc-img-x", key as usize * 100 + i))
                        .absolute()
                        .top(px(2.))
                        .right(px(2.))
                        .size(px(18.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(gpui::black().opacity(0.6))
                        .text_color(gpui::white())
                        .cursor_pointer()
                        .on_click(cx.listener(move |app, _, _, cx| {
                            if let Some(ci) = app.chat_index(key) {
                                if i < app.harness_chats[ci].images.len() {
                                    app.harness_chats[ci].images.remove(i);
                                }
                            }
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::Close).size(px(11.))),
                )
        }));
        div()
            .flex_none()
            .w_full()
            .max_w(px(900.))
            .mx_auto()
            .px(px(24.))
            .pb(px(10.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .relative()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .px(px(14.))
                    .pt(px(12.))
                    .pb(px(10.))
                    .rounded(px(18.))
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.card)
                    .shadow_sm()
                    .capture_action(cx.listener(move |app, _: &gpui_component::input::MoveUp, window, cx| {
                        if app.harness_suggest_key(key, "up", window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .capture_action(cx.listener(move |app, _: &gpui_component::input::MoveDown, window, cx| {
                        if app.harness_suggest_key(key, "down", window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .capture_action(cx.listener(move |app, _: &gpui_component::input::IndentInline, window, cx| {
                        if app.harness_suggest_key(key, "tab", window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .capture_action(cx.listener(move |app, _: &gpui_component::input::Escape, window, cx| {
                        if app.harness_suggest_key(key, "escape", window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .capture_action(cx.listener(move |app, action: &gpui_component::input::Enter, window, cx| {
                        if !action.shift && app.harness_suggest_key(key, "enter", window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .capture_action(cx.listener(move |app, _: &gpui_component::input::Paste, window, cx| {
                        if app.paste_harness_images(key, window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .on_drop(cx.listener(move |app, paths: &ExternalPaths, _, cx| {
                        app.drop_harness_images(key, paths, cx);
                    }))
                    .children(self.render_harness_suggest(c, cx))
                    .when(!c.images.is_empty(), |d| d.child(thumbs))
                    .child(Textarea::new(&c.input).appearance(false))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .id(("hc-plus", key as usize))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(30.))
                                    .rounded_full()
                                    .bg(colors.hover)
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |app, _, _, cx| app.pick_harness_images(key, cx)))
                                    .child(Icon::new(IconName::Plus).size(px(16.))),
                            )
                            .child(div().flex_1())
                            .child(
                                chip("hc-model")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |app, e: &gpui::MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            let current = app.chat_index(key).map(|i| (app.harness_chats[i].provider.clone(), app.harness_chats[i].model.clone())).unwrap_or_default();
                                            let routes = harness::routes(&app.paths);
                                            let several = routes.len() > 1;
                                            let mut items = Vec::new();
                                            // The custom API's model ids, as Crew's provider sessions list them.
                                            for (pi, (provider, name, models)) in routes.into_iter().enumerate() {
                                                for (mi, (model, _)) in models.into_iter().enumerate() {
                                                    let on = current == (provider.clone(), model.clone());
                                                    let label = if several { format!("{name} · {model}") } else { model.clone() };
                                                    let (p, m) = (provider.clone(), model.clone());
                                                    let item = overlays::entry(label, move |app, _, cx| app.set_route(key, p.clone(), m.clone(), cx)).checked(on);
                                                    items.push(if pi > 0 && mi == 0 { item.separated() } else { item });
                                                }
                                            }
                                            if items.is_empty() {
                                                items.push(overlays::entry(t("Add a model provider…"), |app, window, cx| app.open_settings_section(settings_page::Section::Providers, window, cx)));
                                            } else {
                                                // Ask the API which models it serves now.
                                                items.push(overlays::entry(if app.harness_refreshing { zh_or("正在刷新模型列表…", "Refreshing models…") } else { zh_or("刷新模型列表", "Refresh models") }, move |app, _, cx| app.refresh_harness_models(key, cx)).separated());
                                            }
                                            app.open_menu_above(e.position, items, cx);
                                        }),
                                    )
                                    .children(model_icon)
                                    .child(model_label)
                                    .child(Icon::new(IconName::ChevronDown).size(px(12.)).text_color(colors.muted)),
                            )
                            .child(
                                chip("hc-effort")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |app, e: &gpui::MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            let current = app.chat_index(key).map(|i| app.harness_chats[i].effort.clone()).unwrap_or_default();
                                            let items = EFFORTS
                                                .iter()
                                                .map(|(value, zh_label, en)| {
                                                    let v = *value;
                                                    overlays::entry(if zh() { *zh_label } else { *en }, move |app, _, cx| app.set_effort(key, v, cx)).checked(current == *value)
                                                })
                                                .collect();
                                            app.open_menu_above(e.position, items, cx);
                                        }),
                                    )
                                    .child(effort_label(&c.effort))
                                    .child(Icon::new(IconName::ChevronDown).size(px(12.)).text_color(colors.muted)),
                            )
                            .child(
                                chip("hc-preset")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |app, e: &gpui::MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            let current = app.chat_index(key).map(|i| app.harness_chats[i].chat.preset.clone()).unwrap_or_default();
                                            let items = ["read-only", "workspace-write", "danger-full-access"]
                                                .into_iter()
                                                .map(|p| overlays::entry(preset_label(p), move |app, _, cx| app.set_preset(key, p, cx)).checked(current == p || current.is_empty() && p == "workspace-write"))
                                                .collect();
                                            app.open_menu_above(e.position, items, cx);
                                        }),
                                    )
                                    .child(Icon::empty().path(assets::SHIELD_CHECK).size(px(14.)))
                                    .child(preset_label(&preset))
                                    .child(Icon::new(IconName::ChevronDown).size(px(12.)).text_color(colors.muted)),
                            )
                            .child(
                                div()
                                    .id(("hc-send", key as usize))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(34.))
                                    .rounded_full()
                                    .text_color(gpui::white())
                                    .bg(if stop { gpui::rgb(0xe5484d).into() } else { colors.accent })
                                    .when(empty && !stop, |d| d.opacity(0.45))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |app, _, window, cx| {
                                        let running = app.chat_index(key).is_some_and(|i| app.harness_chats[i].running);
                                        if running {
                                            app.harness_stop(key, cx);
                                        } else {
                                            app.harness_send(key, window, cx);
                                        }
                                    }))
                                    .map(|d| if stop { d.child(div().size(px(11.)).rounded(px(2.)).bg(gpui::white())) } else { d.child(Icon::new(IconName::ArrowUp).size(px(17.))) }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.5))
                    .text_color(colors.muted)
                    .child(Icon::empty().path(assets::TIMER).size(px(13.)))
                    .child(if zh() { format!("{} 轮 {} 步", c.chat.total_turns(), c.chat.total_steps()) } else { format!("{} turns {} steps", c.chat.total_turns(), c.chat.total_steps()) }),
            )
            .into_any_element()
    }
}

/// Text that may wrap inside long paths and identifiers: lines only break at spaces otherwise.
fn breakable(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        out.push(ch);
        if matches!(ch, '\\' | '/' | '_' | '.' | '-' | ';' | ',') {
            out.push('\u{200B}');
        }
    }
    out
}

/// The user's time zone as an IANA name, for Harness's time context; None when it isn't known.
fn iana_zone() -> Option<String> {
    std::env::var("TZ").ok().filter(|z| z.contains('/') || z == "UTC")
}

fn rank_harness_suggest(list: Vec<HarnessSuggestItem>, query: &str, limit: usize) -> Vec<HarnessSuggestItem> {
    if query.is_empty() {
        return list.into_iter().take(limit).collect();
    }
    let mut scored: Vec<(u8, HarnessSuggestItem)> = list
        .into_iter()
        .filter_map(|it| Some((composer::match_score(&it.name, &it.description, query)?, it)))
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.rel.len().cmp(&b.1.rel.len())).then_with(|| a.1.label.cmp(&b.1.label)));
    scored.into_iter().take(limit).map(|x| x.1).collect()
}

fn harness_file_rows(root: &Path, query: &str) -> Vec<HarnessSuggestItem> {
    let rows: Vec<(String, bool)> = if query.is_empty() {
        files::list(root, "").unwrap_or_default().into_iter().filter(|i| !i.ignored).take(30).map(|i| (i.rel, i.dir)).collect()
    } else {
        let found: Vec<String> = files::search_names(root, query).into_iter().map(|h| h.rel).collect();
        let needle = query.to_lowercase();
        let mut folders: Vec<String> = Vec::new();
        for f in &found {
            let parts: Vec<&str> = f.split('/').collect();
            for i in 1..parts.len() {
                if parts[i - 1].to_lowercase().contains(&needle) {
                    let folder = parts[..i].join("/");
                    if !folders.contains(&folder) {
                        folders.push(folder);
                    }
                }
            }
        }
        folders.into_iter().map(|f| (f, true)).chain(found.into_iter().map(|f| (f, false))).collect()
    };
    let items: Vec<HarnessSuggestItem> = rows
        .into_iter()
        .map(|(rel, dir)| {
            let (parent, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
            let slash = if dir { "/" } else { "" };
            let reference = if rel.contains(char::is_whitespace) { format!("\"{rel}{slash}\"") } else { format!("{rel}{slash}") };
            HarnessSuggestItem {
                icon: if dir { SuggestIcon::Folder } else { SuggestIcon::File },
                label: name.to_string(),
                description: parent.to_string(),
                insert: format!("@{reference} "),
                name: name.to_string(),
                rel,
            }
        })
        .collect();
    if query.is_empty() { items } else { rank_harness_suggest(items, &query.to_lowercase(), 40) }
}
