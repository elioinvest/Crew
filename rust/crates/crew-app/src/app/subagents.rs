//! Sub-agents, after DeepSeek Harness's subagent plugin (MIT; github.com/deepseek-ai/deepseek-harness):
//! the delegation guidance a session starts with, so its agent splits work on its own; each settled
//! sub-agent's result delivered to the session that started it as a new message, which starts that
//! agent's next turn; the Sub-agents settings (depth, parallel limit, the models agents may pick);
//! and @-references to earlier sessions in the prompt box.

use std::collections::HashMap;

use crew_core::composer;
use crew_service::runs::{self, PublicRun};
use gpui_component::text::TextView;

use super::*;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum SubagentView {
    Run {
        run_id: String,
        parent_title: String,
    },
    Native {
        sub: crew_core::NativeSubagent,
        parent_title: String,
    },
}

/// How much of a result goes into the message itself; the rest is in a file it names.
const NOTICE_INLINE: usize = 6000;

/// The models offered in the Sub-agents settings, by CLI: (key as `cli/model`, name, detail).
type ModelRow = (String, String, String);

impl CrewApp {
    /// The delegation guidance, for this session only: Claude takes it as an added system prompt,
    /// Codex as developer instructions. Nothing is written to the user's own settings. Antigravity
    /// has no such option; its sessions still run sub-agents when one is @-mentioned.
    pub(super) fn add_delegation_guidance(&self, agent: &str, argv: &mut Vec<String>, pre: usize) {
        if runs::max_depth(&self.config) == 0 {
            return;
        }
        let text = runs::session_guidance(runs::max_parallel(&self.config));
        let at = (1 + pre).min(argv.len());
        match agent {
            "claude" if !argv.iter().any(|a| a.starts_with("--append-system-prompt")) => {
                let file = self.paths.data_dir.join("crew-subagent-guidance.md");
                if std::fs::write(&file, &text).is_ok() {
                    argv.splice(at..at, ["--append-system-prompt-file".to_string(), file.to_string_lossy().to_string()]);
                }
            }
            // A TOML literal string: the guidance has no quotes, apostrophes or line breaks.
            "codex" if !argv.iter().any(|a| a.contains("developer_instructions")) => {
                argv.splice(at..at, ["-c".to_string(), format!("developer_instructions='{text}'")]);
            }
            _ => {}
        }
    }

    /// Waits until the target PTY session is idle and its prompt box is empty,
    /// then types and submits `text` as its next turn.
    fn deliver_text_when_idle(&mut self, key: u64, text: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let ex = cx.background_executor().clone();
            // A turn can take a while: wait until it's over and nothing is typed in its prompt.
            for _ in 0..6 * 3600 {
                let state = this.update(cx, |app, cx| {
                    app.by_key(key).map(|o| {
                        let typing = composer::prompt_text(&o.view.read(cx).term.screen_text()).is_some_and(|p| !p.is_empty());
                        (o.exited, o.busy || typing)
                    })
                });
                match state {
                    Ok(Some((false, false))) => break,
                    Ok(Some((false, true))) => ex.timer(Duration::from_secs(1)).await,
                    _ => return,
                }
            }
            let _ = this.update(cx, |app, cx| app.queued(key, cx, text, true));
        })
        .detach();
    }

    /// A settled sub-agent's result goes to the session that started it, once that session is
    /// idle: typed in as its next message, so the agent picks the work up again.
    pub(super) fn deliver_subagent_result(&mut self, run: &PublicRun, cx: &mut Context<Self>) {
        if !run.notify || run.status == "running" || !self.delivered_runs.insert(run.id.clone()) {
            return;
        }
        let Some(key) = self.open.iter().find(|o| !o.exited && (o.launch_id == run.caller || o.id == run.caller)).map(|o| o.key) else { return };
        let text = self.subagent_notice(run);
        self.deliver_text_when_idle(key, text, cx);
    }

    /// Delivers a cross-CLI `crew team msg` directly into each targeted live PTY session
    /// (Lead and/or teammate child sessions) once idle, waking them up to respond.
    pub(super) fn on_team_message(&mut self, msg: crew_service::TeamMessageDelivery, cx: &mut Context<Self>) {
        let formatted = format!(
            "[Crew Team] Message from {} (to {}):\n\n{}\n\n(Reply with: crew team msg {} \"<reply>\")",
            msg.from,
            msg.to,
            msg.body.trim(),
            msg.from
        );
        let mut keys: Vec<u64> = Vec::new();
        let mut wake_runs: Vec<(u64, String, String)> = Vec::new();
        if msg.deliver_to_lead {
            if let Some(o) = self.open.iter().find(|o| !o.exited && (o.id == msg.root_id || o.launch_id == msg.root_id)) {
                keys.push(o.key);
            }
        }
        for rid in &msg.target_run_ids {
            if let Some(o) = self.open.iter().find(|o| !o.exited && o.child_run_id.as_deref() == Some(rid.as_str())) {
                if !keys.contains(&o.key) {
                    keys.push(o.key);
                }
                wake_runs.push((o.key, rid.clone(), o.agent.clone()));
            }
        }
        let preview: String = msg.body.trim().chars().take(80).collect();
        for (ckey, rid, cli) in wake_runs {
            self.service.reactivate_external_run(&rid, Some(preview.clone()), "Thinking…".into());
            self.watch_pty_run(ckey, rid, cli, true, cx);
        }
        for key in keys {
            self.deliver_text_when_idle(key, formatted.clone(), cx);
        }
        cx.notify();
    }

    fn subagent_notice(&self, run: &PublicRun) -> String {
        let secs = ((run.ended_at - run.started_at).max(0) as f64 / 1000.).round() as i64;
        let took = if secs < 60 { format!("{secs}s") } else { format!("{}m {}s", secs / 60, secs % 60) };
        let name = if run.name.is_empty() { &run.agent } else { &run.name };
        let (what, mut body) = match run.status.as_str() {
            "done" => ("finished", run.result.trim().to_string()),
            "stopped" => ("was stopped", run.result.trim().to_string()),
            _ => ("failed", format!("{}\n{}", run.error.trim(), run.result.trim()).trim().to_string()),
        };
        if body.chars().count() > NOTICE_INLINE {
            let dir = self.paths.data_dir.join("subagent-results");
            let file = dir.join(format!("{}.md", run.id));
            let saved = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&file, &body)).is_ok();
            body = body.chars().take(NOTICE_INLINE).collect();
            if saved {
                body.push_str(&format!("\n… (the full answer is in {})", file.display()));
            }
        }
        if body.is_empty() {
            body = "(no answer)".into();
        }
        format!("[Crew] Sub-agent {name} {what} ({took}). Its answer:\n\n{body}")
    }

    // ---------- settings ----------

    /// The lists the model choice offers, loaded when the Sub-agents page opens.
    pub(super) fn load_subagent_model_lists(&mut self, cx: &mut Context<Self>) {
        if self.codex_list.is_none() {
            self.fetch_codex_models(None, cx);
        }
        if self.agy_model_ids.is_none() && !self.agy_model_ids_loading {
            self.agy_model_ids_loading = true;
            let command = self.config.str("agyCommand").to_string();
            let work = cx.background_spawn(async move { crew_core::agy::model_ids(&command) });
            cx.spawn(async move |this, cx| {
                let list = work.await;
                let _ = this.update(cx, |app, cx| {
                    app.agy_model_ids_loading = false;
                    app.agy_model_ids = Some(list.unwrap_or_default());
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Every model the choice can offer, by group.
    fn subagent_model_groups(&self) -> Vec<(String, Vec<ModelRow>)> {
        let mut groups = Vec::new();
        if let Some(c) = &self.claude_catalog {
            let rows = c.models.iter().filter(|m| m.current).map(|m| (format!("claude/{}", m.slug), m.label.clone(), format!("Claude Code · {}", m.slug))).collect();
            groups.push(("Claude Code".to_string(), rows));
        }
        let codex = self.codex_list.as_ref().map_or(Vec::new(), |(_, l)| l.iter().map(|m| (format!("codex/{}", m.value), m.label.clone(), format!("Codex · {}", m.value))).collect());
        groups.push(("Codex".to_string(), codex));
        let agy = self.agy_model_ids.clone().unwrap_or_default().into_iter().map(|(id, label)| (format!("agy/{id}"), label, format!("Antigravity · {id}"))).collect();
        groups.push(("Antigravity".to_string(), agy));
        for p in &self.providers {
            let rows = p.models.iter().map(|m| (format!("provider:{}/{}", p.id, m.id), if m.name.is_empty() { m.id.clone() } else { m.name.clone() }, format!("{} · {}", p.name, m.id))).collect();
            groups.push((p.name.clone(), rows));
        }
        groups
    }

    fn set_subagent_number(&mut self, key: &str, value: i64, cx: &mut Context<Self>) {
        self.save_setting(key, json!(value));
        cx.notify();
    }

    fn flip_subagent_model(&mut self, key: &str, cx: &mut Context<Self>) {
        let mut list = self.config.list("subagentModels");
        match list.iter().position(|k| k == key) {
            Some(i) => {
                list.remove(i);
            }
            None => list.push(key.to_string()),
        }
        self.save_setting("subagentModels", json!(list));
        cx.notify();
    }

    fn stepper(&self, id: &'static str, value: i64, range: std::ops::RangeInclusive<i64>, key: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let (lo, hi) = (*range.start(), *range.end());
        let step = |sid: &'static str, label: &'static str, to: i64, enabled: bool| {
            div()
                .id(sid)
                .flex()
                .items_center()
                .justify_center()
                .size(px(30.))
                .rounded(px(7.))
                .text_size(px(16.))
                .text_color(if enabled { c.text } else { c.muted })
                .when(enabled, |d| d.cursor_pointer().hover(move |s| s.bg(c.hover)))
                .when(enabled, |d| d.on_click(cx.listener(move |app, _, _, cx| app.set_subagent_number(key, to, cx))))
                .child(label)
        };
        div()
            .id(id)
            .flex()
            .flex_none()
            .w(px(150.))
            .items_center()
            .justify_between()
            .gap(px(4.))
            .p(px(3.))
            .rounded(px(9.))
            .border_1()
            .border_color(c.border)
            .bg(c.card)
            .child(step(if key == "subagentMaxDepth" { "depth-less" } else { "parallel-less" }, "−", value - 1, value > lo))
            .child(div().min_w(px(36.)).flex().justify_center().text_size(px(14.)).child(value.to_string()))
            .child(step(if key == "subagentMaxDepth" { "depth-more" } else { "parallel-more" }, "+", value + 1, value < hi))
            .into_any_element()
    }

    /// The Sub-agents page's settings, as DeepSeek Harness lays them out: run limits, then model choice.
    pub(super) fn render_subagent_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let depth = runs::max_depth(&self.config);
        let parallel = runs::max_parallel(&self.config) as i64;
        let choice = self.config.raw().get("subagentModelChoice").and_then(Value::as_bool).unwrap_or(true);
        let chosen = self.config.list("subagentModels");
        let heading = |text: &'static str| div().pt(px(6.)).text_size(px(14.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(c.text).child(t(text));
        let field = |label: &'static str, hint: &'static str, control: AnyElement| {
            div()
                .flex()
                .flex_1()
                .min_w(px(0.))
                .flex_col()
                .gap(px(6.))
                .child(div().text_size(px(13.5)).text_color(c.text).child(t(label)))
                .child(control)
                .child(div().text_size(px(12.)).text_color(c.muted).child(t(hint)))
        };
        let groups: Vec<AnyElement> = self
            .subagent_model_groups()
            .into_iter()
            .map(|(group, rows)| {
                let empty = rows.is_empty();
                let loading = (group == "Codex" && self.codex_list_loading) || (group == "Antigravity" && self.agy_model_ids_loading);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().pt(px(6.)).pb(px(2.)).text_size(px(12.5)).text_color(c.muted).child(group))
                    .when(empty, |d| d.child(div().py(px(4.)).text_size(px(12.5)).text_color(c.muted).child(if loading { t("Loading models…") } else { t("No models found") })))
                    .children(rows.into_iter().map(|(key, label, detail)| {
                        let on = chosen.contains(&key);
                        let flip = key.clone();
                        div()
                            .id(SharedString::from(format!("subagent-model-{key}")))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .px(px(6.))
                            .py(px(5.))
                            .rounded(px(7.))
                            .cursor_pointer()
                            .hover(move |s| s.bg(c.hover))
                            .on_click(cx.listener(move |app, _, _, cx| app.flip_subagent_model(&flip, cx)))
                            .child(self.check_box(Some(on)))
                            .child(div().flex().flex_col().child(div().text_size(px(13.5)).text_color(c.text).child(label)).child(div().text_size(px(12.)).text_color(c.muted).child(detail)))
                            .into_any_element()
                    }))
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(heading("Run limits"))
            .child(
                div()
                    .flex()
                    .gap(px(20.))
                    .child(field("Maximum depth", "How many levels of sub-agents may start sub-agents. 1: only your session starts them; 0 turns sub-agents off.", self.stepper("subagent-depth", depth, 0..=4, "subagentMaxDepth", cx)))
                    .child(field("Parallel sub-agents", "Parallel limit for custom-model sub-agents. Safety caps: Claude max 2, Codex & Antigravity max 3.", self.stepper("subagent-parallel", parallel, 1..=32, "subagentMaxParallel", cx))),
            )
            .child(heading("Model selection"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w(px(0.))
                            .flex_col()
                            .gap(px(3.))
                            .child(div().text_size(px(13.5)).text_color(c.text).child(t("Let agents choose models for sub-agents")))
                            .child(div().text_size(px(12.)).text_color(c.muted).child(t("When on, an agent may pick any model ticked below for each sub-agent (crew subagent --model). When off, sub-agents use their CLI's default model."))),
                    )
                    .child(
                        div()
                            .id("subagent-model-choice")
                            .flex()
                            .flex_none()
                            .items_center()
                            .w(px(36.))
                            .h(px(20.))
                            .p(px(2.))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(if choice { c.primary } else { c.border })
                            .when(choice, |d| d.justify_end())
                            .on_click(cx.listener(move |app, _, _, cx| {
                                app.save_setting("subagentModelChoice", json!(!choice));
                                cx.notify();
                            }))
                            .child(div().size(px(16.)).rounded_full().bg(gpui::white())),
                    ),
            )
            .when(choice, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(c.border)
                        .bg(c.card)
                        .children(groups),
                )
                .when(chosen.is_empty(), |d| d.child(div().text_size(px(12.5)).text_color(gpui::rgb(0xd93d42)).child(t("Tick at least one model, or agents have none to choose."))))
            })
            .into_any_element()
    }

    // ---------- @ earlier sessions ----------

    /// Earlier sessions matching what's typed after @, newest first, this project's before others.
    pub(super) fn session_suggestions(&mut self, query: &str, cwd: &Path) -> Vec<composer_tools::SuggestItem> {
        let query = query.to_lowercase();
        let here = folder_text(cwd);
        let mut found: Vec<(&Project, &Session)> = self
            .projects
            .iter()
            .flat_map(|p| p.sessions.iter().map(move |s| (p, s)))
            .filter(|(_, s)| s.title.as_deref().is_some_and(|t| query.is_empty() || t.to_lowercase().contains(&query)))
            .collect();
        found.sort_by(|a, b| (folder_text(&b.0.path) == here).cmp(&(folder_text(&a.0.path) == here)).then(b.1.mtime.total_cmp(&a.1.mtime)));
        let mut refs = HashMap::new();
        let items = found
            .into_iter()
            .take(6)
            .map(|(p, s)| {
                let title = s.title.clone().unwrap_or_default();
                let token = format!("@{title}");
                refs.insert(token.clone(), (title.clone(), transcript_of(&self.paths, s)));
                composer_tools::SuggestItem::session(s.provider.as_ref().map_or_else(|| s.agent.clone(), |id| format!("provider:{id}")), title, format!("{} · {}", t("Session"), p.name), token)
            })
            .collect();
        self.session_refs.extend(refs);
        items
    }

    /// `@<session title>` references picked after @ are quoted, and the message says where each
    /// session's transcript is. Longer titles first, so one that starts another isn't taken for it.
    pub(super) fn expand_session_refs(&self, text: &str) -> String {
        let mut out = text.to_string();
        let mut notes = Vec::new();
        let mut refs: Vec<(&String, &(String, PathBuf))> = self.session_refs.iter().collect();
        refs.sort_by_key(|(token, _)| std::cmp::Reverse(token.len()));
        for (token, (title, file)) in refs {
            if out.contains(token.as_str()) {
                out = out.replace(token.as_str(), &format!("@\"{title}\""));
                notes.push(format!("\"{title}\": {}", file.display()));
            }
        }
        if notes.is_empty() {
            return out;
        }
        format!("{out}\n\n(Crew: the earlier sessions mentioned above, with their transcripts as JSON Lines you can read: {}.)", notes.join("; "))
    }

    // ---------- sidebar nested sub-agent tree & live viewer ----------

    pub(super) fn record_child_session(&mut self, agent: &str, id: &str, parent_id: &str) {
        let key = Self::session_key(agent, id);
        let mut map = self
            .config
            .raw()
            .get("childSessions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if map.get(&key).and_then(Value::as_str) == Some(parent_id) {
            return;
        }
        map.insert(key, Value::String(parent_id.to_string()));
        self.save_setting("childSessions", Value::Object(map));
    }

    pub(super) fn is_child_session(&self, agent: &str, id: &str) -> bool {
        if self.open.iter().any(|o| o.agent == agent && o.id == id && o.child_parent_id.is_some()) {
            return true;
        }
        let key = Self::session_key(agent, id);
        self.config
            .raw()
            .get("childSessions")
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(&key))
    }

    /// Spawns a cross-CLI sub-agent (Claude / Codex / Antigravity) inside a normal interactive PTY
    /// session instead of headless `-p` / `exec`, keeping it nested under its parent in the sidebar.
    pub(super) fn on_spawn_pty_run(
        &mut self,
        req: crew_service::runs::PtyRunRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (id, resume) = match req.resume_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(sid) => (sid.to_string(), true),
            None => (uuid::Uuid::new_v4().to_string(), false),
        };
        let cwd = PathBuf::from(&req.cwd);
        let initial_task = (!req.task.trim().is_empty()).then_some(req.task.as_str());
        let mut argv = agents::agent_argv(&self.config, &self.paths, &req.cli, &id, resume, initial_task);
        if !req.model.is_empty() && !argv.is_empty() {
            let flag = if req.cli == "codex" { "-m" } else { "--model" };
            argv.splice(1..1, [flag.to_string(), req.model.clone()]);
        }
        if !req.effort.is_empty() && req.cli != "codex" && !argv.is_empty() {
            argv.splice(1..1, ["--effort".to_string(), req.effort.clone()]);
        }
        let launch = agents::shell_command(&argv);
        if req.cli == "codex" {
            self.service.write_codex_rules();
        }
        let is_scheduled = req.caller.starts_with("schedule:");
        let mut session_env = if is_scheduled {
            self.service.session_env(env::clean_env(), &id, &req.cli)
        } else {
            self.service.session_env(env::clean_env(), &format!("run:{}", req.run_id), &req.cli)
        };
        session_env.insert("CREW_RUN_ID".into(), req.run_id.clone());
        let mut environment: Vec<(String, String)> = session_env.into_iter().collect();
        environment.extend(launch.env);
        let command = Command {
            program: launch.program,
            args: launch.args,
            cwd: Some(agents::work_dir(Some(&cwd), &self.paths)),
            env: environment,
            replace_env: true,
        };
        let term = match Terminal::spawn(&command, 100, 32, self.palette.clone()) {
            Ok(t) => Arc::new(t),
            Err(e) => {
                self.service.finish_external_run(&req.run_id, "failed", None, Some(e.to_string()));
                return;
            }
        };
        let (palette, size) = (self.palette.clone(), self.config.f32("fontSize", 14.));
        let view = cx.new(|cx| TerminalView::new(term, palette, size, &req.cli, cx));
        let key = self.next_key;
        self.next_key += 1;
        cx.subscribe_in(&view, window, move |app, _, event, window, cx| {
            match event {
                TerminalEvent::Busy(busy) => {
                    if let Some(o) = app.open.iter_mut().find(|o| o.key == key) {
                        o.busy = *busy;
                        cx.notify();
                    }
                }
                TerminalEvent::Exited => {
                    if let Some(o) = app.open.iter_mut().find(|o| o.key == key) {
                        o.exited = true;
                        o.busy = false;
                        cx.notify();
                    }
                }
                TerminalEvent::Restart => {
                    app.show(key, window, cx);
                    app.restart_active(window, cx);
                }
                _ => {}
            }
        })
        .detach();
        let chat = chat_view::ChatState::new(!self.chat_by_default());
        self.open.push(OpenSession {
            key,
            chat,
            launch_id: id.clone(),
            id: id.clone(),
            agent: req.cli.clone(),
            cwd,
            title: Some(req.name.clone()),
            view,
            started: SystemTime::now(),
            on_disk: false,
            exited: false,
            busy: false,
            sent_images: Vec::new(),
            child_run_id: Some(req.run_id.clone()),
            child_parent_id: (!is_scheduled).then(|| req.caller.clone()),
            provider: None,
            draft: String::new(),
            worktree: None,
            chips: Default::default(),
            attachments: Vec::new(),
        });
        if !is_scheduled {
            self.record_child_session(&req.cli, &id, &req.caller);
        }
        if req.cli == "claude" || resume {
            self.service.set_run_session(&req.run_id, id.clone());
        }
        if initial_task.is_none() {
            // Opened directly by clicking a persisted offline member: show its resumed session immediately.
            self.service.finish_external_run(&req.run_id, "done", None, None);
            self.show(key, window, cx);
        } else {
            self.watch_pty_run(key, req.run_id, req.cli, false, cx);
        }
        cx.notify();
    }

    fn watch_pty_run(&self, key: u64, run_id: String, cli: String, is_followup: bool, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let ex = cx.background_executor().clone();
            let mut saw_busy = false;
            let mut saw_growth = false;
            let mut idle_ticks = 0u32;
            let mut last_file_len: Option<u64> = if is_followup { None } else { Some(0) };
            for tick in 0..1800u32 {
                ex.timer(Duration::from_secs(1)).await;
                let snap = this.update(cx, |app, cx| {
                    let status_now = app
                        .service
                        .list_runs()
                        .iter()
                        .find(|r| r.id == run_id)
                        .map(|r| r.status.clone());
                    match status_now.as_deref() {
                        Some("running") => {}
                        Some("stopped") => {
                            if let Some(o) = app.open.iter().find(|o| o.key == key) {
                                o.view.read(cx).term.kill();
                            }
                            return None;
                        }
                        _ => return None,
                    }
                    let o = app.open.iter().find(|o| o.key == key)?;
                    if o.on_disk && !o.id.is_empty() {
                        app.service.set_run_session(&run_id, o.id.clone());
                    }
                    let screen = o.view.read(cx).term.screen_text();
                    let status = agents::status_line(&screen);
                    if let Some(st) = status {
                        app.service.set_run_activity(&run_id, st);
                    }
                    Some((o.id.clone(), o.busy, o.exited, o.on_disk))
                });
                let Ok(Some((sid, busy, exited, on_disk))) = snap else { return };
                if busy {
                    saw_busy = true;
                    idle_ticks = 0;
                    continue;
                }
                let (file_len, answer) = if on_disk || cli == "claude" {
                    let p = paths.clone();
                    let (s, a) = (sid.clone(), cli.clone());
                    ex.spawn(async move {
                        let homes = providers::homes(&p);
                        let file = crew_core::transcript::file_of(&p, &homes, &s, &a)?;
                        let len = std::fs::metadata(&file).map_or(0, |m| m.len());
                        let mut f = crew_core::transcript::Follower::new(&file, &a);
                        let items = f.read();
                        let ans = items
                            .iter()
                            .rev()
                            .find(|it| it.get("role").and_then(Value::as_str) == Some("assistant"))
                            .and_then(|it| it.get("text").and_then(Value::as_str))
                            .map(str::to_string)
                            .unwrap_or_default();
                        Some((len, ans))
                    })
                    .await
                    .unwrap_or((0, String::new()))
                } else {
                    (0, String::new())
                };
                match last_file_len {
                    None => {
                        last_file_len = Some(file_len);
                        continue;
                    }
                    Some(prev) if file_len > prev => {
                        last_file_len = Some(file_len);
                        saw_growth = true;
                        idle_ticks = 0;
                        continue;
                    }
                    _ => {}
                }
                let turn_started = if is_followup {
                    saw_busy || saw_growth
                } else {
                    saw_busy || !answer.trim().is_empty()
                };
                if turn_started {
                    idle_ticks += 1;
                }
                // Wait 5 consecutive quiet seconds with no transcript growth so Codex commentary
                // before tool calls is never mistaken for the final answer.
                if exited || (turn_started && idle_ticks >= 5 && !answer.trim().is_empty()) || (saw_busy && idle_ticks >= 10 && tick > 12) {
                    let final_text = if answer.trim().is_empty() {
                        "(no answer)".to_string()
                    } else {
                        answer
                    };
                    let _ = this.update(cx, |app, cx| {
                        app.service.finish_external_run(&run_id, "done", Some(final_text), None);
                        cx.notify();
                    });
                    return;
                }
            }
        })
        .detach();
    }

    pub(super) fn dismiss_subagent(&mut self, key: String, stop_run_id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(rid) = stop_run_id {
            self.service.stop_run(&rid);
            if let Some(child_key) = self.open.iter().find(|o| o.child_run_id.as_deref() == Some(rid.as_str())).map(|o| o.key) {
                self.close_session(child_key, window, cx);
            }
        }
        let mut hidden = self.config.list("dismissedSubagents");
        if !hidden.contains(&key) {
            hidden.push(key.clone());
            self.save_setting("dismissedSubagents", json!(hidden));
        }
        if let Some(view) = &self.viewing_subagent {
            let matches_view = match view {
                SubagentView::Run { run_id, .. } => format!("run:{run_id}") == key,
                SubagentView::Native { sub, .. } => format!("native:{}:{}", sub.agent, sub.id) == key,
            };
            if matches_view {
                self.viewing_subagent = None;
            }
        }
        cx.notify();
    }

    /// Indented sub-agent rows shown directly under their parent session card in the sidebar,
    /// with a fold/unfold header and per-row close (`×`) button.
    pub(super) fn render_subagent_tree_rows(&self, parent: &Session, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let c = self.colors;
        let parent_title = parent.title.clone().unwrap_or_else(|| parent.id.clone());
        let dismissed = self.config.list("dismissedSubagents");
        let launch_id = self
            .open
            .iter()
            .find(|o| o.id == parent.id && o.agent == parent.agent)
            .map(|o| o.launch_id.as_str());
        let mut items: Vec<(AnyElement, bool)> = Vec::new();

        // 1. crew-service sub-agent runs belonging to this parent session.
        let runs = self.service.list_runs();
        for run in runs.iter().filter(|r| {
            !r.caller.starts_with("schedule:")
                && (r.caller == parent.id || launch_id.is_some_and(|l| r.caller == l))
                && !dismissed.contains(&format!("run:{}", r.id))
        }) {
            let child_open_key = self
                .open
                .iter()
                .find(|o| o.child_run_id.as_deref() == Some(run.id.as_str()))
                .map(|o| o.key);
            let active = matches!(
                self.viewing_subagent.as_ref(),
                Some(SubagentView::Run { run_id, .. }) if run_id == &run.id
            ) || child_open_key.is_some_and(|k| self.layout.focused_session() == Some(k) && self.viewing_subagent.is_none());
            let running = run.status == "running";
            let failed = run.status == "failed";
            let label = if run.name.is_empty() {
                if run.agent.is_empty() { run.cli.clone() } else { run.agent.clone() }
            } else {
                run.name.clone()
            };
            let cli_tag = match run.cli.as_str() {
                "codex" => "Codex",
                "agy" => "Antigravity",
                "claude" => "Claude",
                s if s.starts_with("provider:") => "Custom",
                other => other,
            }
            .to_string();
            let (rid, ptitle) = (run.id.clone(), parent_title.clone());
            let dismiss_key = format!("run:{}", run.id);
            let stop_id = running.then(|| run.id.clone());
            let row_group = SharedString::from(format!("sub-run-grp-{}", run.id));
            items.push((
                div()
                    .id(SharedString::from(format!("sub-run-{}", run.id)))
                    .group(row_group.clone())
                    .ml(px(14.))
                    .pl(px(8.))
                    .pr(px(6.))
                    .py(px(5.))
                    .my(px(1.))
                    .rounded(px(8.))
                    .border_l_1()
                    .border_color(if active { c.accent } else { c.border })
                    .cursor_pointer()
                    .when(active, |d| d.bg(c.card))
                    .when(!active, |d| d.hover(move |s| s.bg(c.hover)))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        if let Some(ckey) = child_open_key {
                            app.show(ckey, window, cx);
                        } else {
                            app.tool_page = None;
                            app.viewing_subagent = Some(SubagentView::Run {
                                run_id: rid.clone(),
                                parent_title: ptitle.clone(),
                            });
                            cx.notify();
                        }
                    }))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .map(|d| {
                        if running {
                            d.child(Spinner::new().color(c.accent).xsmall())
                        } else if failed {
                            d.child(div().flex_none().size(px(6.)).rounded_full().bg(gpui::rgb(0xd93d42)))
                        } else if run.status == "done" {
                            d.child(div().flex_none().size(px(6.)).rounded_full().bg(c.running))
                        } else {
                            d.child(div().flex_none().size(px(6.)).rounded_full().bg(c.muted))
                        }
                    })
                    .child(div().flex_1().min_w(px(0.)).truncate().text_color(c.text).child(label))
                    .child(
                        div()
                            .flex_none()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(c.hover)
                            .text_size(px(10.5))
                            .text_color(c.muted)
                            .group_hover(row_group.clone(), |s| s.invisible())
                            .child(cli_tag),
                    )
                    .child(
                        div()
                            .flex_none()
                            .opacity(0.)
                            .group_hover(row_group, |s| s.opacity(1.))
                            .child(
                                self.row_button(
                                    SharedString::from(format!("sub-run-close-{}", run.id)),
                                    IconName::Close,
                                )
                                .p(px(2.))
                                .on_click(cx.listener(move |app, _, window, cx| {
                                    cx.stop_propagation();
                                    app.dismiss_subagent(dismiss_key.clone(), stop_id.clone(), window, cx);
                                })),
                            ),
                    )
                    .into_any_element(),
                running,
            ));
        }

        // 2. Native sub-agents spawned directly by Claude Code, Codex, Antigravity or Harness.
        for sub in self.native_subagents.iter().filter(|ch| {
            ch.parent_id == parent.id
                && ch.agent == parent.agent
                && !dismissed.contains(&format!("native:{}:{}", ch.agent, ch.id))
        }) {
            let active_view = matches!(
                self.viewing_subagent.as_ref(),
                Some(SubagentView::Native { sub: cur, .. }) if cur.id == sub.id && cur.agent == sub.agent
            );
            let title = if sub.title.trim().is_empty() {
                t("Sub-agent session").to_string()
            } else {
                sub.title.clone()
            };
            let agent_tag = match sub.agent.as_str() {
                "codex" => "Codex",
                "agy" => "Antigravity",
                "claude" => "Claude",
                _ => "Custom",
            };
            let (sub_clone, ptitle) = (sub.clone(), parent_title.clone());
            let dismiss_key = format!("native:{}:{}", sub.agent, sub.id);
            let row_group = SharedString::from(format!("sub-nat-grp-{}-{}", sub.agent, sub.id));
            items.push((
                div()
                    .id(SharedString::from(format!("sub-native-{}-{}", sub.agent, sub.id)))
                    .group(row_group.clone())
                    .ml(px(14.))
                    .pl(px(8.))
                    .pr(px(6.))
                    .py(px(5.))
                    .my(px(1.))
                    .rounded(px(8.))
                    .border_l_1()
                    .border_color(if active_view { c.accent } else { c.border })
                    .cursor_pointer()
                    .when(active_view, |d| d.bg(c.card))
                    .when(!active_view, |d| d.hover(move |s| s.bg(c.hover)))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        app.tool_page = None;
                        app.viewing_subagent = Some(SubagentView::Native {
                            sub: sub_clone.clone(),
                            parent_title: ptitle.clone(),
                        });
                        cx.notify();
                    }))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .map(|d| {
                        if sub.active {
                            d.child(Spinner::new().color(c.accent).xsmall())
                        } else {
                            d.child(div().flex_none().size(px(6.)).rounded_full().bg(c.running))
                        }
                    })
                    .child(div().flex_1().min_w(px(0.)).truncate().text_color(c.text).child(title))
                    .child(
                        div()
                            .flex_none()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(c.hover)
                            .text_size(px(10.5))
                            .text_color(c.muted)
                            .group_hover(row_group.clone(), |s| s.invisible())
                            .child(agent_tag),
                    )
                    .child(
                        div()
                            .flex_none()
                            .opacity(0.)
                            .group_hover(row_group, |s| s.opacity(1.))
                            .child(
                                self.row_button(
                                    SharedString::from(format!("sub-nat-close-{}-{}", sub.agent, sub.id)),
                                    IconName::Close,
                                )
                                .p(px(2.))
                                .on_click(cx.listener(move |app, _, window, cx| {
                                    cx.stop_propagation();
                                    app.dismiss_subagent(dismiss_key.clone(), None, window, cx);
                                })),
                            ),
                    )
                    .into_any_element(),
                sub.active,
            ));
        }
        if items.is_empty() {
            return Vec::new();
        }
        let count = items.len();
        let any_active = items.iter().any(|(_, a)| *a);
        let tree_key = format!("{}:{}", parent.agent, parent.id);
        let expanded = any_active || self.subagent_tree_open.contains(&tree_key);
        let label = if crate::i18n::zh() {
            format!("{count} 个子智能体")
        } else if count == 1 {
            "1 sub-agent".to_string()
        } else {
            format!("{count} sub-agents")
        };
        let mut out = vec![
            div()
                .id(SharedString::from(format!("sub-tree-toggle-{}", tree_key)))
                .ml(px(14.))
                .px(px(8.))
                .py(px(3.))
                .rounded(px(6.))
                .cursor_pointer()
                .text_size(px(11.5))
                .text_color(c.muted)
                .hover(move |s| s.bg(c.hover).text_color(c.text))
                .on_click(cx.listener(move |app, _, _, cx| {
                    if !app.subagent_tree_open.remove(&tree_key) {
                        app.subagent_tree_open.insert(tree_key.clone());
                    }
                    cx.notify();
                }))
                .flex()
                .items_center()
                .gap(px(5.))
                .child(Icon::new(if expanded { IconName::ChevronDown } else { IconName::ChevronRight }).size(px(12.)))
                .when(any_active, |d| d.child(Spinner::new().color(c.accent).xsmall()))
                .child(label)
                .into_any_element(),
        ];
        if expanded {
            out.extend(items.into_iter().map(|(el, _)| el));
        }
        out
    }

    /// Full read-only live conversation view for a sub-agent (with parent breadcrumb + bottom bar),
    /// matching DeepSeek Harness's `SubagentHeaderLineage` and `SubagentReadOnlyComposer`.
    pub(super) fn render_subagent_view(&self, view: &SubagentView, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let size = self.config.f32("fontSize", 14.);
        let (parent_title, sub_title, badge, running, stop_run_id, body_items) = match view {
            SubagentView::Run { run_id, parent_title } => {
                let runs = self.service.list_runs();
                let run = runs.iter().find(|r| r.id == *run_id);
                let Some(run) = run else {
                    return div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size_full()
                        .text_color(c.muted)
                        .child(t("No transcript output yet."))
                        .into_any_element();
                };
                let name = if run.name.is_empty() { run.agent.clone() } else { run.name.clone() };
                let running = run.status == "running";
                let mut rows: Vec<AnyElement> = Vec::new();
                // User task prompt bubble.
                if !run.task.trim().is_empty() {
                    rows.push(
                        div()
                            .flex()
                            .justify_end()
                            .pt(px(12.))
                            .pb(px(8.))
                            .child(
                                div()
                                    .max_w(relative(0.75))
                                    .px(px(14.))
                                    .py(px(9.))
                                    .rounded(px(14.))
                                    .bg(c.accent.opacity(0.09))
                                    .text_size(px(size))
                                    .text_color(c.text)
                                    .child(TextView::markdown(SharedString::from(format!("sub-task-{}", run.id)), run.task.clone()).selectable(true)),
                            )
                            .into_any_element(),
                    );
                }
                // Try reading full transcript if the CLI wrote a session file.
                let mut rendered_transcript = false;
                if let Some(sid) = run.session_id.as_deref().filter(|s| !s.is_empty()) {
                    let homes = providers::homes(&self.paths);
                    if let Some(file) = crew_core::transcript::file_of(&self.paths, &homes, sid, &run.cli) {
                        let mut f = crew_core::transcript::Follower::new(&file, &run.cli);
                        let items = f.read();
                        if !items.is_empty() {
                            rendered_transcript = true;
                            for (idx, it) in items.iter().enumerate() {
                                let role = it.get("role").and_then(Value::as_str).unwrap_or("");
                                let txt = it.get("text").and_then(Value::as_str).unwrap_or("");
                                if txt.trim().is_empty() {
                                    continue;
                                }
                                match role {
                                    "assistant" => rows.push(
                                        div()
                                            .pt(px(8.))
                                            .pb(px(8.))
                                            .text_size(px(size + 0.5))
                                            .text_color(c.text)
                                            .child(TextView::markdown(SharedString::from(format!("sub-a-{}-{idx}", run.id)), txt.to_string()).selectable(true))
                                            .into_any_element(),
                                    ),
                                    "tool" | "thinking" => {
                                        let tool_name = it.get("name").and_then(Value::as_str).unwrap_or("Thinking");
                                        rows.push(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(8.))
                                                .py(px(3.))
                                                .text_size(px(12.5))
                                                .text_color(c.muted)
                                                .child(div().flex_none().font_weight(gpui::FontWeight::MEDIUM).text_color(c.text).child(tool_name.to_string()))
                                                .child(div().min_w(px(0.)).truncate().child(txt.lines().next().unwrap_or("").to_string()))
                                                .into_any_element(),
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                if !rendered_transcript {
                    if running {
                        rows.push(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .py(px(10.))
                                .text_size(px(13.))
                                .text_color(c.muted)
                                .child(Spinner::new().color(c.accent).xsmall())
                                .child(run.activity.clone())
                                .into_any_element(),
                        );
                    }
                    if !run.result.trim().is_empty() {
                        rows.push(
                            div()
                                .pt(px(8.))
                                .pb(px(12.))
                                .text_size(px(size + 0.5))
                                .text_color(c.text)
                                .child(TextView::markdown(SharedString::from(format!("sub-res-{}", run.id)), run.result.clone()).selectable(true))
                                .into_any_element(),
                        );
                    }
                    if !run.error.trim().is_empty() {
                        rows.push(
                            div()
                                .py(px(6.))
                                .text_size(px(13.))
                                .text_color(gpui::rgb(0xd93d42))
                                .child(run.error.clone())
                                .into_any_element(),
                        );
                    }
                }
                (
                    parent_title.clone(),
                    name,
                    run.cli.clone(),
                    running,
                    running.then(|| run.id.clone()),
                    rows,
                )
            }
            SubagentView::Native { sub, parent_title } => {
                let mut rows: Vec<AnyElement> = Vec::new();
                if sub.agent == crew_core::harness::AGENT {
                    let events = crew_core::harness::read_events(&sub.file);
                    let chat = crew_core::harness_chat::build(&events);
                    for (ti, turn) in chat.turns.iter().enumerate() {
                        if let Some(u) = &turn.user {
                            if !u.text.trim().is_empty() {
                                rows.push(
                                    div()
                                        .flex()
                                        .justify_end()
                                        .pt(px(12.))
                                        .pb(px(6.))
                                        .child(
                                            div()
                                                .max_w(relative(0.75))
                                                .px(px(14.))
                                                .py(px(9.))
                                                .rounded(px(14.))
                                                .bg(c.accent.opacity(0.09))
                                                .text_size(px(size))
                                                .text_color(c.text)
                                                .child(TextView::markdown(SharedString::from(format!("sub-n-u-{}-{ti}", sub.id)), u.text.clone()).selectable(true)),
                                        )
                                        .into_any_element(),
                                );
                            }
                        }
                        if !turn.answer.trim().is_empty() {
                            rows.push(
                                div()
                                    .pt(px(8.))
                                    .pb(px(12.))
                                    .text_size(px(size + 0.5))
                                    .text_color(c.text)
                                    .child(TextView::markdown(SharedString::from(format!("sub-n-a-{}-{ti}", sub.id)), turn.answer.clone()).selectable(true))
                                    .into_any_element(),
                            );
                        }
                    }
                } else if sub.file.is_file() {
                    let mut f = crew_core::transcript::Follower::new(&sub.file, &sub.agent);
                    let items = f.read();
                    for (idx, it) in items.iter().enumerate() {
                        let role = it.get("role").and_then(Value::as_str).unwrap_or("");
                        let txt = it.get("text").and_then(Value::as_str).unwrap_or("");
                        if txt.trim().is_empty() {
                            continue;
                        }
                        match role {
                            "user" => rows.push(
                                div()
                                    .flex()
                                    .justify_end()
                                    .pt(px(12.))
                                    .pb(px(6.))
                                    .child(
                                        div()
                                            .max_w(relative(0.75))
                                            .px(px(14.))
                                            .py(px(9.))
                                            .rounded(px(14.))
                                            .bg(c.accent.opacity(0.09))
                                            .text_size(px(size))
                                            .text_color(c.text)
                                            .child(TextView::markdown(SharedString::from(format!("sub-nu-{}-{idx}", sub.id)), txt.to_string()).selectable(true)),
                                    )
                                    .into_any_element(),
                            ),
                            "assistant" => rows.push(
                                div()
                                    .pt(px(8.))
                                    .pb(px(10.))
                                    .text_size(px(size + 0.5))
                                    .text_color(c.text)
                                    .child(TextView::markdown(SharedString::from(format!("sub-na-{}-{idx}", sub.id)), txt.to_string()).selectable(true))
                                    .into_any_element(),
                            ),
                            "tool" | "thinking" => {
                                let tool_name = it.get("name").and_then(Value::as_str).unwrap_or("Thinking");
                                rows.push(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .py(px(3.))
                                        .text_size(px(12.5))
                                        .text_color(c.muted)
                                        .child(div().flex_none().font_weight(gpui::FontWeight::MEDIUM).text_color(c.text).child(tool_name.to_string()))
                                        .child(div().min_w(px(0.)).truncate().child(txt.lines().next().unwrap_or("").to_string()))
                                        .into_any_element(),
                                );
                            }
                            _ => {}
                        }
                    }
                }
                if rows.is_empty() {
                    rows.push(div().py(px(40.)).flex().justify_center().text_color(c.muted).child(t("No transcript output yet.")).into_any_element());
                }
                let badge = match sub.agent.as_str() {
                    "codex" => "Codex".to_string(),
                    "agy" => "Antigravity".to_string(),
                    "claude" => "Claude".to_string(),
                    _ => t("Custom model").to_string(),
                };
                let is_active = self.native_subagents.iter().find(|s| s.id == sub.id && s.agent == sub.agent).is_some_and(|s| s.active);
                (parent_title.clone(), sub.title.clone(), badge, is_active, None, rows)
            }
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(c.main_bg)
            // Top lineage breadcrumb bar.
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_none()
                    .gap(px(8.))
                    .h(px(40.))
                    .px(px(16.))
                    .border_b_1()
                    .border_color(c.border)
                    .text_size(px(13.))
                    .child(
                        div()
                            .id("subagent-back-parent")
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .px(px(6.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .text_color(c.muted)
                            .hover(move |s| s.bg(c.hover).text_color(c.text))
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.viewing_subagent = None;
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::ChevronLeft).size(px(14.)))
                            .child(div().max_w(px(220.)).truncate().child(parent_title)),
                    )
                    .child(div().text_color(c.muted).child("/"))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).text_color(c.text).truncate().child(sub_title))
                    .child(
                        div()
                            .flex_none()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(5.))
                            .bg(c.hover)
                            .text_size(px(11.5))
                            .text_color(c.muted)
                            .child(badge),
                    )
                    .child(div().flex_1()),
            )
            // Scrollable conversation body.
            .child(
                div()
                    .id("subagent-view-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(900.))
                            .mx_auto()
                            .px(px(24.))
                            .py(px(16.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .children(body_items),
                    ),
            )
            // Bottom read-only bar (matching DeepSeek Harness SubagentReadOnlyComposer).
            .child(
                div()
                    .flex_none()
                    .w_full()
                    .max_w(px(900.))
                    .mx_auto()
                    .px(px(24.))
                    .pb(px(14.))
                    .pt(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .px(px(14.))
                            .py(px(10.))
                            .rounded(px(12.))
                            .bg(c.card)
                            .border_1()
                            .border_color(c.border)
                            .text_size(px(12.5))
                            .text_color(c.muted)
                            .when(running, |d| d.child(Spinner::new().color(c.accent).xsmall()))
                            .child(div().flex_1().child(if running {
                                if matches!(view, SubagentView::Native { .. }) {
                                    t("Native sub-agent is active…")
                                } else {
                                    t("Sub-agent is running in the background…")
                                }
                            } else if matches!(view, SubagentView::Native { .. }) {
                                t("Native sub-agent read-only view (spawned and managed natively by the parent session).")
                            } else {
                                t("Sub-agent read-only view (results are delivered back to the parent session automatically).")
                            }))
                            .when_some(stop_run_id, |d, rid| {
                                d.child(
                                    self.button("subagent-stop-run", t("Stop"), false)
                                        .on_click(cx.listener(move |app, _, _, cx| {
                                            app.service.stop_run(&rid);
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                self.button("subagent-return-parent", t("Back to parent session"), false)
                                    .on_click(cx.listener(|app, _, _, cx| {
                                        app.viewing_subagent = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }
}

/// Where a session's conversation is on disk: Antigravity keeps it beside its brain folder.
fn transcript_of(paths: &Paths, s: &Session) -> PathBuf {
    if s.agent == "agy" {
        let file = paths.home.join(".gemini").join("antigravity-cli").join("brain").join(&s.id).join(".system_generated").join("logs").join("transcript.jsonl");
        if file.exists() {
            return file;
        }
    }
    s.file.clone()
}
