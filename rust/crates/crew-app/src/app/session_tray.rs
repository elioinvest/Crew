//! Top-right floating "Active sessions" card: collects all running and recently
//! finished sessions in one compact overlay so the user can monitor progress and
//! switch between many concurrent sessions with one click. Clicking a row jumps
//! to that session and dismisses it from the card (as does clicking `×`); the
//! session automatically reappears the next time it starts running again.

use super::*;

#[derive(Clone, Debug)]
pub(super) struct SessionTrayEntry {
    pub(super) key: u64,
    pub(super) running: bool,
    pub(super) dismissed: bool,
}

impl CrewApp {
    /// Updates the floating active-session card on running/idle transitions.
    /// Rising edge (`false -> true`) always resurfaces the session at the top.
    /// Falling edge (`true -> false`) keeps it visible as "Done" unless dismissed.
    pub(super) fn sync_session_activity(&mut self, key: u64, running: bool) {
        // Hidden sub-agent child PTYs are shown in the Agent Team / run cards instead.
        if self.open.iter().any(|o| o.key == key && o.child_parent_id.is_some()) {
            return;
        }
        if let Some(pos) = self.session_tray.iter().position(|e| e.key == key) {
            let was_running = self.session_tray[pos].running;
            self.session_tray[pos].running = running;
            if !was_running && running {
                let mut entry = self.session_tray.remove(pos);
                entry.dismissed = false;
                self.session_tray.insert(0, entry);
            }
        } else if running {
            self.session_tray.insert(
                0,
                SessionTrayEntry {
                    key,
                    running: true,
                    dismissed: false,
                },
            );
        }
    }

    pub(super) fn forget_session_tray(&mut self, key: u64) {
        self.session_tray.retain(|e| e.key != key);
    }

    fn dismiss_session_tray(&mut self, key: u64, cx: &mut Context<Self>) {
        if let Some(e) = self.session_tray.iter_mut().find(|e| e.key == key) {
            e.dismissed = true;
            cx.notify();
        }
    }

    fn dismiss_all_session_tray(&mut self, cx: &mut Context<Self>) {
        for e in &mut self.session_tray {
            e.dismissed = true;
        }
        cx.notify();
    }

    fn tray_session_info(&self, key: u64) -> Option<(String, &'static str)> {
        if let Some(o) = self.open.iter().find(|o| o.key == key && o.child_parent_id.is_none()) {
            let title = o
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    o.cwd
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| t("New session").to_string());
            let tag = match o.agent.as_str() {
                "claude" => "Claude",
                "codex" => "Codex",
                "agy" => "Antigravity",
                "ssh" => "SSH",
                _ => "Custom",
            };
            return Some((title, tag));
        }
        if let Some(c) = self.harness_chats.iter().find(|c| c.key == key) {
            let title = self
                .harness_sessions
                .iter()
                .find(|s| s.id == c.id)
                .map(|s| s.title.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    c.cwd
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| t("New session").to_string());
            return Some((title, "Custom"));
        }
        None
    }

    pub(super) fn render_session_tray(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let visible: Vec<(u64, bool, String, &'static str)> = self
            .session_tray
            .iter()
            .filter(|e| !e.dismissed)
            .filter_map(|e| {
                let (title, tag) = self.tray_session_info(e.key)?;
                Some((e.key, e.running, title, tag))
            })
            .collect();
        if visible.is_empty() {
            return None;
        }
        let c = self.colors;
        let focused = self.layout.focused_session();
        let running_n = visible.iter().filter(|(_, r, ..)| *r).count();
        let header_badge = if running_n > 0 {
            if crate::i18n::zh() {
                format!("{running_n} 进行中")
            } else {
                format!("{running_n} running")
            }
        } else {
            visible.len().to_string()
        };

        let rows: Vec<AnyElement> = visible
            .into_iter()
            .map(|(key, running, title, tag)| {
                let is_current = focused == Some(key) && self.tool_page.is_none() && self.viewing_subagent.is_none();
                div()
                    .id(SharedString::from(format!("session-tray-row-{key}")))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if is_current { c.accent.opacity(0.35) } else { c.border })
                    .bg(c.card)
                    .cursor_pointer()
                    .hover(move |s| s.bg(c.hover))
                    .on_click(cx.listener(move |app, _, window, cx| {
                        app.dismiss_session_tray(key, cx);
                        app.show(key, window, cx);
                    }))
                    .map(|d| {
                        if running {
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
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .truncate()
                                            .text_size(px(12.5))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(c.text)
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .px(px(5.))
                                            .py(px(0.5))
                                            .rounded(px(4.))
                                            .bg(c.hover)
                                            .text_size(px(10.))
                                            .text_color(c.muted)
                                            .child(tag),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(11.5))
                                    .text_color(if running { c.accent } else { c.running })
                                    .child(if running { t("In progress") } else { t("Done") }),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("session-tray-close-{key}")))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(20.))
                            .rounded(px(5.))
                            .text_color(c.muted)
                            .hover(move |s| s.bg(c.hover).text_color(c.text))
                            .on_click(cx.listener(move |app, _, _, cx| {
                                cx.stop_propagation();
                                app.dismiss_session_tray(key, cx);
                            }))
                            .child(Icon::new(IconName::Close).size(px(11.))),
                    )
                    .into_any_element()
            })
            .collect();

        Some(
            div()
                .id("active-sessions-tray")
                .w(px(280.))
                .max_h(px(300.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .p(px(10.))
                .rounded(px(12.))
                .bg(c.card)
                .border_1()
                .border_color(c.border)
                .shadow_lg()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(2.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(c.text)
                                .child(t("Active sessions")),
                        )
                        .child(
                            div()
                                .px(px(5.))
                                .py(px(0.5))
                                .rounded(px(99.))
                                .bg(if running_n > 0 { c.accent.opacity(0.14) } else { c.hover })
                                .text_size(px(10.5))
                                .text_color(if running_n > 0 { c.accent } else { c.muted })
                                .child(header_badge),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .id("session-tray-clear-all")
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(20.))
                                .rounded(px(5.))
                                .cursor_pointer()
                                .text_color(c.muted)
                                .hover(move |s| s.bg(c.hover).text_color(c.text))
                                .on_click(cx.listener(|app, _, _, cx| app.dismiss_all_session_tray(cx)))
                                .child(Icon::new(IconName::Close).size(px(11.))),
                        ),
                )
                .child(
                    div()
                        .id("active-sessions-tray-list")
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .max_h(px(240.))
                        .overflow_y_scroll()
                        .children(rows),
                )
                .into_any_element(),
        )
    }
}
