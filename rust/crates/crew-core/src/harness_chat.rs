//! A Harness session's events as the chat shows them, after DeepSeek Harness's own chat (MIT;
//! github.com/deepseek-ai/deepseek-harness, packages/client/ui-chat): each turn is what you said, the
//! steps the agent took (folded into one row that says what they were), the answer it ended with, and
//! how the turn ended. The same events come from the session's log (its history) and live from the
//! runtime, so one reader serves both.

use serde_json::Value;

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
            let text = said.join("\n\n");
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
            for turn in chat.turns.iter_mut().rev() {
                if let Some(Step::Tool { result, error, .. }) = turn.steps.iter_mut().rev().find(|s| matches!(s, Step::Tool { call_id, .. } if call_id == id)) {
                    *result = Some(text);
                    if failed {
                        *error = Some(if code.is_empty() { "ERROR".into() } else { code });
                    }
                    break;
                }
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
