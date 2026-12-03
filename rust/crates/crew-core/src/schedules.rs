//! Scheduled / automated tasks: Crew's own recurring tasks in `<data_dir>/schedules.json` plus
//! Codex automations discovered from `<codex_home>/automations/*/automation.toml`.

use std::path::{Path, PathBuf};

use chrono::{Datelike, Local, TimeZone, Timelike};
use serde::{Deserialize, Serialize};

use crate::config::Paths;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Active,
    Paused,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskSource {
    Crew,
    Codex,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledTask {
    pub id: String,
    pub name: String,
    pub prompt: String,
    /// `"claude"`, `"codex"`, `"agy"`, or `"provider:<id>"`.
    pub agent: String,
    #[serde(default)]
    pub model: String,
    pub cwd: String,
    /// `"every 30m"`, `"every 1h"`, `"daily 09:00"`, `"RRULE:..."`, or 5-field cron.
    pub schedule: String,
    pub status: TaskStatus,
    pub source: TaskSource,
    #[serde(default)]
    pub last_run_at: i64,
    #[serde(default)]
    pub next_run_at: i64,
    #[serde(default)]
    pub last_run_id: Option<String>,
    #[serde(default)]
    pub last_status: String,
}

pub fn file(paths: &Paths) -> PathBuf {
    paths.data_dir.join("schedules.json")
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Loads Crew's saved scheduled tasks plus any Codex automations on disk.
pub fn load_all(paths: &Paths) -> Vec<ScheduledTask> {
    let mut tasks = load_crew(paths);
    let now = now_ms();
    for t in &mut tasks {
        if t.status == TaskStatus::Active && t.next_run_at <= 0 {
            t.next_run_at = compute_next_run(&t.schedule, now).unwrap_or(0);
        }
    }
    tasks.extend(load_codex_automations(paths, now));
    tasks
}

pub fn load_crew(paths: &Paths) -> Vec<ScheduledTask> {
    let Ok(text) = std::fs::read_to_string(file(paths)) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<ScheduledTask>>(text.trim_start_matches('\u{feff}')).unwrap_or_default()
}

pub fn save_crew(paths: &Paths, tasks: &[ScheduledTask]) -> anyhow::Result<()> {
    let only_crew: Vec<&ScheduledTask> = tasks.iter().filter(|t| t.source == TaskSource::Crew).collect();
    std::fs::create_dir_all(&paths.data_dir)?;
    let path = file(paths);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&only_crew)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Discovers Codex Desktop automations in `<codex_home>/automations/*/automation.toml`.
fn load_codex_automations(paths: &Paths, now: i64) -> Vec<ScheduledTask> {
    let root = paths.codex_home.join("automations");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let toml_path = entry.path().join("automation.toml");
        if !toml_path.is_file() {
            continue;
        }
        if let Some(task) = parse_codex_toml(&toml_path, now) {
            out.push(task);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn unquote_toml_str(s: &str) -> String {
    let s = s.trim();
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        serde_json::from_str::<String>(s).unwrap_or_else(|_| s[1..s.len() - 1].to_string())
    } else if s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2 {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn parse_codex_toml(path: &Path, now: i64) -> Option<ScheduledTask> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut id = path.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut name = String::new();
    let mut prompt = String::new();
    let mut status_str = String::new();
    let mut rrule = String::new();
    let mut model = String::new();
    let mut cwd = String::new();
    for line in text.lines() {
        let line = line.trim();
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim();
        let v = v.trim();
        match k {
            "id" => id = unquote_toml_str(v),
            "name" => name = unquote_toml_str(v),
            "prompt" => prompt = unquote_toml_str(v),
            "status" => status_str = unquote_toml_str(v),
            "rrule" => rrule = unquote_toml_str(v),
            "model" => model = unquote_toml_str(v),
            "cwds" => {
                if let Ok(arr) = serde_json::from_str::<Vec<String>>(v) {
                    if let Some(first) = arr.into_iter().next() {
                        cwd = first;
                    }
                }
            }
            _ => {}
        }
    }
    if name.is_empty() && prompt.is_empty() {
        return None;
    }
    let status = match status_str.to_ascii_uppercase().as_str() {
        "ACTIVE" | "RUNNING" | "ENABLED" => TaskStatus::Active,
        "STOPPED" | "DISABLED" => TaskStatus::Stopped,
        _ => TaskStatus::Paused,
    };
    let next_run_at = if status == TaskStatus::Active {
        compute_next_run(&rrule, now).unwrap_or(0)
    } else {
        0
    };
    Some(ScheduledTask {
        id,
        name: if name.is_empty() { "Codex Automation".into() } else { name },
        prompt,
        agent: "codex".into(),
        model,
        cwd,
        schedule: rrule,
        status,
        source: TaskSource::Codex,
        last_run_at: 0,
        next_run_at,
        last_run_id: None,
        last_status: String::new(),
    })
}

/// Updates `status = "..."` in a Codex automation's `automation.toml` without touching other fields.
pub fn set_codex_status(paths: &Paths, id: &str, status: TaskStatus) -> anyhow::Result<()> {
    let root = paths.codex_home.join("automations");
    let direct = root.join(id).join("automation.toml");
    let target = if direct.is_file() {
        direct
    } else {
        std::fs::read_dir(&root)?
            .flatten()
            .map(|e| e.path().join("automation.toml"))
            .find(|p| parse_codex_toml(p, 0).is_some_and(|t| t.id == id))
            .ok_or_else(|| anyhow::anyhow!("Codex automation not found"))?
    };
    let text = std::fs::read_to_string(&target)?;
    let value = match status {
        TaskStatus::Active => "ACTIVE",
        TaskStatus::Paused => "PAUSED",
        TaskStatus::Stopped => "PAUSED",
    };
    let mut replaced = false;
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| {
            let trimmed = l.trim_start();
            if trimmed.starts_with("status") && trimmed[6..].trim_start().starts_with('=') {
                replaced = true;
                format!("status = \"{value}\"")
            } else {
                l.to_string()
            }
        })
        .collect();
    if !replaced {
        lines.push(format!("status = \"{value}\""));
    }
    let out = format!("{}\n", lines.join("\n"));
    let tmp = target.with_extension("toml.tmp");
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, &target)?;
    Ok(())
}

/// Moves a Codex automation folder to the Recycle Bin.
pub fn delete_codex(paths: &Paths, id: &str) -> anyhow::Result<()> {
    let root = paths.codex_home.join("automations");
    let direct = root.join(id);
    let target_dir = if direct.join("automation.toml").is_file() {
        direct
    } else {
        std::fs::read_dir(&root)?
            .flatten()
            .map(|e| e.path())
            .find(|dir| parse_codex_toml(&dir.join("automation.toml"), 0).is_some_and(|t| t.id == id))
            .ok_or_else(|| anyhow::anyhow!("Codex automation not found"))?
    };
    trash::delete(&target_dir).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(())
}

/// Computes the next fire timestamp (epoch ms) strictly after `from_ms`.
/// Supports:
/// - `every <N>m` / `every <N>h`
/// - `daily HH:MM`
/// - `RRULE:FREQ=DAILY;BYHOUR=H;BYMINUTE=M` / `RRULE:FREQ=HOURLY;INTERVAL=N`
/// - 5-field cron: `*/N * * * *`, `M */N * * *`, `M H * * *`
pub fn compute_next_run(schedule: &str, from_ms: i64) -> Option<i64> {
    let s = schedule.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("every ") {
        let rest = rest.trim();
        if let Some(mins) = rest.strip_suffix('m').and_then(|n| n.trim().parse::<i64>().ok()).filter(|n| *n > 0) {
            return Some(from_ms + mins * 60_000);
        }
        if let Some(hours) = rest.strip_suffix('h').and_then(|n| n.trim().parse::<i64>().ok()).filter(|n| *n > 0) {
            return Some(from_ms + hours * 3_600_000);
        }
    }
    if let Some(rest) = lower.strip_prefix("daily ") {
        if let Some((h, m)) = parse_hhmm(rest.trim()) {
            return next_daily_local(from_ms, h, m);
        }
    }
    if let Some(rest) = s.strip_prefix("RRULE:").or_else(|| s.strip_prefix("rrule:")) {
        let mut freq = "";
        let mut hour: Option<u32> = None;
        let mut minute: Option<u32> = None;
        let mut interval: i64 = 1;
        for part in rest.split(';') {
            let Some((k, v)) = part.split_once('=') else { continue };
            match k.trim().to_ascii_uppercase().as_str() {
                "FREQ" => freq = v.trim(),
                "BYHOUR" => hour = v.trim().parse().ok(),
                "BYMINUTE" => minute = v.trim().parse().ok(),
                "INTERVAL" => interval = v.trim().parse().unwrap_or(1).max(1),
                _ => {}
            }
        }
        if freq.eq_ignore_ascii_case("DAILY") {
            return next_daily_local(from_ms, hour.unwrap_or(9), minute.unwrap_or(0));
        }
        if freq.eq_ignore_ascii_case("HOURLY") {
            return Some(from_ms + interval * 3_600_000);
        }
        if freq.eq_ignore_ascii_case("MINUTELY") {
            return Some(from_ms + interval * 60_000);
        }
    }
    // 5-field cron: "M H * * *" or "*/N * * * *"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() == 5 {
        if let Some(step) = parts[0].strip_prefix("*/").and_then(|n| n.parse::<i64>().ok()).filter(|n| *n > 0) {
            return Some(from_ms + step * 60_000);
        }
        if let Some(step) = parts[1].strip_prefix("*/").and_then(|n| n.parse::<i64>().ok()).filter(|n| *n > 0) {
            return Some(from_ms + step * 3_600_000);
        }
        if let (Ok(m), Ok(h)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
            if h < 24 && m < 60 {
                return next_daily_local(from_ms, h, m);
            }
        }
    }
    None
}

fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (u32, u32) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

fn next_daily_local(from_ms: i64, hour: u32, minute: u32) -> Option<i64> {
    let dt = Local.timestamp_millis_opt(from_ms).single()?;
    let today = Local
        .with_ymd_and_hms(dt.year(), dt.month(), dt.day(), hour, minute, 0)
        .earliest()?;
    let target = if today.timestamp_millis() > from_ms {
        today
    } else {
        today + chrono::Duration::days(1)
    };
    Some(target.timestamp_millis())
}

/// Human-readable description of a schedule expression.
pub fn format_schedule(schedule: &str, zh: bool) -> String {
    let s = schedule.trim();
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("every ") {
        let rest = rest.trim();
        if let Some(mins) = rest.strip_suffix('m').and_then(|n| n.trim().parse::<u64>().ok()) {
            return if zh { format!("每 {mins} 分钟") } else { format!("Every {mins}m") };
        }
        if let Some(hours) = rest.strip_suffix('h').and_then(|n| n.trim().parse::<u64>().ok()) {
            return if zh { format!("每 {hours} 小时") } else { format!("Every {hours}h") };
        }
    }
    if let Some(rest) = lower.strip_prefix("daily ") {
        if let Some((h, m)) = parse_hhmm(rest.trim()) {
            return if zh { format!("每天 {h:02}:{m:02}") } else { format!("Daily at {h:02}:{m:02}") };
        }
    }
    if let Some(rest) = s.strip_prefix("RRULE:").or_else(|| s.strip_prefix("rrule:")) {
        let mut freq = "";
        let mut hour: u32 = 9;
        let mut minute: u32 = 0;
        let mut interval: u32 = 1;
        for part in rest.split(';') {
            let Some((k, v)) = part.split_once('=') else { continue };
            match k.trim().to_ascii_uppercase().as_str() {
                "FREQ" => freq = v.trim(),
                "BYHOUR" => hour = v.trim().parse().unwrap_or(9),
                "BYMINUTE" => minute = v.trim().parse().unwrap_or(0),
                "INTERVAL" => interval = v.trim().parse().unwrap_or(1).max(1),
                _ => {}
            }
        }
        if freq.eq_ignore_ascii_case("DAILY") {
            return if zh { format!("每天 {hour:02}:{minute:02}") } else { format!("Daily at {hour:02}:{minute:02}") };
        }
        if freq.eq_ignore_ascii_case("HOURLY") {
            return if zh { format!("每 {interval} 小时") } else { format!("Every {interval}h") };
        }
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() == 5 {
        if let Some(step) = parts[0].strip_prefix("*/").and_then(|n| n.parse::<u64>().ok()) {
            return if zh { format!("每 {step} 分钟") } else { format!("Every {step}m") };
        }
        if let (Ok(m), Ok(h)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
            if h < 24 && m < 60 {
                return if zh { format!("每天 {h:02}:{m:02}") } else { format!("Daily at {h:02}:{m:02}") };
            }
        }
    }
    s.to_string()
}

pub fn format_time(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| format!("{:02}-{:02} {:02}:{:02}", dt.month(), dt.day(), dt.hour(), dt.minute()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_loads_and_toggles_schedules() {
        let d = std::env::temp_dir().join(format!("crew-sched-{}", uuid::Uuid::new_v4()));
        let paths = Paths { home: d.clone(), data_dir: d.join("data"), codex_home: d.join(".codex") };
        let codex_dir = paths.codex_home.join("automations").join("daily-sync");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("automation.toml"),
            "version = 1\nid = \"daily-sync\"\nname = \"每日同步\"\nprompt = \"sync\"\nstatus = \"PAUSED\"\nrrule = \"RRULE:FREQ=DAILY;BYHOUR=9;BYMINUTE=0\"\ncwds = [\"C:\\\\work\"]\n",
        )
        .unwrap();

        let crew_task = ScheduledTask {
            id: "t1".into(),
            name: "检查构建".into(),
            prompt: "check build".into(),
            agent: "claude".into(),
            model: String::new(),
            cwd: "C:\\work".into(),
            schedule: "every 30m".into(),
            status: TaskStatus::Active,
            source: TaskSource::Crew,
            last_run_at: 0,
            next_run_at: 0,
            last_run_id: None,
            last_status: String::new(),
        };
        save_crew(&paths, &[crew_task]).unwrap();

        let all = load_all(&paths);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].source, TaskSource::Crew);
        assert!(all[0].next_run_at > 0);
        assert_eq!(all[1].source, TaskSource::Codex);
        assert_eq!(all[1].status, TaskStatus::Paused);

        set_codex_status(&paths, "daily-sync", TaskStatus::Active).unwrap();
        let all2 = load_all(&paths);
        assert_eq!(all2[1].status, TaskStatus::Active);
        assert_eq!(format_schedule("RRULE:FREQ=DAILY;BYHOUR=9;BYMINUTE=0", true), "每天 09:00");
        assert_eq!(format_schedule("every 15m", true), "每 15 分钟");
        assert!(compute_next_run("*/10 * * * *", 1_000_000) == Some(1_600_000));
        let _ = std::fs::remove_dir_all(d);
    }
}
