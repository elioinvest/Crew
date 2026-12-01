//! How the agents' CLIs start. Crew runs them and never bundles them.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::config::{Config, Paths};
use crate::env::split_args;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// What a session needs started. A new Claude session is told its id; Codex picks its own, so a new
/// Codex session is matched to its file later by folder and start time.
pub fn agent_argv(config: &Config, paths: &Paths, agent: &str, id: &str, resume: bool, prompt: Option<&str>) -> Vec<String> {
    agent_argv_on(config, paths, agent, id, resume, prompt, &[])
}

/// The settings Claude sessions start with, for the status line that reports plan usage.
pub fn statusline_settings(paths: &Paths) -> PathBuf {
    paths.data_dir.join("crew-claude-settings-rs.json")
}

/// `pre`: arguments a custom provider adds, right after the command.
pub fn agent_argv_on(config: &Config, paths: &Paths, agent: &str, id: &str, resume: bool, prompt: Option<&str>, pre: &[String]) -> Vec<String> {
    // One line for cmd.exe.
    static LINE_BREAK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\r?\n\s*").unwrap());
    let first: Vec<String> = match prompt {
        Some(p) if !resume && !p.is_empty() => vec![LINE_BREAK.replace_all(p, " ").into_owned()],
        _ => vec![],
    };
    let command = |key: &str, default: &str| {
        let c = config.str(key);
        if c.is_empty() { default.to_string() } else { c.to_string() }
    };
    if agent == "agy" {
        let mut v = vec![command("agyCommand", "agy")];
        let extra = split_args(config.str("agyArgs"));
        let has_mode_flag = extra.iter().any(|a| {
            a == "--mode" || a.starts_with("--mode=") || a == "--dangerously-skip-permissions"
        });
        if !has_mode_flag {
            match config.str("agyMode") {
                "bypassPermissions" => v.push("--dangerously-skip-permissions".into()),
                "auto" => {
                    v.push("--mode".into());
                    v.push("auto".into());
                }
                "acceptEdits" => {
                    v.push("--mode".into());
                    v.push("accept-edits".into());
                }
                "plan" => {
                    v.push("--mode".into());
                    v.push("plan".into());
                }
                _ => {}
            }
        }
        v.extend(extra);
        if resume {
            v.push("--conversation".into());
            v.push(id.into());
        } else if !first.is_empty() {
            v.push("-i".into());
            v.extend(first);
        }
        return v;
    }
    if agent == "codex" {
        let extra = split_args(config.str("codexArgs"));
        let mut v = vec![command("codexCommand", "codex")];
        v.extend_from_slice(pre);
        if resume {
            v.push("resume".into());
            v.extend(extra);
            v.push(id.into());
        } else {
            v.extend(extra);
            v.extend(first);
        }
        return v;
    }
    let mut v = vec![command("claudeCommand", "claude")];
    v.extend_from_slice(pre);
    if config.bool("showUsage") {
        // The status line that reports plan usage, which crew-service sets up at startup.
        let settings = statusline_settings(paths);
        if settings.exists() {
            v.push("--settings".into());
            v.push(settings.to_string_lossy().to_string());
        }
    }
    v.extend(split_args(config.str("extraArgs")));
    if resume {
        v.push("--resume".into());
        v.push(id.into());
    } else {
        v.push("--session-id".into());
        v.push(id.into());
        v.extend(first);
    }
    v
}

const CMDLINE_VAR: &str = "CREW_CMDLINE";

/// The CLIs are usually .cmd shims on Windows, so they go through cmd.exe, which resolves PATHEXT.
/// cmd.exe needs the line exactly as written, but the pty quotes what it's given, so the line goes
/// in a variable that cmd.exe expands: a quoted program path survives, and a % in a prompt isn't
/// expanded a second time.
pub fn shell_command(argv: &[String]) -> Launch {
    let quote = |a: &String| {
        if a.is_empty() || a.contains(|c: char| c.is_whitespace() || "&|<>^()".contains(c)) { format!("\"{a}\"") } else { a.clone() }
    };
    let line = argv.iter().map(quote).collect::<Vec<_>>().join(" ");
    Launch {
        program: std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into()),
        args: vec!["/d".into(), "/c".into(), format!("%{CMDLINE_VAR}%")],
        env: vec![(CMDLINE_VAR.into(), line)],
    }
}

/// While working, Claude and Codex keep a status line above the prompt: Claude "✻ Cogitating… (12s ·
/// esc to interrupt)", Codex "• Working (5s • esc to interrupt)". It's gone once the turn ends.
pub fn is_busy(screen: &[String]) -> bool {
    static STATUS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^\s*[^\sA-Za-z0-9_]\s+[A-Za-z0-9_][A-Za-z0-9_-]*…\s*\(\d").unwrap());
    let text = screen[screen.len().saturating_sub(14)..].join("
");
    text.to_lowercase().contains("esc to interrupt") || STATUS.is_match(&text)
}

/// agy draws its composer after the transcript, which may leave blank rows below it in inline mode.
pub fn is_agy_busy(screen: &[String]) -> bool {
    static CANCEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|[·•|]\s*|\s{2,}|\(\s*)esc\s+to\s+(?:cancel|interrupt)(?:$|\s|[·•|)])").unwrap()
    });
    static SPINNER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^[\u2801-\u28ff]\s+(?:thinking|working|generating)(?:\.{3}|…|\s*\(|$)").unwrap()
    });

    let Some(last) = screen.iter().rposition(|line| !line.trim().is_empty()) else {
        return false;
    };
    let tail = &screen[last.saturating_sub(13)..=last];
    // These prompts can show "esc to cancel" even while agy is waiting for a selection.
    if tail.iter().rev().take(6).any(|line| {
        let line = line.trim_start().to_ascii_lowercase();
        line.starts_with("↑/↓ navigate")
            || line.starts_with("↑↓ navigate")
            || line.starts_with("requesting permission for:")
            || line.starts_with("do you want to proceed?")
            || matches!(line.trim_end(), "switch model" | "set effort")
    }) {
        return false;
    }

    for line in tail.iter().rev() {
        let line = line.trim();
        if CANCEL.is_match(line) {
            return true;
        }
        // An idle footer supersedes status text left above it in the transcript.
        if line.to_ascii_lowercase().starts_with("? for shortcuts") {
            return false;
        }
        if SPINNER.is_match(line) {
            return true;
        }
    }
    false
}

/// Where a session starts: its folder if that's still there, else the home folder.
pub fn work_dir(cwd: Option<&Path>, paths: &Paths) -> std::path::PathBuf {
    match cwd {
        Some(c) if c.exists() => c.to_path_buf(),
        _ => paths.home.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(json: serde_json::Value) -> (Config, Paths) {
        let d = std::env::temp_dir().join(format!("crew-agents-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let paths = Paths { home: d.clone(), data_dir: d.clone(), codex_home: d.join(".codex") };
        std::fs::write(paths.config_file(), json.to_string()).unwrap();
        (Config::load(&paths), paths)
    }

    #[test]
    fn claude_new_and_resume() {
        let (c, p) = cfg(serde_json::json!({"extraArgs":"--model opus"}));
        assert_eq!(agent_argv(&c, &p, "claude", "id1", false, Some("do\n  it")), ["claude", "--model", "opus", "--session-id", "id1", "do it"]);
        assert_eq!(agent_argv(&c, &p, "claude", "id1", true, Some("ignored")), ["claude", "--model", "opus", "--resume", "id1"]);
    }

    #[test]
    fn codex_new_and_resume() {
        let (c, p) = cfg(serde_json::json!({"codexArgs":"-m gpt-5.5"}));
        assert_eq!(agent_argv(&c, &p, "codex", "id2", false, None), ["codex", "-m", "gpt-5.5"]);
        assert_eq!(agent_argv(&c, &p, "codex", "id2", true, None), ["codex", "resume", "-m", "gpt-5.5", "id2"]);
    }

    #[test]
    fn agy_new_and_resume() {
        let (c, p) = cfg(serde_json::json!({"agyArgs":"--model flash"}));
        assert_eq!(agent_argv(&c, &p, "agy", "id3", false, None), ["agy", "--model", "flash"]);
        assert_eq!(agent_argv(&c, &p, "agy", "id3", false, Some("hi\nthere")), ["agy", "--model", "flash", "-i", "hi there"]);
        assert_eq!(agent_argv(&c, &p, "agy", "id3", true, Some("ignored")), ["agy", "--model", "flash", "--conversation", "id3"]);

        let (c, p) = cfg(serde_json::json!({"agyMode":"bypassPermissions"}));
        assert_eq!(agent_argv(&c, &p, "agy", "id3", true, None), ["agy", "--dangerously-skip-permissions", "--conversation", "id3"]);

        let (c, p) = cfg(serde_json::json!({"agyMode":"auto"}));
        assert_eq!(agent_argv(&c, &p, "agy", "id3", false, None), ["agy", "--mode", "auto"]);

        let (c, p) = cfg(serde_json::json!({"agyMode":"bypassPermissions","agyArgs":"--mode plan"}));
        assert_eq!(agent_argv(&c, &p, "agy", "id3", false, None), ["agy", "--mode", "plan"]);
    }

    #[test]
    fn a_program_in_a_folder_with_spaces_gets_its_arguments_unchanged() {
        let d = std::env::temp_dir().join(format!("crew agents {}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let shim = d.join("fake agent.cmd");
        std::fs::write(&shim, "@echo off\r\necho [%1] [%2] [%3]\r\n").unwrap();
        let l = shell_command(&[shim.to_string_lossy().to_string(), "plain".into(), "two words & 100%PATH%".into(), "a&b".into()]);
        let out = std::process::Command::new(&l.program).args(&l.args).envs(l.env.iter().map(|(k, v)| (k, v))).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(text.trim(), r#"[plain] ["two words & 100%PATH%"] ["a&b"]"#, "{}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn busy_comes_from_the_status_line_near_the_bottom() {
        let at_bottom = |line: &str| {
            let mut v = vec![String::new(); 30];
            v[28] = line.to_string();
            v
        };
        assert!(is_busy(&at_bottom("✻ Cogitating… (12s · esc to interrupt)")));
        assert!(is_busy(&at_bottom("• Working (5s • ESC to interrupt)")));
        assert!(is_busy(&at_bottom("  ✶ Thinking… (3s)")));
        assert!(!is_busy(&at_bottom("> ready for your prompt")));
        let mut high = vec![String::new(); 30];
        high[2] = "esc to interrupt".into();
        assert!(!is_busy(&high), "old text higher up doesn't count");
    }

    #[test]
    fn agy_busy_uses_live_status_and_ignores_menus() {
        let busy = |lines: &[&str]| is_agy_busy(&lines.iter().map(|line| (*line).into()).collect::<Vec<_>>());
        let mut inline = vec!["⣽ Thinking... (3s)", "─────", ">", "─────", "esc to cancel    Gemini"];
        inline.extend([""; 24]);
        assert!(busy(&inline));
        assert!(busy(&["⣽ Working..."]));
        assert!(busy(&["Queue · Esc to cancel"]));
        assert!(!busy(&["⣽ Working...", "esc to cancel", "─────", ">", "─────", "? for shortcuts    Gemini"]));
        assert!(!busy(&["Switch Model", "> Gemini", "↑/↓ Navigate · esc to cancel"]));
        assert!(!busy(&["Requesting permission for:", "esc to cancel"]));
        assert!(!busy(&["The hint says esc to cancel the operation."]));
    }

    #[test]
    fn custom_command() {
        let (c, p) = cfg(serde_json::json!({"claudeCommand":"my-claude"}));
        assert_eq!(agent_argv(&c, &p, "claude", "x", true, None)[0], "my-claude");
    }
}
