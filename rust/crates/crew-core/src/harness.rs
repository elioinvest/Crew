//! Custom model sessions run on DeepSeek Harness's agent (MIT; github.com/deepseek-ai/deepseek-harness)
//! in its SDK mode: a `dsh --profile sdk` process per open session, driven over stdio JSON-RPC, with
//! Crew drawing the chat itself, the way Harness's own app does. Crew keeps a private copy of the
//! published package and a Harness home of its own in its data folder. Crew's custom providers are
//! handed to Harness as model providers, their keys passed in environment variables, never written to
//! its files; sessions are kept as plain JSONL logs, which is where the chat's history is read from.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::Paths;
use crate::providers::{self, Provider};
use crate::secrets;
use crate::sessions::{Project, Session};

/// The published release Crew installs.
pub const PACKAGE: &str = "@deepseek-ai/dsh@0.2.2-rc.5";

/// The agent name Crew files Harness sessions under.
pub const AGENT: &str = "harness";

/// The profile Crew runs: Harness's full agent behind its JSON-RPC server, no web app.
const PROFILE: &str = "sdk";

/// Where Crew's sessions are kept, as plain JSONL: apart from compressed ones (Harness's default), as a
/// folder holds only one kind.
const SESSIONS: &str = "sessions-plain";

/// Marks the patch Crew wrote; one the user changed by hand is left alone.
const MARK: &str = "# crew:providers";

pub fn runtime_dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join("harness").join("runtime")
}

/// Harness's home (DSH_HOME): its settings, sessions and credentials, apart from any of the user's.
pub fn home(paths: &Paths) -> PathBuf {
    paths.data_dir.join("harness").join("home")
}

/// The script `dsh` runs, once installed.
pub fn entry(paths: &Paths) -> Option<PathBuf> {
    let package = runtime_dir(paths).join("node_modules").join("@deepseek-ai").join("dsh");
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(package.join("package.json")).ok()?).ok()?;
    let bin = manifest.get("bin").and_then(|b| b.get("dsh").or(Some(b))).and_then(Value::as_str)?;
    Some(package.join(bin)).filter(|p| p.exists())
}

pub fn installed(paths: &Paths) -> bool {
    entry(paths).is_some()
}

/// The command that installs the release into Crew's private folder (never globally).
pub fn install_command(paths: &Paths) -> (PathBuf, Vec<String>) {
    let dir = runtime_dir(paths);
    (dir, vec!["install".into(), "--no-audit".into(), "--no-fund".into(), "--loglevel=error".into(), PACKAGE.into()])
}

/// Prepares the install folder: npm installs into the nearest folder with a package.json.
pub fn prepare_install(paths: &Paths) -> std::io::Result<PathBuf> {
    let dir = runtime_dir(paths);
    std::fs::create_dir_all(&dir)?;
    let manifest = dir.join("package.json");
    if !manifest.exists() {
        std::fs::write(&manifest, "{\"name\":\"crew-harness-runtime\",\"private\":true}\n")?;
    }
    Ok(dir)
}

/// Harness's name for a Crew provider's protocol (`@earendil-works/pi-ai` KnownApi).
fn api_of(protocol: &str) -> Option<&'static str> {
    match protocol {
        "chat" | "completions" | "openai" => Some("openai-completions"),
        "responses" => Some("openai-responses"),
        "anthropic" => Some("anthropic-messages"),
        "gemini" => Some("google-generative-ai"),
        _ => None,
    }
}

/// The environment variable a provider's key travels in.
fn key_env(id: &str) -> String {
    let id: String = id.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("CREW_HARNESS_KEY_{id}")
}

fn quoted(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// The profile patch: plain-text session logs (the chat's history), native Agent Teams mode, and Crew's providers.
fn profile_patch(list: &[Provider], team_enabled: bool) -> String {
    let mut out = format!(
        "{MARK}\n# Written by Crew: its custom model providers, native Agent Teams mode, and session logs kept as plain JSONL so Crew\n# can show their history. Edit this file and Crew leaves it to you.\n- id: session-persistence-jsonl\n  config:\n    root: !!js dshHomePath('{SESSIONS}')\n    compression: none\n- id: agent-team\n  config:\n    defaultEnabled: {}\n",
        if team_enabled { "true" } else { "false" }
    );
    let routes: Vec<&Provider> = list.iter().filter(|p| api_of(&p.protocol).is_some()).collect();
    if routes.is_empty() {
        return out;
    }
    out += "- id: llm-pi-ai\n  config:\n    providers:\n";
    for p in routes {
        let api = api_of(&p.protocol).unwrap_or("openai-responses");
        let base = if p.protocol == "anthropic" { providers::anthropic_base(&p.base_url).to_string() } else { p.base_url.trim_end_matches('/').to_string() };
        out += &format!("      {}:\n        name: {}\n        api: {api}\n        baseURL: {}\n        apiKeyEnv: {}\n", quoted(&p.id), quoted(&p.name), quoted(&base), key_env(&p.id));
        if !p.models.is_empty() {
            out += "        models:\n";
            for m in &p.models {
                out += &format!("          - id: {}\n            name: {}\n", quoted(&m.id), quoted(&m.name));
            }
        }
    }
    out
}

fn patch_file(paths: &Paths) -> PathBuf {
    home(paths).join("profiles").join(PROFILE).join("cordis.patch.yml")
}

/// Whether a patch file is Harness's untouched default (comments and an empty list) or Crew's own.
fn ours_to_write(text: &str) -> bool {
    if text.contains(MARK) {
        return true;
    }
    let body: String = text.lines().filter(|l| !l.trim_start().starts_with('#')).collect::<Vec<_>>().join("\n");
    matches!(body.trim(), "" | "[]")
}

/// Writes Crew's profile patch (unless the user has taken it over) and returns the environment the
/// providers' keys travel in.
pub fn sync_providers(paths: &Paths) -> Vec<(String, String)> {
    let list = providers::list(paths);
    let team_enabled = crate::config::Config::load(paths)
        .raw()
        .get("agentTeamEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let file = patch_file(paths);
    let current = std::fs::read_to_string(&file).unwrap_or_default();
    if ours_to_write(&current) {
        let text = profile_patch(&list, team_enabled);
        if text != current {
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tmp = file.with_extension("yml.crew-tmp");
            if std::fs::write(&tmp, &text).is_ok() {
                let _ = std::fs::rename(&tmp, &file);
            }
        }
    }
    list.iter().filter(|p| api_of(&p.protocol).is_some()).filter_map(|p| Some((key_env(&p.id), p.sealed().and_then(|k| secrets::unseal(paths, k))?))).collect()
}

/// The providers a custom model session can run on: (provider id, name, [(model id, model name)]).
pub fn routes(paths: &Paths) -> Vec<(String, String, Vec<(String, String)>)> {
    providers::list(paths)
        .into_iter()
        .filter(|p| api_of(&p.protocol).is_some())
        .map(|p| (p.id.clone(), p.name.clone(), p.models.iter().map(|m| (m.id.clone(), m.name.clone())).collect()))
        .collect()
}

// ---------- sessions on disk ----------

/// A Harness session as Crew's sidebar shows it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HarnessSession {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub running: bool,
    #[serde(default, rename = "updatedAt")]
    pub updated_at: f64,
    /// The custom model (Crew provider) it runs on.
    #[serde(default)]
    pub provider: Option<String>,
}

/// Where each session's chosen custom model is kept: { id: { provider, model } }.
pub fn routes_file(paths: &Paths) -> PathBuf {
    home(paths).join("crew-routes.json")
}

pub fn saved_route(paths: &Paths, id: &str) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(routes_file(paths)).ok()?).ok()?;
    let r = v.get(id)?;
    Some((r.get("provider")?.as_str()?.to_string(), r.get("model")?.as_str()?.to_string()))
}

pub fn save_route(paths: &Paths, id: &str, provider: &str, model: &str) {
    let file = routes_file(paths);
    let mut v: Value = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));
    v[id] = json!({ "provider": provider, "model": model });
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(file, v.to_string());
}

/// The newest log generation in a session's folder.
fn newest_log(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(u32, PathBuf)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        // session.jsonl (v0), session.vN.jsonl; compressed ones aren't readable here.
        let Some(stem) = name.strip_suffix(".jsonl") else { continue };
        let version = if stem == "session" { 0 } else { stem.strip_prefix("session.v").and_then(|v| v.parse().ok()).unwrap_or(0) };
        if best.as_ref().is_none_or(|(v, _)| version >= *v) {
            best = Some((version, e.path()));
        }
    }
    best.map(|(_, p)| p)
}

fn modified_ms(path: &Path) -> f64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0., |d| d.as_millis() as f64)
}

/// Reads one session's header and title; None for a subagent's session or one with nothing said yet.
fn read_session(file: &Path) -> Option<HarnessSession> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    let header: Value = serde_json::from_str(lines.next()?).ok()?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    if header.get("delegationDepth").and_then(Value::as_u64).unwrap_or(0) > 0 || header.get("parentId").is_some() || header.get("parentSession").is_some() {
        return None;
    }
    let mut title = String::new();
    let mut said = false;
    for line in lines {
        if line.contains("\"type\":\"session/title\"") {
            if let Some(t) = serde_json::from_str::<Value>(line).ok().and_then(|v| v.pointer("/data/title").and_then(Value::as_str).map(str::to_string)) {
                title = t;
            }
        } else if !said && line.contains("\"type\":\"user/message\"") && line.contains("\"source\":{\"kind\":\"user\"") {
            said = true;
        }
    }
    said.then(|| HarnessSession {
        id: header.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
        title,
        cwd: header.get("cwd").and_then(Value::as_str).unwrap_or("").to_string(),
        running: false,
        updated_at: modified_ms(file),
        provider: None,
    })
}

/// A child (sub-agent) session created under a parent Harness session.
#[derive(Clone, Debug, PartialEq)]
pub struct HarnessChildSession {
    pub id: String,
    pub parent_id: String,
    pub title: String,
    pub cwd: String,
    pub file: PathBuf,
    pub updated_at: f64,
}

fn read_child_session(file: &Path) -> Option<HarnessChildSession> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    let header: Value = serde_json::from_str(lines.next()?).ok()?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let parent_id = header
        .get("parentSessionId")
        .or_else(|| header.get("parentId"))
        .or_else(|| header.get("parentSession"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let mut title = String::new();
    for line in lines {
        if line.contains("\"type\":\"session/title\"") {
            if let Some(t) = serde_json::from_str::<Value>(line).ok().and_then(|v| v.pointer("/data/title").and_then(Value::as_str).map(str::to_string)) {
                title = t;
            }
        }
    }
    Some(HarnessChildSession {
        id: header.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
        parent_id,
        title,
        cwd: header.get("cwd").and_then(Value::as_str).unwrap_or("").to_string(),
        file: file.to_path_buf(),
        updated_at: modified_ms(file),
    })
}

/// Every child (sub-agent) session Harness has written under a parent session.
pub fn scan_child_sessions(paths: &Paths) -> Vec<HarnessChildSession> {
    let root = home(paths).join(SESSIONS);
    let mut out = Vec::new();
    let Ok(projects) = std::fs::read_dir(&root) else { return out };
    for project in projects.flatten().filter(|e| e.path().is_dir()) {
        let Ok(sessions) = std::fs::read_dir(project.path()) else { continue };
        for dir in sessions.flatten().filter(|e| e.path().is_dir()) {
            if let Some(c) = newest_log(&dir.path()).and_then(|f| read_child_session(&f)) {
                out.push(c);
            }
        }
    }
    out.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at));
    out
}

/// Every top-level session Harness has kept for Crew.
pub fn scan_sessions(paths: &Paths) -> Vec<HarnessSession> {
    let root = home(paths).join(SESSIONS);
    let mut out = Vec::new();
    let Ok(projects) = std::fs::read_dir(&root) else { return out };
    for project in projects.flatten().filter(|e| e.path().is_dir()) {
        let Ok(sessions) = std::fs::read_dir(project.path()) else { continue };
        for dir in sessions.flatten().filter(|e| e.path().is_dir()) {
            if let Some(s) = newest_log(&dir.path()).and_then(|f| read_session(&f)) {
                out.push(s);
            }
        }
    }
    let routes: Value = std::fs::read_to_string(routes_file(paths)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    for s in &mut out {
        s.provider = routes.get(&s.id).and_then(|r| r.get("provider")).and_then(Value::as_str).map(str::to_string);
    }
    out.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at));
    out
}

/// A session's log, found by its id.
pub fn log_file(paths: &Paths, id: &str) -> Option<PathBuf> {
    let root = home(paths).join(SESSIONS);
    for project in std::fs::read_dir(root).ok()?.flatten() {
        let Ok(sessions) = std::fs::read_dir(project.path()) else { continue };
        for dir in sessions.flatten() {
            if let Some(f) = newest_log(&dir.path()) {
                let first = std::fs::read_to_string(&f).ok().and_then(|t| t.lines().next().map(str::to_string)).unwrap_or_default();
                if serde_json::from_str::<Value>(&first).ok().and_then(|h| h.get("id").and_then(Value::as_str).map(|s| s == id)) == Some(true) {
                    return Some(f);
                }
            }
        }
    }
    None
}

/// A session's events, as kept in its log (the header left out).
pub fn read_events(file: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(file) else { return Vec::new() };
    text.lines().skip(1).filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Appends a `session/title` event to a Harness session's log.
pub fn rename_session(paths: &Paths, id: &str, title: &str) -> bool {
    let title = title.trim();
    if title.is_empty() {
        return false;
    }
    let Some(file) = log_file(paths, id) else { return false };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let line = json!({ "type": "session/title", "time": now, "data": { "title": title } });
    std::fs::OpenOptions::new()
        .append(true)
        .open(file)
        .and_then(|mut f| writeln!(f, "{line}"))
        .is_ok()
}

/// Moves a Harness session's folder to the Recycle Bin and drops its saved route.
pub fn delete_session(paths: &Paths, id: &str) -> Result<(), String> {
    let file = log_file(paths, id).ok_or("The session's log wasn't found.")?;
    let dir = file.parent().ok_or("The session's folder wasn't found.")?;
    trash::delete(dir).map_err(|e| e.to_string())?;
    let routes_path = routes_file(paths);
    if let Ok(text) = std::fs::read_to_string(&routes_path) {
        if let Ok(mut map) = serde_json::from_str::<serde_json::Map<String, Value>>(&text) {
            if map.remove(id).is_some() {
                let _ = std::fs::write(&routes_path, serde_json::to_string_pretty(&map).unwrap_or_default());
            }
        }
    }
    Ok(())
}

/// Clones a Harness session's log into a new top-level session with a fresh UUID and the same
/// custom provider/model route.
pub fn fork_session(paths: &Paths, id: &str) -> Result<String, String> {
    let src_file = log_file(paths, id).ok_or("The session's log wasn't found.")?;
    let src_dir = src_file.parent().ok_or("The session's folder wasn't found.")?;
    let project_dir = src_dir.parent().ok_or("The project folder wasn't found.")?;
    let text = std::fs::read_to_string(&src_file).map_err(|e| e.to_string())?;
    let mut lines = text.lines();
    let first = lines.next().ok_or("The session log is empty.")?;
    let mut header: Value = serde_json::from_str(first).map_err(|e| e.to_string())?;
    let new_id = uuid::Uuid::new_v4().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    if let Some(obj) = header.as_object_mut() {
        obj.insert("id".into(), json!(new_id));
        obj.insert("createdAt".into(), json!(now));
        obj.remove("parentSessionId");
        obj.insert("delegationDepth".into(), json!(0));
    }
    let dst_dir = project_dir.join(&new_id);
    std::fs::create_dir_all(&dst_dir).map_err(|e| e.to_string())?;
    let file_name = src_file.file_name().unwrap_or_else(|| std::ffi::OsStr::new("session.v4.jsonl"));
    let dst_file = dst_dir.join(file_name);
    let mut out = format!("{header}\n");
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    // Give the fork a clear title if the original had one.
    if let Some(orig) = read_session(&src_file) {
        if !orig.title.trim().is_empty() {
            let forked_title = format!("{} (Fork)", orig.title.trim());
            let title_event = json!({ "type": "session/title", "time": now, "data": { "title": forked_title } });
            out.push_str(&format!("{title_event}\n"));
        }
    }
    std::fs::write(&dst_file, out).map_err(|e| e.to_string())?;
    // Copy its provider/model route.
    let routes_path = routes_file(paths);
    if let Ok(rtext) = std::fs::read_to_string(&routes_path) {
        if let Ok(mut map) = serde_json::from_str::<serde_json::Map<String, Value>>(&rtext) {
            if let Some(route) = map.get(id).cloned() {
                map.insert(new_id.clone(), route);
                let _ = std::fs::write(&routes_path, serde_json::to_string_pretty(&map).unwrap_or_default());
            }
        }
    }
    Ok(new_id)
}

fn same_folder(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
}

/// Files Harness sessions under the projects of their folders, adding a project for a folder Crew
/// doesn't list yet; earlier Harness entries are replaced.
pub fn merge_into(projects: &mut Vec<Project>, list: &[HarnessSession]) {
    for p in projects.iter_mut() {
        p.sessions.retain(|s| s.agent != AGENT);
    }
    for h in list.iter().filter(|h| !h.cwd.is_empty()) {
        let cwd = PathBuf::from(&h.cwd);
        let session = Session {
            id: h.id.clone(),
            agent: AGENT.into(),
            file: PathBuf::new(),
            cwd: Some(cwd.clone()),
            branch: None,
            title: Some(h.title.clone()).filter(|t| !t.is_empty()),
            mtime: h.updated_at,
            size: 0,
            provider: h.provider.clone(),
            worktree: None,
        };
        match projects.iter_mut().find(|p| same_folder(&p.path, &cwd)) {
            Some(p) => {
                p.mtime = p.mtime.max(h.updated_at);
                p.sessions.push(session);
            }
            None => projects.push(Project {
                name: cwd.file_name().map_or_else(|| h.cwd.clone(), |n| n.to_string_lossy().to_string()),
                exists: cwd.is_dir(),
                path: cwd,
                sessions: vec![session],
                mtime: h.updated_at,
                branch: None,
            }),
        }
    }
    for p in projects.iter_mut() {
        p.sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
    }
}

// ---------- the runtime ----------

/// What the runtime sends unasked: notifications (session events, status), its requests to Crew
/// (approvals, questions), and its end.
#[derive(Debug, Clone)]
pub enum Incoming {
    Notification { method: String, params: Value },
    Request { id: Value, method: String, params: Value },
    Exited(String),
}

/// A Windows job that kills its processes once its last handle closes, at the latest when Crew exits.
#[cfg(windows)]
struct Job(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for Job {}
#[cfg(windows)]
unsafe impl Sync for Job {}

#[cfg(windows)]
impl Job {
    fn holding(child: &Child) -> Option<Job> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::*;
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const _, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32);
            if set == 0 || AssignProcessToJobObject(job, child.as_raw_handle() as _) == 0 {
                windows_sys::Win32::Foundation::CloseHandle(job);
                return None;
            }
            Some(Job(job))
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>>;

/// One running `dsh --profile sdk`, initialized for a folder and a model.
pub struct Runtime {
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    next: AtomicU64,
    pending: Pending,
    #[cfg(windows)]
    _job: Option<Job>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub struct Launch<'a> {
    pub cwd: &'a Path,
    pub provider: &'a str,
    pub model: &'a str,
    pub effort: Option<&'a str>,
}

impl Runtime {
    /// Starts the runtime and initializes it; what it sends unasked goes to `incoming`.
    pub fn start(paths: &Paths, launch: Launch, incoming: mpsc::Sender<Incoming>) -> Result<Arc<Runtime>, String> {
        let entry = entry(paths).ok_or("DeepSeek Harness isn't installed")?;
        let home = home(paths);
        std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
        let keys = sync_providers(paths);
        let log = home.join("crew-runtime.log");
        let mut cmd = Command::new("node");
        cmd.arg(&entry)
            .args(["--profile", PROFILE])
            .current_dir(launch.cwd)
            .env("DSH_HOME", &home)
            .envs(keys.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).map_or(Stdio::null(), Stdio::from));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // no console window
        }
        let mut child = cmd.spawn().map_err(|e| format!("Couldn't start Node.js: {e}"))?;
        #[cfg(windows)]
        let job = Job::holding(&child);
        let stdout = child.stdout.take().ok_or("no output")?;
        let stdin = child.stdin.take().ok_or("no input")?;
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let waiting = pending.clone();
        let log_for_exit = log.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
                let method = m.get("method").and_then(Value::as_str).map(str::to_string);
                match (m.get("id"), method) {
                    (Some(id), Some(method)) => {
                        let _ = incoming.send(Incoming::Request { id: id.clone(), method, params: m.get("params").cloned().unwrap_or(Value::Null) });
                    }
                    (None, Some(method)) => {
                        let _ = incoming.send(Incoming::Notification { method, params: m.get("params").cloned().unwrap_or(Value::Null) });
                    }
                    (Some(id), None) => {
                        let Some(n) = id.as_u64() else { continue };
                        if let Some(tx) = waiting.lock().ok().and_then(|mut p| p.remove(&n)) {
                            let result = match m.get("error") {
                                Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string()),
                                None => Ok(m.get("result").cloned().unwrap_or(Value::Null)),
                            };
                            let _ = tx.send(result);
                        }
                    }
                    _ => {}
                }
            }
            // Ended: fail what's still waiting, and say why.
            if let Ok(mut p) = waiting.lock() {
                for (_, tx) in p.drain() {
                    let _ = tx.send(Err("the runtime stopped".into()));
                }
            }
            let tail = std::fs::read_to_string(&log_for_exit).unwrap_or_default();
            let why = tail.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").to_string();
            let _ = incoming.send(Incoming::Exited(why));
        });
        let runtime = Arc::new(Runtime {
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            next: AtomicU64::new(1),
            pending,
            #[cfg(windows)]
            _job: job,
        });
        let mut params = json!({
            "cwd": launch.cwd.to_string_lossy(),
            "provider": launch.provider,
            "model": launch.model,
            "approvalRequests": true,
            "capabilities": { "userQuestions": true },
        });
        if let Some(e) = launch.effort.filter(|e| !e.is_empty()) {
            params["reasoningEffort"] = json!(e);
        }
        runtime.call("initialize", params, Duration::from_secs(180))?;
        Ok(runtime)
    }

    fn write(&self, frame: &Value) -> Result<(), String> {
        let mut stdin = self.stdin.lock().map_err(|_| "busy")?;
        writeln!(stdin, "{frame}").and_then(|_| stdin.flush()).map_err(|e| e.to_string())
    }

    /// Calls a method and waits for its answer.
    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().map_err(|_| "busy")?.insert(id, tx);
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        rx.recv_timeout(timeout).map_err(|_| format!("{method} took too long"))?
    }

    /// Answers one of the runtime's requests.
    pub fn respond(&self, id: &Value, result: Value) {
        let _ = self.write(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    /// Stops it at once, mid-turn if need be: Harness repairs the interrupted turn on resume.
    pub fn kill(&self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
        }
    }

    /// Asks the runtime to stop; dropping it ends it either way.
    pub fn shutdown(&self) {
        let _ = self.write(&json!({ "jsonrpc": "2.0", "id": 0, "method": "shutdown", "params": {} }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_only_its_own_or_the_default_patch() {
        assert!(ours_to_write("# Your patch layer\n# more\n[]\n"));
        assert!(ours_to_write(""));
        assert!(ours_to_write(&format!("{MARK}\n- id: llm-pi-ai\n")));
        assert!(!ours_to_write("- id: llm-pi-ai\n  config:\n    providers: {}\n"));
    }

    #[test]
    fn keeps_logs_plain_even_without_providers() {
        let text = profile_patch(&[], true);
        assert!(text.contains("compression: none"));
        assert!(text.contains("id: agent-team"));
        assert!(text.contains("defaultEnabled: true"));
        assert!(!text.contains("llm-pi-ai"));
        let disabled = profile_patch(&[], false);
        assert!(disabled.contains("defaultEnabled: false"));
    }

    #[test]
    fn reads_a_session_log() {
        let dir = std::env::temp_dir().join(format!("crew-harness-test-{}", std::process::id()));
        let s = dir.join("--work--").join("abc");
        std::fs::create_dir_all(&s).unwrap();
        std::fs::write(
            s.join("session.v4.jsonl"),
            "{\"type\":\"session\",\"version\":4,\"id\":\"abc\",\"createdAt\":1,\"cwd\":\"C:\\\\work\",\"delegationDepth\":0}\n\
             {\"type\":\"user/message\",\"seq\":1,\"time\":2,\"data\":{\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"source\":{\"kind\":\"user\"},\"role\":\"user\"}}\n\
             {\"type\":\"session/title\",\"seq\":2,\"time\":3,\"data\":{\"title\":\"hi there\"}}\n",
        )
        .unwrap();
        let found = read_session(&newest_log(&s).unwrap()).unwrap();
        assert_eq!((found.id.as_str(), found.title.as_str(), found.cwd.as_str()), ("abc", "hi there", "C:\\work"));
        assert_eq!(read_events(&s.join("session.v4.jsonl")).len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn files_sessions_under_their_folders() {
        let mut projects = vec![Project { path: PathBuf::from("C:\\work\\app"), name: "app".into(), sessions: Vec::new(), mtime: 1.0, exists: true, branch: None }];
        let list = vec![
            HarnessSession { id: "a".into(), title: "Fix it".into(), cwd: "c:/work/app/".into(), running: true, updated_at: 5.0, provider: Some("gw".into()) },
            HarnessSession { id: "b".into(), title: String::new(), cwd: "C:\\elsewhere".into(), running: false, updated_at: 3.0, provider: None },
        ];
        merge_into(&mut projects, &list);
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].sessions[0].agent, AGENT);
        assert_eq!(projects[0].sessions[0].provider.as_deref(), Some("gw"));
        merge_into(&mut projects, &list[..1]);
        assert_eq!(projects.iter().map(|p| p.sessions.len()).sum::<usize>(), 1);
    }

    #[test]
    fn names_keys_and_protocols() {
        assert_eq!(key_env("my-gw.1"), "CREW_HARNESS_KEY_MY_GW_1");
        assert_eq!(api_of("chat"), Some("openai-completions"));
        assert_eq!(api_of("responses"), Some("openai-responses"));
        assert_eq!(api_of("anthropic"), Some("anthropic-messages"));
        assert_eq!(api_of("gemini"), Some("google-generative-ai"));
        assert_eq!(api_of("other"), None);
    }

    #[test]
    fn renames_and_forks_a_session() {
        let d = std::env::temp_dir().join(format!("crew-harness-rf-{}", uuid::Uuid::new_v4()));
        let paths = Paths { home: d.clone(), data_dir: d.join("data"), codex_home: d.join(".codex") };
        let s = home(&paths).join(SESSIONS).join("--work--").join("11111111-1111-1111-1111-111111111111");
        std::fs::create_dir_all(&s).unwrap();
        std::fs::write(
            s.join("session.v4.jsonl"),
            "{\"type\":\"session\",\"version\":4,\"id\":\"11111111-1111-1111-1111-111111111111\",\"createdAt\":1,\"cwd\":\"C:\\\\work\",\"delegationDepth\":0}\n\
             {\"type\":\"user/message\",\"seq\":1,\"time\":2,\"data\":{\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"source\":{\"kind\":\"user\"},\"role\":\"user\"}}\n",
        )
        .unwrap();
        assert!(rename_session(&paths, "11111111-1111-1111-1111-111111111111", "Renamed Title"));
        let list = scan_sessions(&paths);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "Renamed Title");

        let forked_id = fork_session(&paths, "11111111-1111-1111-1111-111111111111").unwrap();
        assert_ne!(forked_id, "11111111-1111-1111-1111-111111111111");
        let list = scan_sessions(&paths);
        assert_eq!(list.len(), 2);
        let forked = list.iter().find(|x| x.id == forked_id).unwrap();
        assert_eq!(forked.title, "Renamed Title (Fork)");
        let _ = std::fs::remove_dir_all(d);
    }
}
