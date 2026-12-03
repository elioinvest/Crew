//! Cross-CLI Agent Team popover in the top header bar, matching DeepSeek Harness's
//! `智能体团队` button: view all team members (lead + Claude/Codex/Antigravity/Custom),
//! click any member to jump into its session, and inspect shared tasks & team messages
//! created through conversation.

use crew_core::teams;
use gpui::{MouseDownEvent, Point, anchored, deferred};

use super::subagents::SubagentView;
use super::*;

pub(super) struct TeamPopover {
    pub(super) at: Point<Pixels>,
}

impl CrewApp {
    pub(super) fn agent_team_enabled(&self) -> bool {
        self.config
            .raw()
            .get("agentTeamEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    /// Resolves the root team session for the currently focused pane:
    /// (root_id, launch_id, title, agent, is_running, is_lead_focused).
    fn current_team_root(&self) -> Option<(String, String, String, String, bool, bool)> {
        if let Some(view) = &self.viewing_subagent {
            match view {
                SubagentView::Run { run_id, parent_title } => {
                    let runs = self.service.list_runs();
                    if let Some(r) = runs.iter().find(|r| r.id == *run_id) {
                        if let Some(o) = self.open.iter().find(|o| o.id == r.caller || o.launch_id == r.caller) {
                            return Some((
                                o.id.clone(),
                                o.launch_id.clone(),
                                o.title.clone().unwrap_or_else(|| parent_title.clone()),
                                o.agent.clone(),
                                o.busy && !o.exited,
                                false,
                            ));
                        }
                        return Some((
                            r.caller.clone(),
                            r.caller.clone(),
                            parent_title.clone(),
                            r.cli.clone(),
                            false,
                            false,
                        ));
                    }
                }
                SubagentView::Native { sub, parent_title } => {
                    if let Some(o) = self.open.iter().find(|o| o.id == sub.parent_id && o.agent == sub.agent) {
                        return Some((
                            o.id.clone(),
                            o.launch_id.clone(),
                            o.title.clone().unwrap_or_else(|| parent_title.clone()),
                            o.agent.clone(),
                            o.busy && !o.exited,
                            false,
                        ));
                    }
                    return Some((
                        sub.parent_id.clone(),
                        sub.parent_id.clone(),
                        parent_title.clone(),
                        sub.agent.clone(),
                        false,
                        false,
                    ));
                }
            }
        }
        if let Some(o) = self.active() {
            if let Some(parent_id) = &o.child_parent_id {
                if let Some(parent) = self.open.iter().find(|p| p.id == *parent_id || p.launch_id == *parent_id) {
                    return Some((
                        parent.id.clone(),
                        parent.launch_id.clone(),
                        parent.title.clone().unwrap_or_else(|| t("New session").into()),
                        parent.agent.clone(),
                        parent.busy && !parent.exited,
                        false,
                    ));
                }
                return Some((
                    parent_id.clone(),
                    parent_id.clone(),
                    "lead".into(),
                    o.agent.clone(),
                    false,
                    false,
                ));
            }
            return Some((
                o.id.clone(),
                o.launch_id.clone(),
                o.title.clone().unwrap_or_else(|| t("New session").into()),
                o.agent.clone(),
                o.busy && !o.exited,
                true,
            ));
        }
        if let Some((hid, _)) = self.active_harness_session() {
            let (active, busy) = self.harness_card_state(&hid);
            let title = self
                .harness_sessions
                .iter()
                .find(|s| s.id == hid)
                .map(|s| s.title.clone())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| t("New session").into());
            return Some((hid.clone(), hid, title, crew_core::harness::AGENT.into(), busy, active));
        }
        None
    }

    pub(super) fn render_team_header_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.tool_page.is_some() || !self.agent_team_enabled() {
            return None;
        }
        let (root_id, launch_id, ..) = self.current_team_root()?;
        let c = self.colors;
        let runs = self.service.list_runs();
        let team_state = teams::load(&self.paths, &root_id);
        let live_runs: Vec<_> = runs
            .iter()
            .filter(|r| !r.caller.starts_with("schedule:") && (r.caller == root_id || r.caller == launch_id))
            .collect();
        let persisted_offline = team_state
            .members
            .iter()
            .filter(|m| {
                !live_runs.iter().any(|r| {
                    let rn = if r.name.is_empty() { &r.cli } else { &r.name };
                    rn.eq_ignore_ascii_case(&m.name)
                })
            })
            .count();
        let member_count = live_runs.len()
            + persisted_offline
            + self.native_subagents.iter().filter(|s| s.parent_id == root_id).count();
        let task_count = teams::load_all_task_views(&self.paths, &root_id).len();
        let open = self.team_popover.is_some();
        Some(
            div()
                .id("header-agent-team")
                .flex()
                .flex_none()
                .items_center()
                .gap(px(5.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(7.))
                .cursor_pointer()
                .text_size(px(12.5))
                .text_color(if open { c.accent } else { c.text })
                .when(open, |d| d.bg(c.hover))
                .hover(move |s| s.bg(c.hover))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|app, e: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if app.team_popover.is_some() {
                            app.team_popover = None;
                        } else {
                            app.menu = None;
                            app.team_popover = Some(TeamPopover {
                                at: point(e.position.x, e.position.y + px(16.)),
                            });
                        }
                        cx.notify();
                    }),
                )
                .child(Icon::empty().path(assets::USERS).size(px(14.)))
                .child(t("Agent team"))
                .when(member_count > 0 || task_count > 0, |d| {
                    let badge = if member_count > 0 { member_count } else { task_count };
                    d.child(
                        div()
                            .px(px(5.))
                            .py(px(0.5))
                            .rounded(px(99.))
                            .bg(c.accent.opacity(0.14))
                            .text_size(px(10.5))
                            .text_color(c.accent)
                            .child(badge.to_string()),
                    )
                })
                .into_any_element(),
        )
    }

    pub(super) fn render_team_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.agent_team_enabled() {
            return None;
        }
        let pop = self.team_popover.as_ref()?;
        let (root_id, launch_id, lead_title, lead_agent, lead_running, is_lead_focused) =
            self.current_team_root()?;
        let c = self.colors;
        let team = teams::load(&self.paths, &root_id);
        let runs = self.service.list_runs();

        let lead_cli_tag = match lead_agent.as_str() {
            "codex" => "Codex",
            "agy" => "Antigravity",
            "claude" => "Claude",
            _ => "Custom",
        };
        let lead_key = self
            .open
            .iter()
            .find(|o| o.id == root_id || o.launch_id == launch_id)
            .map(|o| o.key);
        let lead_card = div()
            .id("team-member-lead")
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(12.))
            .py(px(9.))
            .rounded(px(10.))
            .border_1()
            .border_color(if is_lead_focused { c.accent.opacity(0.35) } else { c.border })
            .bg(c.card)
            .cursor_pointer()
            .hover(move |s| s.bg(c.hover))
            .on_click(cx.listener(move |app, _, window, cx| {
                app.team_popover = None;
                app.viewing_subagent = None;
                if let Some(k) = lead_key {
                    app.show(k, window, cx);
                }
                cx.notify();
            }))
            .child(Icon::empty().path(assets::USERS).size(px(15.)).text_color(c.muted))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().font_weight(gpui::FontWeight::MEDIUM).text_size(px(13.)).text_color(c.text).child("lead"))
                            .when(is_lead_focused, |d| {
                                d.child(
                                    div()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .rounded(px(99.))
                                        .bg(c.accent.opacity(0.14))
                                        .text_size(px(11.))
                                        .text_color(c.accent)
                                        .child(t("Current session")),
                                )
                            })
                            .child(
                                div()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(5.))
                                    .bg(c.hover)
                                    .text_size(px(10.5))
                                    .text_color(c.muted)
                                    .child(lead_cli_tag),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(if lead_running { c.accent } else { c.muted })
                            .child(if lead_running { t("Running") } else { t("Not running") }),
                    ),
            );

        let mut member_cards: Vec<AnyElement> = vec![lead_card.into_any_element()];
        let mut live_member_names: Vec<String> = Vec::new();
        for run in runs.iter().filter(|r| {
            !r.caller.starts_with("schedule:") && (r.caller == root_id || r.caller == launch_id)
        }) {
            let live_nm = if run.name.is_empty() { &run.cli } else { &run.name };
            live_member_names.push(live_nm.to_ascii_lowercase());
            let child_open = self
                .open
                .iter()
                .find(|o| o.child_run_id.as_deref() == Some(run.id.as_str()));
            let child_open_key = child_open.map(|o| o.key);
            let is_focused = child_open_key.is_some_and(|k| self.layout.focused_session() == Some(k) && self.viewing_subagent.is_none())
                || matches!(self.viewing_subagent.as_ref(), Some(SubagentView::Run { run_id, .. }) if run_id == &run.id);
            let name = if run.name.is_empty() { run.cli.clone() } else { run.name.clone() };
            let cli_tag = match run.cli.as_str() {
                "codex" => "Codex",
                "agy" => "Antigravity",
                "claude" => "Claude",
                s if s.starts_with("provider:") => "Custom",
                other => other,
            }
            .to_string();
            let running = run.status == "running" || child_open.is_some_and(|o| o.busy && !o.exited);
            let status_text = if running {
                if run.activity.is_empty() { t("Running").to_string() } else { run.activity.clone() }
            } else if run.status == "done" {
                t("Done").to_string()
            } else if run.status == "failed" {
                t("Failed").to_string()
            } else {
                t("Stopped").to_string()
            };
            let (rid, ptitle) = (run.id.clone(), lead_title.clone());
            member_cards.push(
                div()
                    .id(SharedString::from(format!("team-mem-run-{}", run.id)))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(if is_focused { c.accent.opacity(0.4) } else { c.border })
                    .bg(c.card)
                    .cursor_pointer()
                    .hover(move |s| s.bg(c.hover))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        app.team_popover = None;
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
                    .map(|d| {
                        if running {
                            d.child(Spinner::new().color(c.accent).xsmall())
                        } else {
                            d.child(div().flex_none().size(px(8.)).rounded_full().bg(if run.status == "done" { c.running } else { c.muted }))
                        }
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(div().truncate().font_weight(gpui::FontWeight::MEDIUM).text_size(px(13.)).text_color(c.text).child(name))
                                    .child(
                                        div()
                                            .flex_none()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(5.))
                                            .bg(c.hover)
                                            .text_size(px(10.5))
                                            .text_color(c.muted)
                                            .child(cli_tag),
                                    ),
                            )
                            .child(div().truncate().text_size(px(12.)).text_color(if running { c.accent } else { c.muted }).child(status_text)),
                    )
                    .child(Icon::new(IconName::ChevronRight).size(px(13.)).text_color(c.muted))
                    .into_any_element(),
            );
        }

        for pm in team.members.iter().filter(|m| !live_member_names.contains(&m.name.to_ascii_lowercase())) {
            let cli_tag = match pm.cli.as_str() {
                "codex" => "Codex",
                "agy" => "Antigravity",
                "claude" => "Claude",
                s if s.starts_with("provider:") => "Custom",
                other => other,
            }
            .to_string();
            let pm_clone = pm.clone();
            let root_clone = root_id.clone();
            member_cards.push(
                div()
                    .id(SharedString::from(format!("team-mem-saved-{}", pm.name)))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(c.border)
                    .bg(c.card)
                    .cursor_pointer()
                    .hover(move |s| s.bg(c.hover))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        app.team_popover = None;
                        app.tool_page = None;
                        app.service.revive_team_member(&root_clone, &pm_clone, "");
                        cx.notify();
                    }))
                    .child(div().flex_none().size(px(8.)).rounded_full().bg(c.muted))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(div().truncate().font_weight(gpui::FontWeight::MEDIUM).text_size(px(13.)).text_color(c.text).child(pm.name.clone()))
                                    .child(
                                        div()
                                            .flex_none()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(5.))
                                            .bg(c.hover)
                                            .text_size(px(10.5))
                                            .text_color(c.muted)
                                            .child(cli_tag),
                                    ),
                            )
                            .child(div().truncate().text_size(px(12.)).text_color(c.muted).child(t("Offline · click to resume"))),
                    )
                    .child(Icon::new(IconName::ChevronRight).size(px(13.)).text_color(c.muted))
                    .into_any_element(),
            );
        }

        for sub in self.native_subagents.iter().filter(|s| s.parent_id == root_id) {
            let cli_tag = match sub.agent.as_str() {
                "codex" => "Codex",
                "agy" => "Antigravity",
                "claude" => "Claude",
                _ => "Custom",
            };
            let (sub_clone, ptitle) = (sub.clone(), lead_title.clone());
            member_cards.push(
                div()
                    .id(SharedString::from(format!("team-mem-nat-{}-{}", sub.agent, sub.id)))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(c.border)
                    .bg(c.card)
                    .cursor_pointer()
                    .hover(move |s| s.bg(c.hover))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        app.team_popover = None;
                        app.tool_page = None;
                        app.viewing_subagent = Some(SubagentView::Native {
                            sub: sub_clone.clone(),
                            parent_title: ptitle.clone(),
                        });
                        cx.notify();
                    }))
                    .map(|d| {
                        if sub.active {
                            d.child(Spinner::new().color(c.accent).xsmall())
                        } else {
                            d.child(div().flex_none().size(px(8.)).rounded_full().bg(c.running))
                        }
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(div().truncate().font_weight(gpui::FontWeight::MEDIUM).text_size(px(13.)).text_color(c.text).child(sub.title.clone()))
                                    .child(
                                        div()
                                            .flex_none()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(5.))
                                            .bg(c.hover)
                                            .text_size(px(10.5))
                                            .text_color(c.muted)
                                            .child(cli_tag),
                                    ),
                            )
                            .child(div().text_size(px(12.)).text_color(if sub.active { c.accent } else { c.muted }).child(if sub.active { t("Running") } else { t("Done") })),
                    )
                    .child(Icon::new(IconName::ChevronRight).size(px(13.)).text_color(c.muted))
                    .into_any_element(),
            );
        }

        let task_views = teams::load_all_task_views(&self.paths, &root_id);
        let task_rows: Vec<AnyElement> = task_views
            .iter()
            .map(|tk| {
                let (pill_label, pill_color) = match tk.status {
                    teams::TeamTaskStatus::InProgress => (t("In progress"), c.accent),
                    teams::TeamTaskStatus::Completed => (t("Done"), c.running),
                    teams::TeamTaskStatus::Pending if !tk.ready => (t("Blocked"), gpui::rgb(0xd93d42).into()),
                    _ => (t("To do"), c.muted),
                };
                let owner_text = tk.owner_display().unwrap_or("").to_string();
                let mut meta_parts: Vec<String> = Vec::new();
                if !tk.blocked_by.is_empty() {
                    meta_parts.push(format!("⇐ {}", tk.blocked_by.join(", ")));
                }
                if !tk.write_scopes.is_empty() {
                    meta_parts.push(tk.write_scopes.join(", "));
                }
                let meta_line = meta_parts.join(" · ");
                let warn_line = tk.write_scope_warnings.join(" · ");
                div()
                    .id(SharedString::from(format!("team-task-{}", tk.id)))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if warn_line.is_empty() { c.border } else { gpui::rgb(0xd97706).into() })
                    .bg(c.card)
                    .text_size(px(12.5))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_none()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(5.))
                                    .bg(c.hover)
                                    .text_size(px(11.))
                                    .text_color(pill_color)
                                    .child(pill_label),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_color(if tk.status == teams::TeamTaskStatus::Completed { c.muted } else { c.text })
                                    .child(tk.subject.clone()),
                            )
                            .when(!owner_text.is_empty(), |d| {
                                d.child(div().flex_none().text_size(px(11.)).text_color(c.muted).child(owner_text))
                            }),
                    )
                    .when(!meta_line.is_empty(), |d| {
                        d.child(div().truncate().text_size(px(11.)).text_color(c.muted).child(meta_line))
                    })
                    .when(!warn_line.is_empty(), |d| {
                        d.child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(gpui::rgb(0xd97706))
                                .child(format!("⚠ {warn_line}")),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        Some(
            div()
                .id("team-popover-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(MouseButton::Left, cx.listener(|app, _, _, cx| {
                    app.team_popover = None;
                    cx.notify();
                }))
                .child(deferred(
                    anchored()
                        .anchor(gpui::Anchor::TopLeft)
                        .position(pop.at)
                        .snap_to_window_with_margin(px(10.))
                        .child(
                            div()
                                .id("team-popover-card")
                                .occlude()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .flex()
                                .flex_col()
                                .gap(px(12.))
                                .w(px(360.))
                                .max_h(px(520.))
                                .overflow_y_scroll()
                                .p(px(16.))
                                .rounded(px(14.))
                                .bg(c.card)
                                .border_1()
                                .border_color(c.border)
                                .shadow_lg()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(8.))
                                        .child(div().text_size(px(13.5)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(c.text).child(t("Members")))
                                        .children(member_cards),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(8.))
                                        .pt(px(8.))
                                        .border_t_1()
                                        .border_color(c.border)
                                        .map(|d| {
                                            if task_rows.is_empty() {
                                                d.child(
                                                    div()
                                                        .py(px(2.))
                                                        .text_size(px(12.5))
                                                        .text_color(c.muted)
                                                        .child(t("No shared tasks yet. Create them via chat.")),
                                                )
                                            } else {
                                                d.child(div().text_size(px(13.5)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(c.text).child(t("Shared tasks")))
                                                    .children(task_rows)
                                            }
                                        }),
                                )
                                .when(!team.messages.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(5.))
                                            .pt(px(8.))
                                            .border_t_1()
                                            .border_color(c.border)
                                            .child(div().text_size(px(13.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(c.text).child(t("Team messages")))
                                            .children(team.messages.iter().rev().take(6).rev().map(|m| {
                                                div()
                                                    .px(px(8.))
                                                    .py(px(5.))
                                                    .rounded(px(7.))
                                                    .bg(c.side_bg)
                                                    .text_size(px(12.))
                                                    .text_color(c.text)
                                                    .child(format!("{} → {}: {}", m.from, m.to, m.body))
                                            })),
                                    )
                                }),
                        ),
                ))
                .into_any_element(),
        )
    }
}
