//! The chat view, after DeepSeek Harness's chat (MIT; github.com/deepseek-ai/deepseek-harness,
//! packages/client/ui-chat): a session's conversation drawn natively from the transcript its agent
//! writes. Your messages are bubbles, answers are Markdown, and the steps between them fold into
//! one row per run of them; a live row shows the agent's own status and the time while it works,
//! and each turn ends with how long it took. The agent still runs in its terminal underneath: while
//! it asks something only its own screen can answer, that shows instead. Either view, a switch away.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use base64::Engine;
use chrono::{Local, TimeZone, Timelike};

use crew_core::agents;
use crew_core::transcript::{self, Follower};
use gpui::{ListAlignment, ListState, list};
use gpui_component::text::TextView;

use super::*;
use crate::i18n::zh;

/// How often a shown chat reads its transcript, and how often it looks for one that isn't there yet.
const POLL: Duration = Duration::from_millis(500);
const LOOK_AGAIN: Duration = Duration::from_secs(2);
/// A message shown as sent that the agent never wrote down (some slash commands) goes after this.
const PENDING_FOR: Duration = Duration::from_secs(120);
/// How big a message's images show in the chat.
const THUMB: f32 = 120.;

/// What you sent, shown at once, until the agent writes it to its transcript.
#[derive(Clone)]
struct Pending {
    text: String,
    images: Vec<PathBuf>,
    at: Instant,
}

#[derive(Clone, PartialEq)]
struct Step {
    id: String,
    thinking: bool,
    /// Text the agent said between its steps: shown with them, in gray, not as the answer.
    said: bool,
    name: String,
    summary: String,
    reference: Option<String>,
    result: Option<String>,
    error: bool,
}

#[derive(Clone, PartialEq)]
enum Row {
    /// What you said: its text, how many images it had and the ones that can be shown; still on its
    /// way to the agent when pending.
    User { id: String, text: String, images: u64, files: Vec<PathBuf>, ts: i64, pending: bool },
    /// Collapsible turn header ("已完成，用时 21s >") and its thinking/tool steps, placed right above the answer.
    TurnSteps { id: String, steps: Vec<Step>, took_ms: i64, finished: bool },
    Answer { id: String, text: String },
    Note { id: String, text: String, command: bool, error: bool },
}

pub(super) struct ChatState {
    /// Shown as the terminal by choice.
    pub(super) terminal: bool,
    /// The session id it follows, and its reader.
    follower: Option<(String, Follower)>,
    looked: Option<Instant>,
    loading: bool,
    items: Vec<Value>,
    rows: Vec<Row>,
    list: ListState,
    expanded: HashSet<String>,
    busy_since: Option<Instant>,
    pending: Vec<Pending>,
}

impl ChatState {
    pub(super) fn new(terminal: bool) -> Self {
        // One slot more than the rows: the live row at the end.
        Self { terminal, follower: None, looked: None, loading: false, items: Vec::new(), rows: Vec::new(), list: ListState::new(1, ListAlignment::Bottom, px(800.)), expanded: HashSet::new(), busy_since: None, pending: Vec::new() }
    }

    /// New rows, updating only the list's changed tail so scrolling stays where it is.
    fn set_rows(&mut self, rows: Vec<Row>) {
        let same = self.rows.iter().zip(&rows).take_while(|(a, b)| a == b).count();
        let old = self.rows.len() + 1;
        self.list.splice(same..old, rows.len() + 1 - same);
        self.rows = rows;
    }

    fn rebuild(&mut self, busy: bool) {
        let rows = rows_of(&self.items, &self.pending, busy);
        if rows != self.rows {
            self.set_rows(rows);
        }
    }
}

/// A message's images, written once into Crew's image cache so they show as files: thumbnails, and
/// the viewer's Open, Show in folder and Copy path. "imageData" becomes "imagePaths".
fn save_images(items: &mut [Value], dir: &Path) {
    for it in items {
        let Some(m) = it.as_object_mut() else { continue };
        let Some(Value::Array(data)) = m.remove("imageData") else { continue };
        let mut saved = Vec::new();
        for url in data.iter().filter_map(Value::as_str) {
            let Some((head, body)) = url.split_once(";base64,") else { continue };
            let ext = match head.trim_start_matches("data:image/") {
                "jpeg" | "jpg" => "jpg",
                "gif" => "gif",
                "webp" => "webp",
                "bmp" => "bmp",
                _ => "png",
            };
            let mut h = std::collections::hash_map::DefaultHasher::new();
            body.hash(&mut h);
            let file = dir.join(format!("{:016x}.{ext}", h.finish()));
            if !file.exists() {
                let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(body.trim()) else { continue };
                let _ = std::fs::create_dir_all(dir);
                if std::fs::write(&file, bytes).is_err() {
                    continue;
                }
            }
            saved.push(json!(file.to_string_lossy()));
        }
        if !saved.is_empty() {
            m.insert("imagePaths".into(), Value::Array(saved));
        }
    }
}

fn clock_text(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| format!("{:02}:{:02}", dt.hour(), dt.minute()))
        .unwrap_or_default()
}

/// The items as rows, matching DeepSeek Harness's layout: each turn shows a collapsible summary
/// header ("已完成，用时 21s >") with its steps right above the borderless Markdown answer.
fn rows_of(items: &[Value], pending: &[Pending], busy: bool) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    let mut turn_start: Option<i64> = None;
    let mut turn_last = 0i64;
    let mut turn_id = String::new();
    let mut turn_steps: Vec<Step> = Vec::new();
    let mut turn_answers: Vec<(String, String)> = Vec::new();
    let mut turn_notes: Vec<Row> = Vec::new();

    let flush_turn = |rows: &mut Vec<Row>,
                      turn_start: &mut Option<i64>,
                      turn_last: &mut i64,
                      turn_id: &mut String,
                      turn_steps: &mut Vec<Step>,
                      turn_answers: &mut Vec<(String, String)>,
                      turn_notes: &mut Vec<Row>,
                      finished: bool| {
        if turn_steps.is_empty() && turn_answers.is_empty() && turn_notes.is_empty() {
            *turn_start = None;
            return;
        }
        let took_ms = match *turn_start {
            Some(s) if s > 0 && *turn_last > s => *turn_last - s,
            _ => 0,
        };
        let tid = if turn_id.is_empty() {
            turn_answers.first().map(|(id, _)| id.clone()).unwrap_or_else(|| format!("t{}", rows.len()))
        } else {
            turn_id.clone()
        };
        if finished || !turn_steps.is_empty() {
            rows.push(Row::TurnSteps {
                id: tid,
                steps: std::mem::take(turn_steps),
                took_ms,
                finished,
            });
        }
        rows.append(turn_notes);
        for (aid, atext) in turn_answers.drain(..) {
            rows.push(Row::Answer { id: aid, text: atext });
        }
        *turn_start = None;
        *turn_last = 0;
        turn_id.clear();
    };

    for it in items {
        let text = |k: &str| it.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let ts = it.get("ts").and_then(Value::as_i64).unwrap_or(0);
        let id = text("id");
        match text("role").as_str() {
            "user" => {
                flush_turn(&mut rows, &mut turn_start, &mut turn_last, &mut turn_id, &mut turn_steps, &mut turn_answers, &mut turn_notes, true);
                turn_start = Some(ts);
                turn_last = ts;
                turn_id = id.clone();
                let files: Vec<PathBuf> = it.get("imagePaths").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from).collect();
                rows.push(Row::User { id, text: text("text"), images: it.get("images").and_then(Value::as_u64).unwrap_or(0), files, ts, pending: false });
            }
            "assistant" => {
                let body = text("text");
                if !body.trim().is_empty() {
                    if turn_id.is_empty() {
                        turn_id = id.clone();
                    }
                    // Only the turn's last text is its answer; what came before joins the steps.
                    if let Some((aid, atext)) = turn_answers.pop() {
                        turn_steps.push(Step { id: aid, thinking: false, said: true, name: String::new(), summary: atext, reference: None, result: None, error: false });
                    }
                    turn_answers.push((id, body));
                }
            }
            role @ ("thinking" | "tool") => {
                if turn_id.is_empty() {
                    turn_id = id.clone();
                }
                // Text said before a step isn't the answer: it goes with the steps.
                if let Some((aid, atext)) = turn_answers.pop() {
                    turn_steps.push(Step { id: aid, thinking: false, said: true, name: String::new(), summary: atext, reference: None, result: None, error: false });
                }
                turn_steps.push(Step {
                    id,
                    thinking: role == "thinking",
                    said: false,
                    name: if role == "thinking" { String::new() } else { text("name") },
                    summary: text("text"),
                    reference: it.get("ref").and_then(Value::as_str).map(str::to_string),
                    result: None,
                    error: false,
                });
            }
            "result" => {
                let reference = it.get("ref").and_then(Value::as_str);
                let at = match reference {
                    Some(r) => turn_steps.iter().rposition(|s| s.reference.as_deref() == Some(r)),
                    None => turn_steps.iter().rposition(|s| !s.thinking && s.result.is_none()),
                };
                if let Some(s) = at.and_then(|i| turn_steps.get_mut(i)) {
                    s.result = Some(text("text"));
                    s.error = it.get("error").and_then(Value::as_bool).unwrap_or(false);
                }
            }
            "command" => {
                flush_turn(&mut rows, &mut turn_start, &mut turn_last, &mut turn_id, &mut turn_steps, &mut turn_answers, &mut turn_notes, true);
                rows.push(Row::Note { id, text: text("text"), command: true, error: false });
            }
            _ => turn_notes.push(Row::Note { id, text: text("text"), command: false, error: it.get("error").and_then(Value::as_bool).unwrap_or(false) }),
        }
        if ts > 0 {
            turn_last = ts;
        }
    }
    flush_turn(&mut rows, &mut turn_start, &mut turn_last, &mut turn_id, &mut turn_steps, &mut turn_answers, &mut turn_notes, !busy);
    for (i, p) in pending.iter().enumerate() {
        rows.push(Row::User { id: format!("pending-{i}"), text: p.text.clone(), images: p.images.len() as u64, files: p.images.clone(), ts: 0, pending: true });
    }
    rows
}

/// A step's one line: a file by its name, not its whole path.
fn short(summary: &str) -> String {
    let s = summary.trim();
    let looks_like_path = !s.contains(' ') && (s.contains('\\') || s.starts_with('/')) && s.len() > 1;
    if looks_like_path {
        return s.rsplit(['\\', '/']).find(|p| !p.is_empty()).unwrap_or(s).to_string();
    }
    s.to_string()
}

/// What kind of step a tool call is, by its name in Claude Code, Codex or Antigravity.
fn tool_kind(name: &str) -> &'static str {
    let n = name.to_lowercase();
    match n.as_str() {
        "read" | "view_file" | "read_file" | "view_file_outline" | "notebookread" => "read",
        "write" | "write_to_file" | "create_file" => "write",
        "edit" | "multiedit" | "notebookedit" | "apply_patch" | "replace_file_content" | "multi_replace_file_content" | "str_replace_editor" => "edit",
        "grep" | "glob" | "ls" | "grep_search" | "find_by_name" | "list_dir" | "codebase_search" => "search",
        "bash" | "shell" | "local_shell" | "exec_command" | "run_command" | "command_status" | "send_command_input" | "powershell" | "bashoutput" | "killshell" => "commands",
        "websearch" | "web_search" | "search_web" => "webSearch",
        "webfetch" | "web_fetch" | "read_url_content" | "fetch" => "webFetch",
        "task" | "agent" | "spawn_agent" => "subagents",
        "todowrite" | "update_plan" | "todo_write" => "plan",
        "askuserquestion" | "ask_user_question" => "questions",
        _ if n.starts_with("mcp__") => "tools",
        _ => "tools",
    }
}

/// DeepSeek Harness's words for a step, finished or under way.
fn step_label(kind: &str, done: bool) -> String {
    let zh_text = match (kind, done) {
        ("thinking", _) => "已思考",
        ("read", true) => "已读取文件",
        ("read", false) => "正在读取文件",
        ("write", true) => "已写入文件",
        ("write", false) => "正在写入文件",
        ("edit", true) => "修改了文件",
        ("edit", false) => "正在编辑文件",
        ("search", true) => "已搜索代码",
        ("search", false) => "正在搜索代码",
        ("commands", true) => "执行了命令",
        ("commands", false) => "正在运行命令",
        ("webSearch", true) => "已搜索网页",
        ("webSearch", false) => "正在搜索网页",
        ("webFetch", true) => "已访问网页",
        ("webFetch", false) => "正在访问网页",
        ("subagents", true) => "已协调子智能体",
        ("subagents", false) => "正在协调子智能体",
        ("plan", true) => "更新了计划",
        ("plan", false) => "正在更新计划",
        ("questions", true) => "向用户提出了问题",
        ("questions", false) => "等待你的操作",
        (_, true) => "已调用工具",
        (_, false) => "正在调用工具",
    };
    if zh() {
        return zh_text.to_string();
    }
    match (kind, done) {
        ("thinking", _) => "Thought",
        ("read", _) => "Read files",
        ("write", _) => "Wrote files",
        ("edit", _) => "Edited files",
        ("search", _) => "Searched code",
        ("commands", true) => "Ran commands",
        ("commands", false) => "Running commands",
        ("webSearch", _) => "Searched the web",
        ("webFetch", _) => "Visited pages",
        ("subagents", _) => "Coordinated subagents",
        ("plan", _) => "Updated the plan",
        ("questions", _) => "Asked you",
        _ => "Called tools",
    }
    .to_string()
}

fn took_text(ms: i64) -> String {
    let s = (ms as f64 / 1000.).round() as i64;
    if s < 60 { format!("{s}s") } else if s < 3600 { format!("{}m {}s", s / 60, s % 60) } else { format!("{}h {}m", s / 3600, s % 3600 / 60) }
}

impl CrewApp {
    /// Sessions of an agent with a transcript can be shown as a chat; a server's shell can't.
    pub(super) fn chat_capable(o: &OpenSession) -> bool {
        matches!(o.agent.as_str(), "claude" | "codex" | "agy")
    }

    /// Custom model sessions from before Harness: chat only, no terminal to switch to.
    fn chat_only(o: &OpenSession) -> bool {
        o.provider.is_some()
    }

    pub(super) fn shows_chat(o: &OpenSession) -> bool {
        Self::chat_capable(o) && (!o.chat.terminal || Self::chat_only(o))
    }

    /// What new sessions open as: the chat unless the user last chose the terminal.
    pub(super) fn chat_by_default(&self) -> bool {
        self.config.str("sessionView") != "terminal"
    }

    /// Reads the shown chats' transcripts now and then, and keeps their clocks going while they work.
    pub(super) fn start_chat_clock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                if this.update(cx, |app, cx| app.poll_chats(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn poll_chats(&mut self, cx: &mut Context<Self>) {
        let shown: Vec<u64> = self.layout.leaves().iter().filter_map(|(_, s)| *s).collect();
        let mut redraw = false;
        for key in shown {
            let Some(i) = self.open.iter().position(|o| o.key == key) else { continue };
            if !Self::shows_chat(&self.open[i]) {
                continue;
            }
            let o = &mut self.open[i];
            let busy = o.busy && !o.exited;
            let was = o.chat.busy_since.is_some();
            if busy != was {
                o.chat.busy_since = busy.then(Instant::now);
                o.chat.rebuild(busy);
                redraw = true;
            }
            redraw |= busy;
            let before = o.chat.pending.len();
            o.chat.pending.retain(|p| p.at.elapsed() < PENDING_FOR);
            if o.chat.pending.len() != before {
                o.chat.rebuild(busy);
                redraw = true;
            }
            if o.chat.follower.as_ref().is_some_and(|(id, _)| *id == o.id) {
                let mut new = o.chat.follower.as_mut().map(|(_, f)| f.poll()).unwrap_or_default();
                if !new.is_empty() {
                    save_images(&mut new, &self.paths.data_dir.join("chat-images"));
                    // Each message the agent wrote down replaces the oldest one shown as sent.
                    let written = new.iter().filter(|i| matches!(i.get("role").and_then(Value::as_str), Some("user" | "command"))).count();
                    o.chat.pending.drain(..written.min(o.chat.pending.len()));
                    o.chat.items.extend(new);
                    o.chat.rebuild(busy);
                    o.chat.list.scroll_to_end();
                    redraw = true;
                }
                continue;
            }
            // Not found yet (a new session writes its file with its first message), or its id changed.
            if o.chat.loading || o.chat.looked.is_some_and(|t| t.elapsed() < LOOK_AGAIN) {
                continue;
            }
            o.chat.looked = Some(Instant::now());
            o.chat.loading = true;
            let (paths, id, agent) = (self.paths.clone(), o.id.clone(), o.agent.clone());
            let work = cx.background_spawn(async move {
                let homes = providers::homes(&paths);
                let file = transcript::file_of(&paths, &homes, &id, &agent)?;
                let mut follower = Follower::new(&file, &agent).with_images();
                let mut items = follower.read();
                save_images(&mut items, &paths.data_dir.join("chat-images"));
                Some((id, follower, items))
            });
            cx.spawn(async move |this, cx| {
                let found = work.await;
                let _ = this.update(cx, |app, cx| {
                    let Some(o) = app.open.iter_mut().find(|o| o.key == key) else { return };
                    o.chat.loading = false;
                    if let Some((id, follower, items)) = found.filter(|(id, ..)| *id == o.id) {
                        o.chat.follower = Some((id, follower));
                        o.chat.items = items;
                        let busy = o.busy && !o.exited;
                        o.chat.rebuild(busy);
                        o.chat.list.scroll_to_end();
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        if redraw {
            cx.notify();
        }
    }

    /// Shows what was just sent in the chat at once; the agent gets it right after.
    pub(super) fn show_sent(&mut self, key: u64, text: &str, images: Vec<PathBuf>) {
        let Some(o) = self.open.iter_mut().find(|o| o.key == key) else { return };
        if !Self::shows_chat(o) || (text.trim().is_empty() && images.is_empty()) {
            return;
        }
        o.chat.pending.push(Pending { text: text.trim().to_string(), images, at: Instant::now() });
        let busy = o.busy && !o.exited;
        o.chat.rebuild(busy);
        o.chat.list.scroll_to_end();
    }

    /// The pane's content: the chat, or the terminal by choice, while the agent waits on an answer
    /// only its screen takes, or once it has stopped.
    pub(super) fn render_session_body(&self, o: &OpenSession, cx: &mut Context<Self>) -> AnyElement {
        if !Self::shows_chat(o) {
            return o.view.clone().into_any_element();
        }
        let c = self.colors;
        let screen = o.view.read(cx).term.screen_text();
        if o.exited || agents::wants_answer_for(&o.agent, &screen) {
            let note = if o.exited { t("The session has stopped: press Enter in the terminal to resume it.") } else { t("Waiting for you: answer in the terminal. The chat comes back after.") };
            return div()
                .flex()
                .flex_col()
                .size_full()
                .child(div().flex_none().px(px(14.)).py(px(6.)).bg(c.accent.opacity(0.1)).text_size(px(12.5)).text_color(c.text).child(note))
                .child(div().flex_1().min_h(px(0.)).child(o.view.clone()))
                .into_any_element();
        }
        let key = o.key;
        div()
            .size_full()
            .bg(c.main_bg)
            // Selecting text in a message gives it the keyboard: what's typed next, and Ctrl+V, belong
            // in the prompt box, not lost on the message (which looked like a frozen box).
            .on_key_down(cx.listener(|app, e: &gpui::KeyDownEvent, window, cx| {
                let composer = app.composer.clone();
                if app.typing_to(&composer, e, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(list(o.chat.list.clone(), cx.processor(move |app: &mut CrewApp, ix: usize, _window, cx| app.render_chat_row(key, ix, cx))).size_full())
            .into_any_element()
    }

    fn render_chat_row(&mut self, key: u64, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(o) = self.by_key(key) else { return div().into_any_element() };
        let row = o.chat.rows.get(ix).cloned();
        let inner = match row {
            Some(row) => self.render_row(o, row, ix + 1 == o.chat.rows.len(), cx),
            None => self.render_live(o, cx),
        };
        div()
            .w_full()
            .flex()
            .justify_center()
            .px(px(24.))
            .child(div().w_full().max_w(px(900.)).min_w(px(0.)).child(inner))
            .into_any_element()
    }

    /// While the agent works: a spinner, its own status line and the time so far.
    fn render_live(&self, o: &OpenSession, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        if o.busy && !o.exited {
            let since = o.chat.busy_since.map_or(0, |t| t.elapsed().as_millis() as i64);
            let status = agents::status_line(&o.view.read(cx).term.screen_text());
            return div()
                .flex()
                .items_center()
                .gap(px(8.))
                .pt(px(10.))
                .pb(px(22.))
                .text_size(px(13.))
                .child(Spinner::new().color(c.accent).xsmall())
                .child(div().text_color(c.text).child(format!("{} {}", t("Working…"), took_text(since))))
                .when_some(status, |d, s| d.child(div().min_w(px(0.)).truncate().text_color(c.muted).child(s)))
                .into_any_element();
        }
        if o.chat.rows.is_empty() {
            let text = if o.chat.loading || o.chat.follower.is_none() && o.on_disk { t("Loading the conversation…") } else { t("The conversation shows here as the agent works. Type below to start.") };
            return div().pt(px(80.)).pb(px(40.)).flex().justify_center().text_size(px(13.)).text_color(c.muted).child(text).into_any_element();
        }
        div().h(px(22.)).into_any_element()
    }

    fn render_row(&self, o: &OpenSession, row: Row, last: bool, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let size = self.config.f32("fontSize", 14.);
        let key = o.key;
        match row {
            Row::User { id, text, images, files, ts, pending } => {
                let copy = text.clone();
                let time = clock_text(ts);
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(6.))
                    .pt(px(14.))
                    .pb(px(4.))
                    .child(
                        div()
                            .max_w(relative(0.75))
                            .min_w(px(0.))
                            .px(px(14.))
                            .py(px(9.))
                            .rounded(px(14.))
                            .bg(c.accent.opacity(0.09))
                            .text_size(px(size))
                            .text_color(c.text)
                            .when(pending, |d| d.opacity(0.7))
                            .when(!files.is_empty(), |d| d.child(self.render_thumbnails(&id, files.clone(), !text.is_empty(), cx)))
                            .when(!text.is_empty(), |d| d.child(TextView::markdown(SharedString::from(format!("chat-{key}-{id}")), text).selectable(true)))
                            .when(images as usize > files.len(), |d| {
                                let rest = images as usize - files.len();
                                d.child(div().pt(px(4.)).text_size(px(12.)).text_color(c.muted).child(if zh() { format!("{rest} 张图片") } else { format!("{rest} image{}", if rest == 1 { "" } else { "s" }) }))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .text_size(px(12.5))
                            .text_color(c.muted)
                            .when(!time.is_empty(), |d| d.child(time))
                            .when(!copy.is_empty(), |d| {
                                d.child(
                                    div()
                                        .id(SharedString::from(format!("chat-copy-u-{key}-{id}")))
                                        .cursor_pointer()
                                        .hover(move |s| s.text_color(c.text))
                                        .on_click(cx.listener(move |app, _, _, cx| {
                                            app.copy_text(copy.clone(), cx);
                                            app.toast(t("Copied"), super::overlays::ToastKind::Ok, cx);
                                        }))
                                        .child(Icon::new(IconName::Copy).size(px(14.))),
                                )
                            }),
                    )
                    .into_any_element()
            }
            Row::TurnSteps { id, steps, took_ms, finished } => self.render_turn_steps(o, id, steps, took_ms, finished, last, cx),
            Row::Answer { id, text } => {
                let copy = text.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .pt(px(8.))
                    .pb(px(10.))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .text_size(px(size + 0.5))
                            .text_color(c.text)
                            .child(TextView::markdown(SharedString::from(format!("chat-{key}-{id}")), text).selectable(true)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .text_color(c.muted)
                            .child(
                                div()
                                    .id(SharedString::from(format!("chat-copy-a-{key}-{id}")))
                                    .cursor_pointer()
                                    .hover(move |s| s.text_color(c.text))
                                    .on_click(cx.listener(move |app, _, _, cx| {
                                        app.copy_text(copy.clone(), cx);
                                        app.toast(t("Copied"), super::overlays::ToastKind::Ok, cx);
                                    }))
                                    .child(Icon::new(IconName::Copy).size(px(13.5))),
                            ),
                    )
                    .into_any_element()
            }
            Row::Note { text, command, error, .. } => div()
                .py(px(4.))
                .text_size(px(12.5))
                .text_color(if error { gpui::rgb(0xd93d42).into() } else { c.muted })
                .when(command, |d| d.font_family(crate::terminal_view::FONT_FAMILY))
                .child(if command { format!("› {text}") } else { text })
                .into_any_element(),
        }
    }

    /// A message's images as thumbnails; a click shows one large.
    fn render_thumbnails(&self, id: &str, files: Vec<PathBuf>, text_after: bool, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        div()
            .flex()
            .flex_wrap()
            .gap(px(6.))
            .when(text_after, |d| d.pb(px(8.)))
            .children(files.into_iter().enumerate().map(|(i, file)| {
                let shown = file.clone();
                div()
                    .id(SharedString::from(format!("thumb-{id}-{i}")))
                    .flex_none()
                    .size(px(THUMB))
                    .rounded(px(10.))
                    .overflow_hidden()
                    .border_1()
                    .border_color(c.border)
                    .bg(c.side_bg)
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.9))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        app.image_view = Some(shown.clone());
                        cx.notify();
                    }))
                    .child(img(file).size_full().object_fit(ObjectFit::Cover))
            }))
            .into_any_element()
    }

    /// Collapsible turn header ("已完成，用时 21s >") and its steps, matching DeepSeek Harness.
    fn render_turn_steps(&self, o: &OpenSession, id: String, steps: Vec<Step>, took_ms: i64, finished: bool, last: bool, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let key = o.key;
        let live = !finished && last && o.busy && !o.exited;
        let open = o.chat.expanded.contains(&format!("g:{id}")) || live;
        let has_steps = !steps.is_empty();
        let failed = steps.iter().any(|s| s.error);
        let head_text = if finished {
            if took_ms > 0 {
                if zh() { format!("已完成，用时 {}", took_text(took_ms)) } else { format!("Done in {}", took_text(took_ms)) }
            } else if zh() {
                "已完成".to_string()
            } else {
                "Done".to_string()
            }
        } else {
            let tools = steps.iter().filter(|s| !s.thinking).count();
            match (tools, zh()) {
                (0, true) => "思考中".to_string(),
                (0, false) => "Thinking".to_string(),
                (n, true) => format!("{n} 个步骤"),
                (1, false) => "1 step".to_string(),
                (n, false) => format!("{n} steps"),
            }
        };
        let toggle = format!("g:{id}");
        let head = (!live).then(|| {
            div()
                .id(SharedString::from(format!("steps-{key}-{id}")))
                .flex()
                .items_center()
                .gap(px(6.))
                .mt(px(8.))
                .pb(px(8.))
                .border_b_1()
                .border_color(c.border)
                .text_size(px(13.5))
                .text_color(c.muted)
                .when(has_steps, |d| {
                    d.cursor_pointer()
                        .hover(move |s| s.text_color(c.text))
                        .on_click(cx.listener(move |app, _, _, cx| app.flip_chat_open(key, &toggle, cx)))
                })
                .child(head_text)
                .when(failed, |d| d.child(div().flex_none().size(px(6.)).rounded_full().bg(gpui::rgb(0xd93d42))))
                .when(has_steps, |d| d.child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).size(px(13.))))
        });
        let body = (open && has_steps).then(|| {
            div().flex().flex_col().gap(px(2.)).pt(px(8.)).pb(px(4.)).children(steps.into_iter().map(|s| {
                let shown = o.chat.expanded.contains(&s.id);
                let (flip, sid) = (s.id.clone(), s.id.clone());
                if s.said {
                    // What the agent said along the way: gray, like the rest of the process.
                    return div()
                        .pl(px(22.))
                        .py(px(4.))
                        .text_size(px(13.5))
                        .text_color(c.muted)
                        .child(TextView::markdown(SharedString::from(format!("said-{key}-{sid}")), s.summary.clone()).selectable(true))
                        .into_any_element();
                }
                let running = !s.thinking && s.result.is_none() && o.busy;
                let title = if s.thinking { step_label("thinking", true) } else { step_label(tool_kind(&s.name), !running) };
                let detail = if s.thinking { s.summary.lines().next().unwrap_or("").to_string() } else { short(&s.summary) };
                let full = if s.thinking { Some(s.summary.clone()) } else { s.result.clone() };
                let icon = if s.thinking {
                    Icon::new(IconName::Bot)
                } else if s.error {
                    Icon::new(IconName::CircleX)
                } else {
                    Icon::new(IconName::Check)
                };
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id(SharedString::from(format!("step-{key}-{sid}")))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .py(px(4.))
                            .cursor_pointer()
                            .text_size(px(14.))
                            .text_color(c.muted)
                            .hover(move |d| d.text_color(c.text))
                            .on_click(cx.listener(move |app, _, _, cx| app.flip_chat_open(key, &flip, cx)))
                            .child(icon.size(px(14.)).text_color(if s.error { gpui::rgb(0xd93d42).into() } else { c.muted }))
                            .child(div().flex_none().child(title))
                            .child(div().min_w(px(0.)).truncate().text_size(px(13.5)).child(detail))
                            .when(!s.thinking && s.result.is_none() && o.busy, |d| d.child(Spinner::new().color(c.muted).xsmall())),
                    )
                    .when_some(full.filter(|f| shown && !f.is_empty()), |d, f| {
                        d.child(
                            div()
                                .id(SharedString::from(format!("step-out-{key}-{sid}")))
                                .max_h(px(320.))
                                .overflow_y_scroll()
                                .my(px(4.))
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(8.))
                                .bg(c.side_bg)
                                .font_family(crate::terminal_view::FONT_FAMILY)
                                .text_size(px(12.))
                                .text_color(c.text)
                                .child(f),
                        )
                    })
                    .into_any_element()
            }))
        });
        div().flex().flex_col().children(head).children(body).into_any_element()
    }

    /// Typing or pasting while a message holds the keyboard (after selecting text in it): the box
    /// gets the keyboard back, with what was typed or pasted. Copy, select-all and arrows stay with
    /// the selection.
    pub(super) fn typing_to(&mut self, input: &Entity<TextareaState>, e: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let m = &e.keystroke.modifiers;
        if gpui::Focusable::focus_handle(input.read(cx), cx).is_focused(window) {
            return false;
        }
        let paste = (m.control || m.platform) && !m.alt && e.keystroke.key == "v";
        let typed = if m.control || m.alt || m.platform { None } else { e.keystroke.key_char.clone().filter(|c| !c.is_empty() && !c.chars().any(char::is_control)) };
        // Keys that act on the selection or move around stay where they are.
        const STAY: [&str; 14] = ["shift", "control", "alt", "platform", "up", "down", "left", "right", "pageup", "pagedown", "home", "end", "escape", "tab"];
        let other_key = !(m.control || m.alt || m.platform) && !STAY.contains(&e.keystroke.key.as_str());
        if !paste && typed.is_none() && !other_key {
            return false;
        }
        input.update(cx, |s, cx| s.focus(window, cx));
        if paste {
            // Images go through the box's own paste (attachments); text is put where the cursor is.
            if *input == self.composer && self.paste_attachments(window, cx) {
                return true;
            }
            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                input.update(cx, |s, cx| s.insert(text, window, cx));
            }
        } else if let Some(text) = typed {
            input.update(cx, |s, cx| s.insert(text, window, cx));
        }
        true
    }

    fn flip_chat_open(&mut self, key: u64, id: &str, cx: &mut Context<Self>) {
        let Some(o) = self.open.iter_mut().find(|o| o.key == key) else { return };
        if !o.chat.expanded.remove(id) {
            o.chat.expanded.insert(id.to_string());
        }
        // Only that row's height changes: lay it out again where it is, keeping the scroll.
        let row = o.chat.rows.iter().position(|r| match r {
            Row::TurnSteps { id: group, steps, .. } => id.strip_prefix("g:") == Some(group.as_str()) || steps.iter().any(|s| s.id == id),
            _ => false,
        });
        if let Some(ix) = row {
            o.chat.list.splice(ix..ix + 1, 1);
        }
        cx.notify();
    }

    /// The Chat | Terminal switch for the session in front.
    pub(super) fn render_view_switch(&self, key: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let o = self.by_key(key).filter(|o| Self::chat_capable(o) && !Self::chat_only(o))?;
        let c = self.colors;
        let chat = !o.chat.terminal;
        let segment = |id: &'static str, label: &'static str, on: bool, terminal: bool| {
            div()
                .id(id)
                .px(px(9.))
                .py(px(2.))
                .rounded(px(6.))
                .cursor_pointer()
                .text_size(px(12.))
                .text_color(if on { c.text } else { c.muted })
                .when(on, |d| d.bg(c.card).shadow_sm())
                .occlude()
                .on_click(cx.listener(move |app, _, window, cx| app.set_session_view(key, terminal, window, cx)))
                .child(t(label))
        };
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .p(px(2.))
                .rounded(px(8.))
                .bg(c.hover)
                .child(segment("view-chat", "Chat", chat, false))
                .child(segment("view-terminal", "Terminal", !chat, true))
                .into_any_element(),
        )
    }

    fn set_session_view(&mut self, key: u64, terminal: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(o) = self.open.iter_mut().find(|o| o.key == key) else { return };
        o.chat.terminal = terminal;
        // New sessions open the way the user last chose.
        self.save_setting("sessionView", json!(if terminal { "terminal" } else { "chat" }));
        let _ = window;
        self.poll_chats(cx);
        cx.notify();
    }
}
