use crew_core::schedules::{self, ScheduledTask, TaskSource, TaskStatus};
use gpui::{Div, Stateful};

use super::overlays::{ToastKind, entry};
use super::settings_page::Section;
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolPage {
    Tools,
    Tasks,
    Agents,
}

impl ToolPage {
    pub(super) fn title(self) -> &'static str {
        t(match self {
            Self::Tools => "Plugins",
            Self::Tasks => "Automated tasks",
            Self::Agents => "Subagents",
        })
    }
}

pub(super) struct ScheduleDraft {
    name: Entity<InputState>,
    schedule: Entity<InputState>,
    cwd: Entity<InputState>,
    prompt: Entity<TextareaState>,
    agent: String,
}

impl CrewApp {
    pub(super) fn render_tool_navigation(&self, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let active_count = self
            .schedules
            .iter()
            .filter(|s| s.status == TaskStatus::Active)
            .count()
            + self
                .service
                .list_runs()
                .iter()
                .filter(|r| r.status == "running")
                .count();
        let button = |id, icon: Icon, label, selected| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(32.))
                .px(px(10.))
                .rounded(px(8.))
                .cursor_pointer()
                .text_size(px(13.5))
                .text_color(c.text)
                .when(selected, |d| d.bg(c.hover))
                .hover(move |d| d.bg(c.hover))
                .child(icon.size(px(15.)))
                .child(label)
        };
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(3.))
            .pb(px(9.))
            .child(
                button(
                    "nav-new-session",
                    Icon::empty().path(assets::SQUARE_PEN),
                    t("New session"),
                    false,
                )
                .justify_center()
                .mb(px(6.))
                .bg(c.card)
                .border_1()
                .border_color(c.border)
                .hover(move |d| d.bg(c.hover))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|app, e: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        let items = app.new_session_entries(&app.default_folder());
                        app.open_menu(e.position, items, cx);
                    }),
                ),
            )
            .child(
                button(
                    "nav-tools",
                    Icon::empty().path(assets::PLUG),
                    ToolPage::Tools.title(),
                    matches!(self.tool_page, Some(ToolPage::Tools | ToolPage::Agents)),
                )
                .on_click(
                    cx.listener(|app, _, window, cx| {
                        app.show_tool_page(ToolPage::Tools, window, cx)
                    }),
                ),
            )
            .child(
                button(
                    "nav-tasks",
                    Icon::empty().path(assets::TIMER),
                    ToolPage::Tasks.title(),
                    self.tool_page == Some(ToolPage::Tasks),
                )
                .when(active_count > 0, |d| {
                    d.child(div().flex_1()).child(
                        div()
                            .flex_none()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(99.))
                            .bg(c.accent.opacity(0.14))
                            .text_size(px(11.))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(c.accent)
                            .child(active_count.to_string()),
                    )
                })
                .on_click(
                    cx.listener(|app, _, window, cx| {
                        app.show_tool_page(ToolPage::Tasks, window, cx)
                    }),
                ),
            )
            .into_any_element()
    }

    fn show_tool_page(&mut self, page: ToolPage, window: &mut Window, cx: &mut Context<Self>) {
        if page == ToolPage::Agents {
            self.load_subagent_model_lists(cx);
        }
        if page == ToolPage::Tasks {
            self.reload_schedules();
        }
        self.tool_page = Some(page);
        window.focus(&self.root_focus, cx);
        cx.notify();
    }

    pub(super) fn leave_tool_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tool_page = None;
        if let Some(key) = self.active().map(|session| session.key) {
            self.show(key, window, cx);
        }
        cx.notify();
    }

    // ---------- scheduled tasks lifecycle ----------

    fn reload_schedules(&mut self) {
        let fresh = schedules::load_all(&self.paths);
        let prev: HashMap<(String, bool), (Option<String>, i64, String)> = self
            .schedules
            .iter()
            .map(|t| {
                (
                    (t.id.clone(), t.source == TaskSource::Codex),
                    (t.last_run_id.clone(), t.last_run_at, t.last_status.clone()),
                )
            })
            .collect();
        self.schedules = fresh
            .into_iter()
            .map(|mut t| {
                if let Some((run_id, last_at, last_status)) = prev.get(&(t.id.clone(), t.source == TaskSource::Codex)) {
                    if t.last_run_id.is_none() {
                        t.last_run_id = run_id.clone();
                    }
                    if t.last_run_at == 0 {
                        t.last_run_at = *last_at;
                    }
                    if t.last_status.is_empty() {
                        t.last_status = last_status.clone();
                    }
                }
                t
            })
            .collect();
    }

    pub(super) fn tick_schedules(&mut self, cx: &mut Context<Self>) {
        self.reload_schedules();
        let runs = self.service.list_runs();
        let now = schedules::now_ms();
        let fallback_cwd = self.default_folder().to_string_lossy().to_string();
        let mut changed = false;
        for task in &mut self.schedules {
            let mut currently_running = false;
            if let Some(run_id) = task.last_run_id.as_deref() {
                if let Some(run) = runs.iter().find(|r| r.id == run_id) {
                    if task.last_status != run.status {
                        task.last_status = run.status.clone();
                        changed = true;
                    }
                    currently_running = run.status == "running";
                }
            }
            if task.source == TaskSource::Crew
                && task.status == TaskStatus::Active
                && !currently_running
                && task.next_run_at > 0
                && task.next_run_at <= now
            {
                let cwd = if task.cwd.trim().is_empty() {
                    fallback_cwd.clone()
                } else {
                    task.cwd.clone()
                };
                let run_id = self.service.start_scheduled_run(
                    &task.id,
                    &task.name,
                    &task.agent,
                    &task.model,
                    &cwd,
                    &task.prompt,
                );
                task.last_run_id = Some(run_id);
                task.last_run_at = now;
                task.last_status = "running".into();
                task.next_run_at = schedules::compute_next_run(&task.schedule, now).unwrap_or(0);
                changed = true;
            }
        }
        if changed {
            let _ = schedules::save_crew(&self.paths, &self.schedules);
            cx.notify();
        }
    }

    fn start_schedule(&mut self, id: &str, source: TaskSource, cx: &mut Context<Self>) {
        let now = schedules::now_ms();
        if source == TaskSource::Codex {
            if let Err(e) = schedules::set_codex_status(&self.paths, id, TaskStatus::Active) {
                self.toast(e.to_string(), ToastKind::Error, cx);
                return;
            }
        }
        if let Some(task) = self.schedules.iter_mut().find(|t| t.id == id && t.source == source) {
            task.status = TaskStatus::Active;
            task.next_run_at = schedules::compute_next_run(&task.schedule, now).unwrap_or(0);
        }
        if source == TaskSource::Crew {
            let _ = schedules::save_crew(&self.paths, &self.schedules);
        }
        self.toast(t("Task started"), ToastKind::Ok, cx);
        cx.notify();
    }

    fn pause_schedule(&mut self, id: &str, source: TaskSource, cx: &mut Context<Self>) {
        if source == TaskSource::Codex {
            if let Err(e) = schedules::set_codex_status(&self.paths, id, TaskStatus::Paused) {
                self.toast(e.to_string(), ToastKind::Error, cx);
                return;
            }
        }
        if let Some(task) = self.schedules.iter_mut().find(|t| t.id == id && t.source == source) {
            task.status = TaskStatus::Paused;
            task.next_run_at = 0;
        }
        if source == TaskSource::Crew {
            let _ = schedules::save_crew(&self.paths, &self.schedules);
        }
        self.toast(t("Task paused"), ToastKind::Plain, cx);
        cx.notify();
    }

    fn stop_schedule(&mut self, id: &str, source: TaskSource, cx: &mut Context<Self>) {
        if source == TaskSource::Codex {
            if let Err(e) = schedules::set_codex_status(&self.paths, id, TaskStatus::Stopped) {
                self.toast(e.to_string(), ToastKind::Error, cx);
                return;
            }
        }
        let mut active_run = None;
        if let Some(task) = self.schedules.iter_mut().find(|t| t.id == id && t.source == source) {
            task.status = TaskStatus::Stopped;
            task.next_run_at = 0;
            active_run = task.last_run_id.clone();
            if task.last_status == "running" {
                task.last_status = "stopped".into();
            }
        }
        if let Some(run_id) = active_run {
            self.service.stop_run(&run_id);
        }
        if source == TaskSource::Crew {
            let _ = schedules::save_crew(&self.paths, &self.schedules);
        }
        self.toast(t("Task stopped"), ToastKind::Plain, cx);
        cx.notify();
    }

    fn run_schedule_now(&mut self, id: &str, source: TaskSource, cx: &mut Context<Self>) {
        let now = schedules::now_ms();
        let fallback_cwd = self.default_folder().to_string_lossy().to_string();
        let Some(task) = self.schedules.iter_mut().find(|t| t.id == id && t.source == source) else {
            return;
        };
        let cwd = if task.cwd.trim().is_empty() {
            fallback_cwd
        } else {
            task.cwd.clone()
        };
        let run_id = self.service.start_scheduled_run(
            &task.id,
            &task.name,
            &task.agent,
            &task.model,
            &cwd,
            &task.prompt,
        );
        task.last_run_id = Some(run_id);
        task.last_run_at = now;
        task.last_status = "running".into();
        if task.source == TaskSource::Crew {
            let _ = schedules::save_crew(&self.paths, &self.schedules);
        }
        self.toast(t("Task triggered"), ToastKind::Ok, cx);
        cx.notify();
    }

    fn ask_delete_schedule(&mut self, id: String, name: String, source: TaskSource, cx: &mut Context<Self>) {
        let title = if crate::i18n::zh() { "删除定时任务" } else { "Delete scheduled task" };
        let body = if crate::i18n::zh() {
            if source == TaskSource::Codex {
                format!("确定要删除“{name}”吗？该 Codex 自动化任务文件夹将被移至回收站。")
            } else {
                format!("确定要删除定时任务“{name}”吗？")
            }
        } else if source == TaskSource::Codex {
            format!("Delete \"{name}\"? The Codex automation folder will be moved to the Recycle Bin.")
        } else {
            format!("Delete scheduled task \"{name}\"?")
        };
        self.confirm(title, body, t("Delete"), move |app, _, cx| app.delete_schedule(&id, source, cx), cx);
    }

    fn delete_schedule(&mut self, id: &str, source: TaskSource, cx: &mut Context<Self>) {
        if source == TaskSource::Codex {
            if let Err(e) = schedules::delete_codex(&self.paths, id) {
                self.toast(e.to_string(), ToastKind::Error, cx);
                return;
            }
        }
        if let Some(pos) = self.schedules.iter().position(|t| t.id == id && t.source == source) {
            let removed = self.schedules.remove(pos);
            if let Some(run_id) = removed.last_run_id {
                self.service.stop_run(&run_id);
            }
            if source == TaskSource::Crew {
                let _ = schedules::save_crew(&self.paths, &self.schedules);
            }
            self.toast(t("Task deleted"), ToastKind::Plain, cx);
            cx.notify();
        }
    }

    fn open_schedule_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let default_cwd = self.default_folder().to_string_lossy().to_string();
        let default_agent = match self.config.str("defaultAgent") {
            "codex" => "codex",
            "agy" => "agy",
            _ => "claude",
        }
        .to_string();
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(t("Task name")));
        let schedule = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("every 30m / daily 09:00 / 0 9 * * *");
            s.set_value("daily 09:00", window, cx);
            s
        });
        let cwd = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(t("Working folder"));
            s.set_value(default_cwd, window, cx);
            s
        });
        let prompt = cx.new(|cx| TextareaState::new(window, cx).placeholder(t("Prompt")));
        self.schedule_draft = Some(ScheduleDraft { name, schedule, cwd, prompt, agent: default_agent });
        cx.notify();
    }

    fn submit_schedule_draft(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.schedule_draft.as_ref() else { return };
        let name = draft.name.read(cx).value().trim().to_string();
        let schedule = draft.schedule.read(cx).value().trim().to_string();
        let cwd = draft.cwd.read(cx).value().trim().to_string();
        let prompt = draft.prompt.read(cx).value().trim().to_string();
        let agent = draft.agent.clone();
        if name.is_empty() || prompt.is_empty() {
            self.toast(t("Enter a task name and prompt."), ToastKind::Error, cx);
            return;
        }
        let now = schedules::now_ms();
        let Some(next_run_at) = schedules::compute_next_run(&schedule, now) else {
            self.toast(t("Invalid schedule expression."), ToastKind::Error, cx);
            return;
        };
        let task = ScheduledTask {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            prompt,
            agent,
            model: String::new(),
            cwd: if cwd.is_empty() { self.default_folder().to_string_lossy().to_string() } else { cwd },
            schedule,
            status: TaskStatus::Active,
            source: TaskSource::Crew,
            last_run_at: 0,
            next_run_at,
            last_run_id: None,
            last_status: String::new(),
        };
        self.schedules.insert(0, task);
        let _ = schedules::save_crew(&self.paths, &self.schedules);
        self.schedule_draft = None;
        self.toast(t("Task created"), ToastKind::Ok, cx);
        cx.notify();
    }

    // ---------- pages ----------

    fn tool_group(&self, title: &'static str) -> Div {
        div().flex().flex_col().gap(px(2.)).child(
            div()
                .pb(px(6.))
                .text_size(px(13.))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(self.colors.text)
                .child(t(title)),
        )
    }

    fn tool_row(&self, id: &'static str, icon: Icon, label: &'static str, description: &'static str) -> Stateful<Div> {
        let c = self.colors;
        div()
            .id(id)
            .cursor_pointer()
            .hover(move |d| d.bg(c.hover))
            .flex()
            .items_center()
            .gap(px(12.))
            .min_h(px(56.))
            .px(px(8.))
            .py(px(6.))
            .rounded(px(10.))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(40.))
                    .rounded(px(10.))
                    .bg(c.card)
                    .border_1()
                    .border_color(c.border)
                    .text_color(c.accent)
                    .child(icon.size(px(18.))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(c.text)
                            .child(t(label)),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(c.muted)
                            .child(t(description)),
                    ),
            )
            .child(div().flex_none().text_color(c.muted).child(Icon::new(IconName::ChevronRight).size(px(15.))))
    }

    pub(super) fn render_tool_page(&self, page: ToolPage, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let back = self
            .button(
                "tool-page-back",
                t(if page == ToolPage::Agents {
                    "Back to plugins"
                } else {
                    "Back to workspace"
                }),
                false,
            )
            .on_click(cx.listener(move |app, _, window, cx| {
                if page == ToolPage::Agents {
                    app.show_tool_page(ToolPage::Tools, window, cx);
                } else {
                    app.leave_tool_page(window, cx);
                }
            }));
        let detail = match page {
            ToolPage::Tools => "Configure the plugins and tools available in Crew.",
            ToolPage::Tasks => "Manage scheduled automations and delegated background runs.",
            ToolPage::Agents => {
                "Set sub-agents' depth, how many run at once, and their models."
            }
        };
        let body = match page {
            ToolPage::Tools => self.render_tools(cx),
            ToolPage::Tasks => self.render_task_list(cx),
            ToolPage::Agents => div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(self.render_subagent_settings(cx))
                .into_any_element(),
        };
        div()
            .id(("tool-page", page as usize))
            .size_full()
            .overflow_y_scroll()
            .bg(c.main_bg)
            .child(
                div()
                    .w_full()
                    .max_w(px(900.))
                    .mx_auto()
                    .px(px(24.))
                    .py(px(22.))
                    .flex()
                    .flex_col()
                    .gap(px(24.))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .text_size(px(20.))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .child(page.title()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(c.muted)
                                            .child(t(detail)),
                                    ),
                            )
                            .child(div().flex_none().child(back)),
                    )
                    .child(body),
            )
            .into_any_element()
    }

    fn render_agent_team_tool_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let on = self.agent_team_enabled();
        div()
            .id("tools-agent-team")
            .cursor_pointer()
            .hover(move |d| d.bg(c.hover))
            .flex()
            .items_center()
            .gap(px(12.))
            .min_h(px(56.))
            .px(px(8.))
            .py(px(6.))
            .rounded(px(10.))
            .on_click(cx.listener(move |app, _, _, cx| {
                let next = !app.agent_team_enabled();
                app.save_setting("agentTeamEnabled", json!(next));
                let _ = crew_core::harness::sync_providers(&app.paths);
                app.service.sync_team_skill(next);
                if !next {
                    app.team_popover = None;
                }
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(40.))
                    .rounded(px(10.))
                    .bg(c.card)
                    .border_1()
                    .border_color(c.border)
                    .text_color(c.accent)
                    .child(Icon::empty().path(assets::USERS).size(px(18.))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(c.text)
                            .child(t("Agent team")),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(c.muted)
                            .child(t("Enable team collaboration, member list and shared task board created via chat.")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .w(px(36.))
                    .h(px(20.))
                    .p(px(2.))
                    .rounded_full()
                    .bg(if on { c.primary } else { c.border })
                    .when(on, |d| d.justify_end())
                    .child(div().size(px(16.)).rounded_full().bg(gpui::white())),
            )
            .into_any_element()
    }

    fn render_tools(&self, cx: &mut Context<Self>) -> AnyElement {
        let team_row = self.render_agent_team_tool_row(cx);
        let settings = |section| cx.listener(move |app, _, window, cx| app.open_settings_section(section, window, cx));
        div()
            .flex()
            .flex_col()
            .gap(px(22.))
            .child(
                self.tool_group("Built-in tools")
                    .child(
                        self.tool_row("tools-agents", Icon::new(IconName::Bot), "Subagents", "Manage agents for delegated tasks and set each agent's access level.")
                            .on_click(cx.listener(|app, _, window, cx| app.show_tool_page(ToolPage::Agents, window, cx))),
                    )
                    .child(self.tool_row("tools-browser", Icon::new(IconName::Globe), "Agent browser", "Check ego lite installation and its agent skills.").on_click(settings(Section::Browser)))
                    .child(
                        self.tool_row("tools-terminal", Icon::new(IconName::SquareTerminal), "Agent terminals", "Set the commands and arguments for Claude Code, Codex and Antigravity.")
                            .on_click(settings(Section::Agents)),
                    )
                    .child(
                        self.tool_row("tools-provider", Icon::empty().path(assets::PLUG), "Model providers", "Connect OpenAI, Responses, Anthropic or Gemini compatible APIs.")
                            .on_click(settings(Section::Providers)),
                    )
                    .child(team_row),
            )
            .child(
                self.tool_group("Workspace integrations")
                    .child(
                        self.tool_row("tools-git", Icon::empty().path(assets::GIT_BRANCH), "Git worktrees", "Configure isolated working directories and their setup command.")
                            .on_click(settings(Section::Git)),
                    )
                    .child(self.tool_row("tools-phone", Icon::empty().path(assets::PHONE), "Phone access", "Manage connections from the Crew phone app.").on_click(settings(Section::Phone)))
                    .child(
                        self.tool_row("tools-usage", Icon::empty().path(assets::CHART), "Usage", "Review plan limits, token usage and costs.")
                            .on_click(cx.listener(|app, _, window, cx| app.open_usage_page(window, cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_schedule_draft(&self, draft: &ScheduleDraft, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let agent_label = match draft.agent.as_str() {
            "codex" => "Codex".to_string(),
            "agy" => "Antigravity".to_string(),
            s if s.starts_with("provider:") => {
                let pid = &s["provider:".len()..];
                self.providers
                    .iter()
                    .find(|p| p.id == pid)
                    .map_or_else(|| pid.to_string(), |p| p.name.clone())
            }
            _ => "Claude".to_string(),
        };
        let mut agent_entries = vec![
            entry("Claude", |app, _, cx| {
                if let Some(d) = app.schedule_draft.as_mut() {
                    d.agent = "claude".into();
                }
                cx.notify();
            }),
            entry("Codex", |app, _, cx| {
                if let Some(d) = app.schedule_draft.as_mut() {
                    d.agent = "codex".into();
                }
                cx.notify();
            }),
            entry("Antigravity", |app, _, cx| {
                if let Some(d) = app.schedule_draft.as_mut() {
                    d.agent = "agy".into();
                }
                cx.notify();
            }),
        ];
        for p in &self.providers {
            let val = format!("provider:{}", p.id);
            agent_entries.push(entry(p.name.clone(), move |app, _, cx| {
                if let Some(d) = app.schedule_draft.as_mut() {
                    d.agent = val.clone();
                }
                cx.notify();
            }));
        }
        let presets = [
            ("every 15m", if crate::i18n::zh() { "每 15 分钟" } else { "Every 15m" }),
            ("every 30m", if crate::i18n::zh() { "每 30 分钟" } else { "Every 30m" }),
            ("every 1h", if crate::i18n::zh() { "每 1 小时" } else { "Every 1h" }),
            ("daily 09:00", if crate::i18n::zh() { "每天 09:00" } else { "Daily 09:00" }),
        ];
        let sched_input = draft.schedule.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(16.))
            .rounded(px(10.))
            .bg(c.card)
            .border_1()
            .border_color(c.border)
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(t("New scheduled task")),
            )
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .child(self.field(t("Task name"), Input::new(&draft.name).small(), None))
                    .child(
                        div()
                            .w(px(180.))
                            .child(self.field(
                                t("Agent"),
                                self.select("sched-agent-pick", agent_label, agent_entries, cx),
                                None,
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .child(self.field(t("Schedule"), Input::new(&draft.schedule).small(), None))
                    .child(self.field(t("Working folder"), Input::new(&draft.cwd).small(), None)),
            )
            .child(
                div().flex().flex_wrap().gap(px(6.)).children(presets.into_iter().map(|(expr, label)| {
                    let sched_input = sched_input.clone();
                    div()
                        .id(SharedString::from(format!("sched-preset-{expr}")))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(c.border)
                        .text_size(px(12.))
                        .text_color(c.muted)
                        .cursor_pointer()
                        .hover(move |s| s.bg(c.hover).text_color(c.text))
                        .on_click(cx.listener(move |_, _, window, cx| {
                            sched_input.update(cx, |s, cx| s.set_value(expr, window, cx));
                        }))
                        .child(label)
                })),
            )
            .child(self.field(t("Prompt"), Textarea::new(&draft.prompt).h(px(76.)), None))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(self.button("sched-cancel", t("Cancel"), false).on_click(cx.listener(|app, _, _, cx| {
                        app.schedule_draft = None;
                        cx.notify();
                    })))
                    .child(self.button("sched-create", t("Create task"), true).on_click(cx.listener(|app, _, _, cx| {
                        app.submit_schedule_draft(cx);
                    }))),
            )
            .into_any_element()
    }

    fn render_schedule_card(&self, task: &ScheduledTask, runs: &[crew_service::runs::PublicRun], cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let is_running = task
            .last_run_id
            .as_deref()
            .and_then(|rid| runs.iter().find(|r| r.id == rid))
            .is_some_and(|r| r.status == "running");
        let (status_label, status_color) = if is_running {
            (t("Running"), c.accent)
        } else {
            match task.status {
                TaskStatus::Active => (t("Scheduled"), c.running),
                TaskStatus::Paused => (t("Paused"), gpui::rgb(0xc98a12).into()),
                TaskStatus::Stopped => (t("Stopped"), c.muted),
            }
        };
        let agent_name = match task.agent.as_str() {
            "codex" => "Codex".to_string(),
            "agy" => "Antigravity".to_string(),
            s if s.starts_with("provider:") => {
                let pid = &s["provider:".len()..];
                self.providers.iter().find(|p| p.id == pid).map_or_else(|| pid.to_string(), |p| p.name.clone())
            }
            _ => "Claude".to_string(),
        };
        let sched_text = schedules::format_schedule(&task.schedule, crate::i18n::zh());
        let next_text = schedules::format_time(task.next_run_at);
        let last_text = schedules::format_time(task.last_run_at);
        let (id_start, id_pause, id_stop, id_run, id_del, name_del) = (
            task.id.clone(),
            task.id.clone(),
            task.id.clone(),
            task.id.clone(),
            task.id.clone(),
            task.name.clone(),
        );
        let source = task.source;
        let small_btn = |id: String, label: &'static str, primary: bool, danger: bool| {
            div()
                .id(SharedString::from(id))
                .flex_none()
                .px(px(10.))
                .py(px(4.))
                .rounded(px(7.))
                .border_1()
                .cursor_pointer()
                .text_size(px(12.))
                .when(primary, |d| d.bg(c.primary).border_color(c.primary).text_color(c.on_primary))
                .when(!primary && danger, |d| {
                    d.border_color(gpui::rgb(0xd93d42))
                        .text_color(gpui::rgb(0xd93d42))
                        .hover(move |s| s.bg(c.hover))
                })
                .when(!primary && !danger, |d| {
                    d.border_color(c.border)
                        .text_color(c.text)
                        .hover(move |s| s.bg(c.hover))
                })
                .child(t(label))
        };
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(14.))
            .rounded(px(10.))
            .bg(c.card)
            .border_1()
            .border_color(c.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(14.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(c.text)
                                    .child(task.name.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(5.))
                                    .bg(c.hover)
                                    .text_size(px(11.5))
                                    .text_color(c.muted)
                                    .child(agent_name),
                            )
                            .when(source == TaskSource::Codex, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .rounded(px(5.))
                                        .bg(c.hover)
                                        .text_size(px(11.5))
                                        .text_color(c.muted)
                                        .child("Codex Automation"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(12.))
                            .text_color(status_color)
                            .map(|d| {
                                if is_running {
                                    d.child(Spinner::new().color(c.accent).xsmall())
                                } else {
                                    d.child(div().size(px(7.)).rounded_full().bg(status_color))
                                }
                            })
                            .child(status_label),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(12.))
                    .text_size(px(12.))
                    .text_color(c.muted)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(Icon::empty().path(assets::TIMER).size(px(13.)))
                            .child(sched_text),
                    )
                    .when(!next_text.is_empty() && task.status == TaskStatus::Active, |d| {
                        d.child(format!("{}: {}", t("Next run"), next_text))
                    })
                    .when(!last_text.is_empty(), |d| {
                        d.child(format!("{}: {}", t("Last run"), last_text))
                    })
                    .when(!task.cwd.is_empty(), |d| {
                        d.child(div().max_w(px(260.)).truncate().child(task.cwd.clone()))
                    }),
            )
            .when(!task.prompt.trim().is_empty(), |d| {
                d.child(
                    div()
                        .text_size(px(12.5))
                        .text_color(c.muted)
                        .truncate()
                        .child(task.prompt.lines().next().unwrap_or("").trim().to_string()),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .pt(px(2.))
                    .when(task.status != TaskStatus::Active, |d| {
                        d.child(
                            small_btn(format!("sched-start-{}", task.id), "Start", true, false).on_click(
                                cx.listener(move |app, _, _, cx| app.start_schedule(&id_start, source, cx)),
                            ),
                        )
                    })
                    .when(task.status == TaskStatus::Active, |d| {
                        d.child(
                            small_btn(format!("sched-pause-{}", task.id), "Pause", false, false).on_click(
                                cx.listener(move |app, _, _, cx| app.pause_schedule(&id_pause, source, cx)),
                            ),
                        )
                    })
                    .when(task.status == TaskStatus::Active || is_running, |d| {
                        d.child(
                            small_btn(format!("sched-stop-{}", task.id), "Stop", false, true).on_click(
                                cx.listener(move |app, _, _, cx| app.stop_schedule(&id_stop, source, cx)),
                            ),
                        )
                    })
                    .when(!is_running, |d| {
                        d.child(
                            small_btn(format!("sched-run-{}", task.id), "Run now", false, false).on_click(
                                cx.listener(move |app, _, _, cx| app.run_schedule_now(&id_run, source, cx)),
                            ),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        small_btn(format!("sched-del-{}", task.id), "Delete", false, true).on_click(
                            cx.listener(move |app, _, _, cx| app.ask_delete_schedule(id_del.clone(), name_del.clone(), source, cx)),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn render_task_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let c = self.colors;
        let runs = self.service.list_runs();
        let (running, finished): (Vec<_>, Vec<_>) =
            runs.iter().rev().partition(|run| run.status == "running");
        div()
            .flex()
            .flex_col()
            .gap(px(22.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(c.text)
                                    .child(t("Scheduled tasks")),
                            )
                            .when(self.schedule_draft.is_none(), |d| {
                                d.child(
                                    self.button("sched-new", format!("+ {}", t("New scheduled task")), true)
                                        .on_click(cx.listener(|app, _, window, cx| app.open_schedule_draft(window, cx))),
                                )
                            }),
                    )
                    .when_some(self.schedule_draft.as_ref(), |d, draft| {
                        d.child(self.render_schedule_draft(draft, cx))
                    })
                    .map(|d| {
                        if self.schedules.is_empty() {
                            d.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.))
                                    .p(px(18.))
                                    .rounded(px(10.))
                                    .bg(c.card)
                                    .border_1()
                                    .border_color(c.border)
                                    .child(t("No scheduled tasks yet"))
                                    .child(div().text_size(px(13.)).text_color(c.muted).child(t(
                                        "Create a scheduled task here, or enable a Codex automation to monitor and control it.",
                                    ))),
                            )
                        } else {
                            d.children(self.schedules.iter().map(|task| self.render_schedule_card(task, &runs, cx)))
                        }
                    }),
            )
            .when(!running.is_empty(), |d| {
                d.child(
                    self.tool_group("Running tasks")
                        .children(running.into_iter().map(|run| self.run_card(run, true, cx))),
                )
            })
            .when(!finished.is_empty(), |d| {
                d.child(
                    self.tool_group("Delegated runs")
                        .children(finished.into_iter().map(|run| self.run_card(run, true, cx))),
                )
            })
            .into_any_element()
    }
}
