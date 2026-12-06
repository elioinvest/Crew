//! A Harness session's events as the chat shows them, after DeepSeek Harness's own chat (MIT;
//! github.com/deepseek-ai/deepseek-harness, packages/client/ui-chat): each turn is what you said, the
//! steps the agent took (folded into one row that says what they were), the answer it ended with, and
//! how the turn ended. The same events come from the session's log (its history) and live from the
//! runtime, so one reader serves both.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

/// A turn's token use, summed over its model calls (Harness's turn usage).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    pub total: u64,
}

impl Usage {
    pub fn is_empty(&self) -> bool {
        self.input == 0 && self.output == 0 && self.total == 0
    }
}

/// One edit to a file: what was replaced and with what.
#[derive(Clone, Debug, PartialEq)]
pub struct Edit {
    pub old: String,
    pub new: String,
}

/// A file a turn changed (Harness's changed-files card).
#[derive(Clone, Debug, PartialEq)]
pub struct FileChange {
    pub path: String,
    /// Written whole (created or replaced): its content is the one edit's `new`.
    pub written: bool,
    pub edits: Vec<Edit>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TodoItem {
    pub content: String,
    /// pending, in_progress or completed.
    pub status: String,
}

/// An action card the agent offered at the end of its answer.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionCard {
    pub action: String,
    pub title: String,
    pub brief: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UserMessage {
    pub id: String,
    pub text: String,
    pub images: usize,
    pub time: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Context the agent was given (the folder, skills, the time): shown once per turn.
    Context,
    Thinking(String),
    /// Text the agent said between tool calls.
    Text(String),
    Tool { call_id: String, name: String, arguments: String, result: Option<String>, error: Option<String> },
    /// Command outcome or system status notice (e.g. /plan, /compact, /permission, /goal).
    Notice { text: String, error: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Ending {
    Completed,
    /// Failed, with Harness's message and code.
    Failed { message: String, code: String },
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Turn {
    pub number: u64,
    pub user: Option<UserMessage>,
    pub steps: Vec<Step>,
    /// The text of the turn's last model step, shown as its answer once it ends.
    pub answer: String,
    pub ending: Option<Ending>,
    pub started: i64,
    pub ended: i64,
    pub step_count: u64,
    pub usage: Usage,
    /// The provider and model its requests went to.
    pub route: String,
    pub files: Vec<FileChange>,
    /// Files the agent presented as its results (the `present` tool): path and description.
    pub presented: Vec<(String, String)>,
    pub card: Option<ActionCard>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Chat {
    pub turns: Vec<Turn>,
    pub title: String,
    /// The permission preset in effect: workspace-write, danger-full-access, read-only…
    pub preset: String,
    pub plan_mode: bool,
    pub goal: Option<String>,
    pub provider: String,
    pub model: String,
    /// The agent's checklist, as its last `todo_write` left it.
    pub todos: Vec<TodoItem>,
}

impl Chat {
    pub fn total_steps(&self) -> u64 {
        self.turns.iter().map(|t| t.step_count).sum()
    }

    /// Turns that ran: a message queued but not yet started isn't one.
    pub fn total_turns(&self) -> usize {
        self.turns.iter().filter(|t| t.number > 0).count()
    }
}

fn text_of(content: Option<&Value>) -> (String, usize) {
    let mut text = Vec::new();
    let mut images = 0;
    for block in content.and_then(Value::as_array).into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => text.extend(block.get("text").and_then(Value::as_str).map(str::to_string)),
            Some("image") | Some("image-ref") => images += 1,
            _ => {}
        }
    }
    (text.join("\n"), images)
}

/// The turn events of the current turn go to: the last one, started for them if need be.
fn current(chat: &mut Chat) -> &mut Turn {
    if chat.turns.is_empty() {
        chat.turns.push(Turn::default());
    }
    chat.turns.last_mut().expect("a turn")
}

/// Applies one event.
pub fn apply(chat: &mut Chat, event: &Value) {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    let data = event.get("data").cloned().unwrap_or(Value::Null);
    let time = event.get("time").and_then(Value::as_i64).unwrap_or(0);
    match kind {
        "session/title" => chat.title = data.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
        "permission/preset" => chat.preset = data.get("preset").and_then(Value::as_str).unwrap_or("").to_string(),
        "plan/mode" => chat.plan_mode = data.get("active").and_then(Value::as_bool).unwrap_or(false),
        "goal/set" | "goal/updated" => {
            if let Some(obj) = data.get("objective").or_else(|| data.get("goal")).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                chat.goal = Some(obj.trim().to_string());
            }
        }
        "goal/cleared" => chat.goal = None,
        "command/done" => {
            let text = data
                .pointer("/result/text")
                .or_else(|| data.get("text"))
                .or_else(|| data.pointer("/output/text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let error = data.pointer("/result/kind").and_then(Value::as_str) == Some("error")
                || data.get("kind").and_then(Value::as_str) == Some("error");
            if !text.is_empty() {
                current(chat).steps.push(Step::Notice { text, error });
            }
        }
        "compaction/summary" => {
            current(chat).steps.push(Step::Notice { text: "Compacted older conversation history.".into(), error: false });
        }
        "request/context" => {
            chat.provider = data.get("provider").and_then(Value::as_str).unwrap_or("").to_string();
            chat.model = data.get("model").and_then(Value::as_str).unwrap_or("").to_string();
            let route = format!("{} / {}", chat.provider, chat.model);
            current(chat).route = route;
        }
        "turn/start" => {
            let number = data.get("turn").and_then(Value::as_u64).unwrap_or(0);
            // A message shown as sent before the turn picked it up belongs to it.
            match chat.turns.last_mut() {
                Some(t) if t.number == 0 && t.ending.is_none() => {
                    t.number = number;
                    t.started = time;
                }
                _ => chat.turns.push(Turn { number, started: time, ..Turn::default() }),
            }
        }
        "step/start" => current(chat).step_count += 1,
        "user/message" => {
            let from_user = data.pointer("/source/kind").and_then(Value::as_str) == Some("user");
            let turn = current(chat);
            if from_user {
                let (text, images) = text_of(data.get("content"));
                let message = UserMessage { id: data.get("id").and_then(Value::as_str).unwrap_or("").to_string(), text, images, time };
                if turn.user.is_none() {
                    turn.user = Some(message);
                } else {
                    // More said in the same turn (steering): a turn of its own in the chat.
                    let number = turn.number;
                    chat.turns.push(Turn { number, user: Some(message), started: time, ..Turn::default() });
                }
            } else if !turn.steps.contains(&Step::Context) {
                turn.steps.push(Step::Context);
            }
        }
        "assistant/message" => {
            let turn = current(chat);
            if let Some(u) = data.get("usage") {
                let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                turn.usage.input += n("inputTokens");
                turn.usage.output += n("outputTokens");
                turn.usage.cache_read += n("cacheReadTokens");
                turn.usage.cache_write += n("cacheWriteTokens");
                turn.usage.reasoning += n("reasoningTokens");
                turn.usage.total += n("totalTokens").max(n("inputTokens") + n("outputTokens"));
            }
            let mut said = Vec::new();
            for block in data.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => said.extend(block.get("text").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_string)),
                    Some("reasoning") | Some("thinking") => {
                        let t = block.get("text").or_else(|| block.get("reasoning")).or_else(|| block.get("thinking")).and_then(Value::as_str).unwrap_or("");
                        if !t.trim().is_empty() {
                            turn.steps.push(Step::Thinking(t.trim().to_string()));
                        }
                    }
                    _ => {}
                }
            }
            let (text, card) = take_card(&said.join("\n\n"));
            if card.is_some() {
                turn.card = card;
            }
            if !text.is_empty() {
                // The latest text is the answer for now; earlier text becomes a step.
                if !turn.answer.is_empty() {
                    let earlier = std::mem::take(&mut turn.answer);
                    turn.steps.push(Step::Text(earlier));
                }
                turn.answer = text;
            }
        }
        "tool/call" => {
            let turn = current(chat);
            // Text said before a tool call isn't the answer.
            if !turn.answer.is_empty() {
                let earlier = std::mem::take(&mut turn.answer);
                turn.steps.push(Step::Text(earlier));
            }
            turn.steps.push(Step::Tool {
                call_id: data.get("callId").and_then(Value::as_str).unwrap_or("").to_string(),
                name: data.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                arguments: data.get("arguments").and_then(Value::as_str).unwrap_or("").to_string(),
                result: None,
                error: None,
            });
        }
        "tool/result" => {
            let id = data.pointer("/message/toolCallId").and_then(Value::as_str).unwrap_or("");
            let (text, _) = text_of(data.pointer("/message/content"));
            let failed = data.pointer("/message/isError").and_then(Value::as_bool) == Some(true) || data.get("error").is_some();
            let code = data.pointer("/error/code").and_then(Value::as_str).unwrap_or("").to_string();
            let mut done: Option<(String, String)> = None;
            for turn in chat.turns.iter_mut().rev() {
                if let Some(Step::Tool { result, error, name, arguments, .. }) = turn.steps.iter_mut().rev().find(|s| matches!(s, Step::Tool { call_id, .. } if call_id == id)) {
                    *result = Some(text);
                    if failed {
                        *error = Some(if code.is_empty() { "ERROR".into() } else { code });
                    } else {
                        done = Some((name.clone(), arguments.clone()));
                    }
                    let (name, arguments) = (name.clone(), arguments.clone());
                    if !failed {
                        note_result(turn, &name, &arguments);
                    }
                    break;
                }
            }
            if let Some((name, arguments)) = done.filter(|(n, _)| n == "todo_write") {
                let _ = name;
                let args: Value = serde_json::from_str(&arguments).unwrap_or(Value::Null);
                chat.todos = args
                    .get("todos")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|t| TodoItem {
                        content: t.get("content").and_then(Value::as_str).unwrap_or("").to_string(),
                        status: t.get("status").and_then(Value::as_str).unwrap_or("pending").to_string(),
                    })
                    .collect();
            }
        }
        "turn/end" => {
            let turn = current(chat);
            turn.ended = time;
            let reason = data.get("reason").cloned().unwrap_or(Value::Null);
            turn.ending = Some(match reason.get("kind").and_then(Value::as_str).unwrap_or("completed") {
                "error" | "failed" => Ending::Failed {
                    message: reason.pointer("/error/message").and_then(Value::as_str).unwrap_or("").to_string(),
                    code: reason.pointer("/error/code").and_then(Value::as_str).unwrap_or("").to_string(),
                },
                "cancelled" | "interrupted" | "aborted" | "stopped" => Ending::Stopped,
                _ => Ending::Completed,
            });
        }
        _ => {}
    }
}

/// What a successful tool call leaves on its turn: the files it changed or presented.
fn note_result(turn: &mut Turn, name: &str, arguments: &str) {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match name {
        "write" | "edit" | "str_replace_editor" => {
            let path = s("file_path");
            let path = if path.is_empty() { s("path") } else { path };
            if path.is_empty() {
                return;
            }
            let written = name == "write";
            let edit = if written { Edit { old: String::new(), new: s("content") } } else { Edit { old: s("old_string"), new: s("new_string") } };
            match turn.files.iter_mut().find(|f| f.path == path) {
                Some(f) if written => {
                    f.written = true;
                    f.edits = vec![edit];
                }
                Some(f) => f.edits.push(edit),
                None => turn.files.push(FileChange { path, written, edits: vec![edit] }),
            }
        }
        "present" => {
            for f in args.get("files").and_then(Value::as_array).into_iter().flatten() {
                let path = f.get("path").and_then(Value::as_str).unwrap_or("").to_string();
                if !path.is_empty() && !turn.presented.iter().any(|(p, _)| *p == path) {
                    turn.presented.push((path, f.get("description").and_then(Value::as_str).unwrap_or("").to_string()));
                }
            }
        }
        _ => {}
    }
}

/// An answer's `action-card` block, taken out of its text (Harness hides it and shows a card).
pub fn take_card(text: &str) -> (String, Option<ActionCard>) {
    static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?ms)^ {0,3}```action-card[ \t]*\n(.*?)\n {0,3}```[ \t]*$\n?").unwrap());
    let Some(m) = FENCE.captures(text) else { return (text.to_string(), None) };
    let card = serde_json::from_str::<Value>(&m[1]).ok().and_then(|v| {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let card = ActionCard { action: s("action"), title: s("title"), brief: s("brief") };
        (!card.title.is_empty() && !card.brief.is_empty()).then_some(card)
    });
    let rest = format!("{}{}", &text[..m.get(0).map_or(0, |x| x.start())], &text[m.get(0).map_or(text.len(), |x| x.end())..]);
    (rest.trim_end().to_string(), card)
}

/// Text with credentials hidden, as Harness shows what you sent: API keys and tokens keep their
/// first characters only.
pub fn mask_secrets(text: &str) -> String {
    static KEYS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(sk-[A-Za-z0-9_-]{4}|sk-ant-[A-Za-z0-9_-]{4}|ghp_[A-Za-z0-9]{4}|github_pat_[A-Za-z0-9_]{4}|xox[baprs]-[A-Za-z0-9-]{4}|AKIA[A-Z0-9]{4}|AIza[A-Za-z0-9_-]{4})[A-Za-z0-9_\-]{12,}").unwrap()
    });
    KEYS.replace_all(text, "${1}••••••••").into_owned()
}

pub fn build(events: &[Value]) -> Chat {
    let mut chat = Chat::default();
    for e in events {
        apply(&mut chat, e);
    }
    chat
}

/// How Harness names a finished step, by tool: "已读取文件", "执行了命令"…
pub fn step_kind(name: &str) -> &'static str {
    match name {
        "read" | "read_file" => "read",
        "read_image" => "readImage",
        "write" => "write",
        "edit" | "str_replace_editor" | "apply_patch" => "edit",
        "grep" | "glob" | "search" | "lsp" => "search",
        "bash" | "pwsh" | "shell" | "job_output" | "job_list" | "job_kill" => "commands",
        "web_search" => "webSearch",
        "web_fetch" => "webFetch",
        "subagent" | "subagent_fork" | "send_message" | "wait_agent" | "list_agents" => "subagents",
        "todo_write" => "plan",
        "ask_user_question" => "questions",
        _ => "tools",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(kind: &str, time: i64, data: Value) -> Value {
        json!({ "type": kind, "time": time, "data": data })
    }

    #[test]
    fn builds_turns_from_events() {
        let events = vec![
            ev("permission/preset", 0, json!({"preset": "workspace-write"})),
            ev("turn/start", 10, json!({"turn": 1})),
            ev("step/start", 11, json!({"turn": 1, "step": 1})),
            ev("user/message", 12, json!({"content": [{"type": "text", "text": "看看 README"}], "source": {"kind": "user"}, "id": "m1"})),
            ev("user/message", 12, json!({"content": [{"type": "text", "text": "<system-reminder>"}], "source": {"kind": "runtime-context"}})),
            ev("session/title", 13, json!({"title": "看看 README"})),
            ev("assistant/message", 14, json!({"message": {"content": [{"type": "text", "text": "我先看一下文件。"}, {"type": "tool-call", "id": "c1", "name": "read"}]}})),
            ev("tool/call", 14, json!({"callId": "c1", "name": "read", "arguments": "{\"file_path\":\"README.md\"}"})),
            ev("tool/result", 15, json!({"message": {"toolCallId": "c1", "content": [{"type": "text", "text": "# Demo"}]}})),
            ev("step/start", 16, json!({"turn": 1, "step": 2})),
            ev("assistant/message", 17, json!({"message": {"content": [{"type": "text", "text": "已读取文件。"}]}})),
            ev("turn/end", 18, json!({"turn": 1, "reason": {"kind": "completed"}})),
            ev("turn/start", 20, json!({"turn": 2})),
            ev("user/message", 21, json!({"content": [{"type": "text", "text": "再看"}], "source": {"kind": "user"}})),
            ev("step/start", 21, json!({"turn": 2, "step": 1})),
            ev("turn/end", 22, json!({"turn": 2, "reason": {"kind": "error", "error": {"message": "no key", "code": "MISSING_CREDENTIAL"}}})),
        ];
        let chat = build(&events);
        assert_eq!(chat.title, "看看 README");
        assert_eq!(chat.preset, "workspace-write");
        assert_eq!((chat.total_turns(), chat.total_steps()), (2, 3));
        let t = &chat.turns[0];
        assert_eq!(t.user.as_ref().unwrap().text, "看看 README");
        assert_eq!(t.steps[0], Step::Context);
        assert_eq!(t.steps[1], Step::Text("我先看一下文件。".into()));
        assert!(matches!(&t.steps[2], Step::Tool { name, result: Some(r), error: None, .. } if name == "read" && r == "# Demo"));
        assert_eq!(t.answer, "已读取文件。");
        assert_eq!(t.ending, Some(Ending::Completed));
        assert_eq!(chat.turns[1].ending, Some(Ending::Failed { message: "no key".into(), code: "MISSING_CREDENTIAL".into() }));
    }

    #[test]
    fn keeps_usage_files_todos_and_cards() {
        let events = vec![
            ev("turn/start", 1, json!({"turn": 1})),
            ev("request/context", 1, json!({"provider": "gw", "model": "m1"})),
            ev("assistant/message", 2, json!({"message": {"content": []}, "usage": {"inputTokens": 100, "outputTokens": 20, "cacheReadTokens": 60}})),
            ev("tool/call", 2, json!({"callId": "a", "name": "edit", "arguments": "{\"file_path\":\"src/x.rs\",\"old_string\":\"a\",\"new_string\":\"b\"}"})),
            ev("tool/result", 3, json!({"message": {"toolCallId": "a", "content": [{"type": "text", "text": "ok"}]}})),
            ev("tool/call", 3, json!({"callId": "b", "name": "write", "arguments": "{\"file_path\":\"new.md\",\"content\":\"# hi\"}"})),
            ev("tool/result", 3, json!({"message": {"toolCallId": "b", "content": [{"type": "text", "text": "ok"}]}})),
            ev("tool/call", 3, json!({"callId": "c", "name": "edit", "arguments": "{\"file_path\":\"bad.rs\",\"old_string\":\"x\",\"new_string\":\"y\"}"})),
            ev("tool/result", 3, json!({"message": {"toolCallId": "c", "content": [], "isError": true}})),
            ev("tool/call", 4, json!({"callId": "d", "name": "todo_write", "arguments": "{\"todos\":[{\"content\":\"Read\",\"status\":\"completed\"},{\"content\":\"Fix\",\"status\":\"in_progress\"}]}"})),
            ev("tool/result", 4, json!({"message": {"toolCallId": "d", "content": []}})),
            ev("assistant/message", 5, json!({"message": {"content": [{"type": "text", "text": "Done.\n\n```action-card\n{\"action\":\"page\",\"title\":\"Make a page\",\"brief\":\"A summary page\",\"details\":{}}\n```\n"}]}, "usage": {"inputTokens": 10, "outputTokens": 5}})),
            ev("turn/end", 6, json!({"turn": 1, "reason": {"kind": "completed"}})),
        ];
        let chat = build(&events);
        let t = &chat.turns[0];
        assert_eq!((t.usage.input, t.usage.output, t.usage.cache_read, t.usage.total), (110, 25, 60, 135));
        assert_eq!(t.route, "gw / m1");
        assert_eq!(t.files.len(), 2, "the failed edit isn't a change");
        assert_eq!(t.files[0].edits[0], Edit { old: "a".into(), new: "b".into() });
        assert!(t.files[1].written);
        assert_eq!(chat.todos.iter().map(|x| x.status.as_str()).collect::<Vec<_>>(), ["completed", "in_progress"]);
        assert_eq!(t.answer, "Done.");
        assert_eq!(t.card.as_ref().map(|c| c.title.as_str()), Some("Make a page"));
    }

    #[test]
    fn masks_keys() {
        assert_eq!(mask_secrets("key sk-abcd1234567890abcdef1234 end"), "key sk-abcd•••••••• end");
        assert_eq!(mask_secrets("no secrets here"), "no secrets here");
    }

    #[test]
    fn names_steps_by_tool() {
        assert_eq!(step_kind("pwsh"), "commands");
        assert_eq!(step_kind("grep"), "search");
        assert_eq!(step_kind("whatever"), "tools");
    }

    #[test]
    fn tracks_plan_mode_and_command_notices() {
        let events = vec![
            ev("plan/mode", 1, json!({"active": true})),
            ev("command/done", 2, json!({"result": {"kind": "ok", "text": "Plan mode on."}})),
            ev("compaction/summary", 3, json!({})),
            ev("plan/mode", 4, json!({"active": false})),
        ];
        let chat = build(&events);
        assert!(!chat.plan_mode);
        assert_eq!(chat.turns.len(), 1);
        assert_eq!(
            chat.turns[0].steps,
            [
                Step::Notice { text: "Plan mode on.".into(), error: false },
                Step::Notice { text: "Compacted older conversation history.".into(), error: false },
            ]
        );
    }
}
