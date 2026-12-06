//! Antigravity's CLI, `agy`: its conversations are listed in a SQLite index it keeps, and one is
//! resumed with `agy --conversation <id>`. Like Codex it names a new conversation itself, so a new
//! session is matched to its row later by folder and time.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::config::Paths;
use crate::sessions::Session;

pub fn index(paths: &Paths) -> PathBuf {
    paths.home.join(".gemini").join("antigravity-cli").join("conversation_summaries.db")
}

/// The folder a workspace URI names: "file:///c%3A/Users/me/app" is C:\Users\me\app.
fn folder_of(uri: &str) -> Option<PathBuf> {
    let rest = uri.trim().strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(rest.len());
    let raw = rest.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(b) = u8::from_str_radix(&rest[i + 1..i + 3], 16) {
                bytes.push(b);
                i += 3;
                continue;
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    let path = String::from_utf8(bytes).ok()?;
    // "/c:/Users/me" on Windows.
    let path = match path.as_bytes() {
        [b'/', d, b':', ..] if d.is_ascii_alphabetic() => &path[1..],
        _ => path.as_str(),
    };
    let path = path.trim_end_matches('/');
    (!path.is_empty()).then(|| PathBuf::from(path.replace('/', std::path::MAIN_SEPARATOR_STR)))
}

/// The first workspace folder: the column holds a JSON list of URIs, or URIs one after another.
fn first_folder(uris: &str) -> Option<PathBuf> {
    if let Ok(list) = serde_json::from_str::<Vec<String>>(uris) {
        return list.iter().find_map(|u| folder_of(u));
    }
    uris.split(|c: char| c.is_whitespace() || c == ',' || c == ';').find_map(folder_of)
}

/// Milliseconds since 1970 for the index's times, which are written as text.
fn millis(text: &str) -> Option<f64> {
    let t = text.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(d.timestamp_millis() as f64);
    }
    for f in ["%Y-%m-%d %H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%.f %z"] {
        if let Ok(d) = chrono::DateTime::parse_from_str(t, f) {
            return Some(d.timestamp_millis() as f64);
        }
    }
    chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S%.f").ok().map(|d| d.and_utc().timestamp_millis() as f64)
}

/// A model as agy's /model shows it, with the effort levels it comes in (none for some).
#[derive(Clone, Debug, PartialEq)]
pub struct AgyModel {
    pub label: String,
    pub efforts: Vec<String>,
}

/// `agy models` prints "gemini-3.8-flash-high<tab>Gemini 3.8 Flash (High)", one line per model and
/// effort; /model lists each model once, with the effort beside it.
fn group_models(text: &str) -> Vec<AgyModel> {
    let mut out: Vec<AgyModel> = Vec::new();
    for line in text.lines() {
        let Some((id, label)) = line.split_once('\t') else { continue };
        let (id, label) = (id.trim(), label.trim());
        let effort = ["low", "medium", "high"].into_iter().find(|e| id.ends_with(&format!("-{e}")) && label.to_lowercase().ends_with(&format!("({e})")));
        let base = match effort {
            Some(e) => label[..label.len() - e.len() - 2].trim_end().to_string(),
            None => label.to_string(),
        };
        let at = match out.iter().position(|m| m.label == base) {
            Some(i) => i,
            None => {
                out.push(AgyModel { label: base, efforts: Vec::new() });
                out.len() - 1
            }
        };
        if let Some(e) = effort {
            out[at].efforts.push(e.to_string());
        }
    }
    for m in &mut out {
        m.efforts.sort_by_key(|e| ["low", "medium", "high"].iter().position(|x| x == e));
    }
    out
}

/// agy's models, from `agy models`; it asks Antigravity's servers, so it takes a moment.
pub fn models(command: &str) -> Option<Vec<AgyModel>> {
    let list = group_models(&models_text(command)?);
    (!list.is_empty()).then_some(list)
}

/// Every model `agy --model` takes, each effort its own: ("gemini-3.8-flash-high", "Gemini 3.8 Flash (High)").
pub fn model_ids(command: &str) -> Option<Vec<(String, String)>> {
    let list: Vec<(String, String)> = models_text(command)?
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(id, label)| (id.trim().to_string(), label.trim().to_string()))
        .collect();
    (!list.is_empty()).then_some(list)
}

fn models_text(command: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let command = if command.is_empty() { "agy" } else { command };
    let launch = crate::agents::shell_command(&[command.to_string(), "models".to_string()]);
    let mut env = crate::env::clean_env();
    env.extend(launch.env);
    let out = std::process::Command::new(&launch.program)
        .args(&launch.args)
        .env_clear()
        .envs(env)
        .creation_flags(0x0800_0000) // no console window
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Deletes a conversation as Antigravity keeps it: its database, its brain folder and its annotations
/// go to the Recycle Bin, and its row leaves the index (the list Crew and Antigravity's /resume read).
/// A conversation that was just stopped can hold its files for a moment while agy exits.
pub fn delete(paths: &Paths, id: &str, was_running: bool) -> Result<(), String> {
    let home = paths.home.join(".gemini").join("antigravity-cli");
    let files = [home.join("conversations").join(format!("{id}.db")), home.join("brain").join(id), home.join("annotations").join(format!("{id}.pbtxt"))];
    let mut last = String::new();
    for attempt in 0..4 {
        if was_running || attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        last.clear();
        for f in files.iter().filter(|f| f.exists()) {
            if let Err(e) = trash::delete(f) {
                last = e.to_string();
            }
        }
        if last.is_empty() {
            break;
        }
    }
    if !last.is_empty() {
        return Err(format!("Antigravity's files for it couldn't be moved to the Recycle Bin: {last}"));
    }
    // agy rebuilds its list from its summary store when it starts: the entry goes from there too.
    remove_from_summary_store(&home.join("jetbox_summaries_proto.pb"), id).map_err(|e| format!("It was removed, but Antigravity's summary store couldn't be updated: {e}"))?;
    remove_from_index(&index(paths), id).map_err(|e| format!("It was removed, but Antigravity's list of conversations couldn't be updated: {e}"))
}

fn varint(b: &[u8], at: &mut usize) -> Option<u64> {
    let (mut value, mut shift) = (0u64, 0);
    loop {
        let byte = *b.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// The summary store is a protobuf list: field 1 repeated, each entry's own field 1 its conversation
/// ID. The entry for `id` is dropped and everything else is written back byte for byte. A file that
/// doesn't read that way is left alone.
fn remove_from_summary_store(file: &Path, id: &str) -> Result<(), String> {
    let Ok(bytes) = std::fs::read(file) else { return Ok(()) };
    let kept = without_entry(&bytes, id).ok_or("it isn't laid out as expected, so it was left alone")?;
    if kept.len() == bytes.len() {
        return Ok(());
    }
    let tmp = file.with_extension("pb.crew-tmp");
    std::fs::write(&tmp, &kept).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file).map_err(|e| e.to_string())
}

fn without_entry(bytes: &[u8], id: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        let key = varint(bytes, &mut at)?;
        if key & 7 != 2 {
            return None; // only length-delimited entries at the top
        }
        let len = usize::try_from(varint(bytes, &mut at)?).ok()?;
        let body = bytes.get(at..at.checked_add(len)?)?;
        at += len;
        // The entry's first field: tag 0x0a, length, then the ID.
        let mine = key >> 3 == 1 && body.first() == Some(&0x0a) && body.get(1).map(|l| usize::from(*l)) == Some(id.len()) && body.get(2..2 + id.len()) == Some(id.as_bytes());
        if !mine {
            out.extend_from_slice(&bytes[start..at]);
        }
    }
    Some(out)
}

fn remove_from_index(db: &Path, id: &str) -> rusqlite::Result<()> {
    if !db.exists() {
        return Ok(());
    }
    let conn = Connection::open(db)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute("DELETE FROM conversation_summaries WHERE conversation_id = ?1", [id])?;
    // Search and parent links, where this version has them.
    let _ = conn.execute("DELETE FROM conversation_parents WHERE conversation_id = ?1 OR parent_id = ?1", [id]);
    let _ = conn.execute("DELETE FROM conversations_fts WHERE conversation_id = ?1", [id]);
    Ok(())
}

/// Renames an Antigravity conversation in its local SQLite summary index.
pub fn rename(paths: &Paths, id: &str, title: &str) -> bool {
    let title = title.trim();
    if title.is_empty() {
        return false;
    }
    let db = index(paths);
    if !db.exists() {
        return false;
    }
    let Ok(conn) = Connection::open(&db) else { return false };
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    conn.execute("UPDATE conversation_summaries SET title = ?1 WHERE conversation_id = ?2", rusqlite::params![title, id])
        .is_ok_and(|n| n > 0)
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

/// Forks an Antigravity conversation by cloning its conversation database, brain folder,
/// annotations and summary row under a new UUID.
pub fn fork(paths: &Paths, id: &str) -> Result<String, String> {
    let home = paths.home.join(".gemini").join("antigravity-cli");
    let src_db = home.join("conversations").join(format!("{id}.db"));
    if !src_db.exists() {
        return Err("The conversation database wasn't found.".into());
    }
    let new_id = uuid::Uuid::new_v4().to_string();
    let dst_db = home.join("conversations").join(format!("{new_id}.db"));
    let cloned = Connection::open(&src_db)
        .and_then(|conn| {
            let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
            conn.execute("VACUUM INTO ?1", [dst_db.to_string_lossy().as_ref()])
        })
        .is_ok();
    if !cloned {
        std::fs::copy(&src_db, &dst_db).map_err(|e| e.to_string())?;
    }
    let src_ann = home.join("annotations").join(format!("{id}.pbtxt"));
    if src_ann.exists() {
        let _ = std::fs::copy(&src_ann, home.join("annotations").join(format!("{new_id}.pbtxt")));
    }
    let src_brain = home.join("brain").join(id);
    if src_brain.is_dir() {
        let _ = copy_dir_all(&src_brain, &home.join("brain").join(&new_id));
    }
    let db = index(paths);
    if db.exists() {
        let conn = Connection::open(&db).map_err(|e| e.to_string())?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        let now = chrono::Utc::now().to_rfc3339();
        let row: rusqlite::Result<(String, String, i64, String)> = conn.query_row(
            "SELECT title, preview, step_count, workspace_uris FROM conversation_summaries WHERE conversation_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        );
        if let Ok((title, preview, step_count, workspace_uris)) = row {
            let base = if title.trim().is_empty() { preview.trim() } else { title.trim() };
            let new_title = if base.is_empty() { String::new() } else { format!("{base} (Fork)") };
            let _ = conn.execute(
                "INSERT INTO conversation_summaries (conversation_id, title, preview, step_count, last_modified_time, workspace_uris, parent_conversation_id, nesting_depth)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', 0)",
                rusqlite::params![new_id, new_title, preview, step_count, now, workspace_uris],
            );
        }
    }
    Ok(new_id)
}

/// The conversations to list: the top-level ones that were started from a folder and have had a
/// prompt. Sub-agents' conversations aren't ones to resume.
pub fn sessions(paths: &Paths) -> Vec<Session> {
    let db = index(paths);
    read(&db).unwrap_or_default()
}

/// Native Antigravity sub-agent conversations (`parent_conversation_id != ''`), read-only from the
/// local summary index and transcript logs.
pub fn subagents(paths: &Paths) -> Vec<crate::sessions::NativeSubagent> {
    let db = index(paths);
    if !db.exists() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else {
        return Vec::new();
    };
    let Ok(mut q) = conn.prepare(
        "SELECT conversation_id, parent_conversation_id, title, preview, CAST(last_modified_time AS TEXT)
         FROM conversation_summaries
         WHERE parent_conversation_id != ''",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = q.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    }) else {
        return Vec::new();
    };
    let brain = paths.home.join(".gemini").join("antigravity-cli").join("brain");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0., |d| d.as_millis() as f64);
    let mut out = Vec::new();
    for (id, parent_id, title, preview, modified) in rows.flatten() {
        let file = brain.join(&id).join(".system_generated").join("logs").join("transcript.jsonl");
        if !file.is_file() {
            continue;
        }
        let file_mtime = std::fs::metadata(&file)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0., |d| d.as_millis() as f64);
        let mtime = modified.as_deref().and_then(millis).unwrap_or(0.).max(file_mtime);
        let label = [title, preview]
            .into_iter()
            .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
            .find(|t| !t.is_empty())
            .unwrap_or_else(|| "Antigravity sub-agent".into());
        out.push(crate::sessions::NativeSubagent {
            id,
            parent_id,
            agent: "agy".into(),
            title: label,
            file,
            mtime,
            active: file_mtime > 0. && (now_ms - file_mtime) < 15_000.,
        });
    }
    out
}

fn read(db: &Path) -> rusqlite::Result<Vec<Session>> {
    if !db.exists() {
        return Ok(Vec::new());
    }
    let size = std::fs::metadata(db).map_or(0, |m| m.len());
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let mut q = conn.prepare(
        "SELECT conversation_id, title, preview, CAST(last_modified_time AS TEXT), workspace_uris
         FROM conversation_summaries
         WHERE nesting_depth = 0 AND parent_conversation_id = '' AND step_count > 0",
    )?;
    let rows = q.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?))
    })?;
    // A conversation is its database: a row without one was deleted, and agy may list it again.
    let conversations = db.with_file_name("conversations");
    let mut out = Vec::new();
    for (id, title, preview, modified, uris) in rows.flatten() {
        if conversations.is_dir() && !conversations.join(format!("{id}.db")).exists() {
            continue;
        }
        let Some(cwd) = first_folder(&uris) else { continue };
        let title = [title, preview].into_iter().map(|t| t.split_whitespace().collect::<Vec<_>>().join(" ")).find(|t| !t.is_empty());
        out.push(Session {
            id,
            agent: "agy".into(),
            file: db.to_path_buf(),
            cwd: Some(cwd),
            branch: None,
            title: Some(title.unwrap_or_else(|| "agy".into())),
            mtime: modified.as_deref().and_then(millis).unwrap_or(0.0),
            size,
            provider: None,
            worktree: None,
        });
    }
    Ok(out)
}

/// agy's own colour schemes drawn for one kind of background; on the other kind their text is
/// unreadable (dark grey on Crew's dark theme, or pale on its light one).
const LIGHT_SCHEMES: [&str; 3] = ["light", "solarized light", "colorblind-friendly light"];
const DARK_SCHEMES: [&str; 4] = ["dark", "solarized dark", "colorblind-friendly dark", "tokyo night"];

/// Before agy starts in one of Crew's terminals: if its colour scheme can't be read on Crew's
/// current background, switch it to `terminal`, which draws with the terminal's own colours and so
/// follows Crew's theme, light or dark. `adaptive` is switched too: it asks the terminal for its
/// background, and on Windows the console host never passes that question on, so it guesses. Every
/// other setting in the file is left exactly as it was. Returns the scheme it replaced.
pub fn fit_color_scheme(paths: &Paths, dark: bool) -> Option<String> {
    let file = paths.home.join(".gemini").join("antigravity-cli").join("settings.json");
    let raw = std::fs::read_to_string(&file).ok()?;
    let (fixed, old) = fit_scheme_text(&raw, dark)?;
    std::fs::write(&file, fixed).ok()?;
    Some(old)
}

fn fit_scheme_text(raw: &str, dark: bool) -> Option<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let old = v.get("colorScheme")?.as_str()?.to_string();
    let wrong = if dark { LIGHT_SCHEMES.contains(&old.as_str()) } else { DARK_SCHEMES.contains(&old.as_str()) };
    if !wrong && old != "adaptive" {
        return None;
    }
    // Change only that value, keeping the file's own layout and key order.
    let key = raw.find("\"colorScheme\"")?;
    let colon = key + raw[key..].find(':')?;
    let open = colon + raw[colon..].find('"')?;
    let close = open + 1 + raw[open + 1..].find('"')?;
    let fixed = format!("{}\"terminal\"{}", &raw[..open], &raw[close + 1..]);
    let check: serde_json::Value = serde_json::from_str(&fixed).ok()?;
    (check.get("colorScheme")?.as_str() == Some("terminal")).then_some((fixed, old))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_schemes_follow_the_crew_theme() {
        let raw = r#"{
  "colorScheme": "light",
  "model": "m",
  "trustedWorkspaces": ["C:\\a"]
}"#;
        let (fixed, old) = fit_scheme_text(raw, true).unwrap();
        assert_eq!(old, "light");
        assert_eq!(fixed, raw.replace("\"light\"", "\"terminal\""));
        assert!(fit_scheme_text(raw, false).is_none(), "a light scheme suits the light theme");
        let dark = raw.replace("\"light\"", "\"tokyo night\"");
        assert!(fit_scheme_text(&dark, true).is_none());
        assert_eq!(fit_scheme_text(&dark, false).unwrap().1, "tokyo night");
        let adaptive = raw.replace("\"light\"", "\"adaptive\"");
        assert!(fit_scheme_text(&adaptive, true).is_some() && fit_scheme_text(&adaptive, false).is_some());
        for keep in ["terminal", "something-new"] {
            assert!(fit_scheme_text(&raw.replace("\"light\"", &format!("\"{keep}\"")), true).is_none());
        }
        assert!(fit_scheme_text("{\"model\": \"m\"}", true).is_none());
        assert!(fit_scheme_text("not json", true).is_none());
    }

    #[test]
    fn workspace_uris_become_folders() {
        assert_eq!(folder_of("file:///c%3A/Users/me/my%20app"), Some(PathBuf::from(r"c:\Users\me\my app")));
        assert_eq!(first_folder(r#"["file:///d:/work/x/"]"#), Some(PathBuf::from(r"d:\work\x")));
        assert_eq!(first_folder("file:///d:/a file:///d:/b"), Some(PathBuf::from(r"d:\a")));
        assert_eq!(first_folder(""), None);
        assert_eq!(folder_of("https://example.com"), None);
    }

    #[test]
    fn models_are_grouped_with_their_efforts() {
        let text = "Fetching available models...\ngemini-3.8-flash-high\tGemini 3.8 Flash (High)\ngemini-3.8-flash-medium\tGemini 3.8 Flash (Medium)\ngemini-3.8-flash-low\tGemini 3.8 Flash (Low)\nclaude-sonnet-4-6\tClaude Sonnet 4.6 (Thinking)\ngpt-oss-120b-medium\tGPT-OSS 120B (Medium)\n";
        let got = group_models(text);
        let want = |label: &str, efforts: &[&str]| AgyModel { label: label.into(), efforts: efforts.iter().map(|e| e.to_string()).collect() };
        assert_eq!(got, [want("Gemini 3.8 Flash", &["low", "medium", "high"]), want("Claude Sonnet 4.6 (Thinking)", &[]), want("GPT-OSS 120B", &["medium"])]);
    }

    #[test]
    fn deleting_removes_the_files_and_the_index_row() {
        let d = std::env::temp_dir().join(format!("crew-agy-del-{}", uuid::Uuid::new_v4()));
        let paths = Paths { home: d.clone(), data_dir: d.join("data"), codex_home: d.join(".codex") };
        let home = d.join(".gemini/antigravity-cli");
        let (gone, kept) = ("aaaaaaaa-1111-2222-3333-444444444444", "bbbbbbbb-1111-2222-3333-444444444444");
        for id in [gone, kept] {
            std::fs::create_dir_all(home.join("brain").join(id).join("logs")).unwrap();
            std::fs::create_dir_all(home.join("conversations")).unwrap();
            std::fs::create_dir_all(home.join("annotations")).unwrap();
            std::fs::write(home.join("conversations").join(format!("{id}.db")), "x").unwrap();
            std::fs::write(home.join("annotations").join(format!("{id}.pbtxt")), "x").unwrap();
        }
        let c = Connection::open(index(&paths)).unwrap();
        c.execute_batch("CREATE TABLE conversation_summaries (conversation_id text, title text NOT NULL DEFAULT '', preview text NOT NULL DEFAULT '', step_count integer NOT NULL DEFAULT 0, last_modified_time datetime NOT NULL, workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0);").unwrap();
        for id in [gone, kept] {
            c.execute("INSERT INTO conversation_summaries VALUES (?1, 't', '', 2, '2026-11-19 23:09:53+08:00', 'file:///d:/w', '', 0)", [id]).unwrap();
        }
        drop(c);
        // The summary store: one entry per conversation, {1: id, 2: summary}.
        let entry = |id: &str, summary: &[u8]| {
            let mut body = vec![0x0a, id.len() as u8];
            body.extend_from_slice(id.as_bytes());
            body.extend_from_slice(&[0x12, summary.len() as u8]);
            body.extend_from_slice(summary);
            let mut e = vec![0x0a, body.len() as u8];
            e.extend(body);
            e
        };
        let store = home.join("jetbox_summaries_proto.pb");
        std::fs::write(&store, [entry(gone, b"one"), entry(kept, b"two")].concat()).unwrap();
        delete(&paths, gone, false).unwrap();
        assert_eq!(std::fs::read(&store).unwrap(), entry(kept, b"two"), "only its entry leaves the summary store");
        // If agy lists it again anyway, Crew doesn't: its conversation is gone.
        let c = Connection::open(index(&paths)).unwrap();
        c.execute("INSERT INTO conversation_summaries VALUES (?1, 't', '', 2, '2026-11-19 23:09:53+08:00', 'file:///d:/w', '', 0)", [gone]).unwrap();
        drop(c);
        assert!(!home.join("brain").join(gone).exists() && !home.join("conversations").join(format!("{gone}.db")).exists() && !home.join("annotations").join(format!("{gone}.pbtxt")).exists());
        assert!(home.join("brain").join(kept).exists() && home.join("conversations").join(format!("{kept}.db")).exists());
        let ids: Vec<String> = read(&index(&paths)).unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, [kept]);
    }

    #[test]
    fn renames_and_forks_a_conversation() {
        let d = std::env::temp_dir().join(format!("crew-agy-rf-{}", uuid::Uuid::new_v4()));
        let paths = Paths { home: d.clone(), data_dir: d.join("data"), codex_home: d.join(".codex") };
        let home = d.join(".gemini/antigravity-cli");
        let orig = "aaaaaaaa-1111-2222-3333-444444444444";
        std::fs::create_dir_all(home.join("brain").join(orig)).unwrap();
        std::fs::create_dir_all(home.join("conversations")).unwrap();
        std::fs::create_dir_all(home.join("annotations")).unwrap();
        std::fs::write(home.join("brain").join(orig).join("note.txt"), "hello").unwrap();
        std::fs::write(home.join("annotations").join(format!("{orig}.pbtxt")), "ann").unwrap();
        let conv = Connection::open(home.join("conversations").join(format!("{orig}.db"))).unwrap();
        conv.execute_batch("CREATE TABLE steps (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO steps VALUES (1, 'ok');").unwrap();
        drop(conv);
        let c = Connection::open(index(&paths)).unwrap();
        c.execute_batch("CREATE TABLE conversation_summaries (conversation_id text, title text NOT NULL DEFAULT '', preview text NOT NULL DEFAULT '', step_count integer NOT NULL DEFAULT 0, last_modified_time datetime NOT NULL, workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0);").unwrap();
        c.execute("INSERT INTO conversation_summaries VALUES (?1, 'Old', 'prev', 2, '2026-11-19 23:09:53+08:00', 'file:///d:/w', '', 0)", [orig]).unwrap();
        drop(c);

        assert!(rename(&paths, orig, "New Title"));
        let found = sessions(&paths);
        assert_eq!(found[0].title.as_deref(), Some("New Title"));

        let forked = fork(&paths, orig).unwrap();
        assert_ne!(forked, orig);
        assert!(home.join("conversations").join(format!("{forked}.db")).exists());
        assert!(home.join("brain").join(&forked).join("note.txt").exists());
        let all = sessions(&paths);
        assert_eq!(all.len(), 2);
        let forked_row = all.iter().find(|s| s.id == forked).unwrap();
        assert_eq!(forked_row.title.as_deref(), Some("New Title (Fork)"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn times_in_the_forms_sqlite_keeps_them() {
        let want = 1_795_100_993_000.0;
        assert_eq!(millis("2026-11-19T23:09:53+08:00"), Some(want));
        assert_eq!(millis("2026-11-19 23:09:53+08:00"), Some(want));
        assert_eq!(millis("2026-11-19 23:09:53.000+08:00"), Some(want));
        assert_eq!(millis("2026-11-19 15:09:53"), Some(want));
        assert_eq!(millis("soon"), None);
    }

    #[test]
    fn lists_top_level_conversations_with_a_folder() {
        let d = std::env::temp_dir().join(format!("crew-agy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let db = d.join("conversation_summaries.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text, title text NOT NULL DEFAULT '', preview text NOT NULL DEFAULT '',
               step_count integer NOT NULL DEFAULT 0, last_modified_time datetime NOT NULL, workspace_uris text NOT NULL,
               parent_conversation_id text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0, PRIMARY KEY (conversation_id));
             INSERT INTO conversation_summaries VALUES ('a', 'Fix the build', '', 4, '2026-11-19 23:09:53+08:00', '[\"file:///d:/work/app\"]', '', 0);
             INSERT INTO conversation_summaries VALUES ('b', '', 'what does  this do', 2, '2026-11-19 23:10:00+08:00', 'file:///d:/work/app', '', 0);
             INSERT INTO conversation_summaries VALUES ('sub', 'x', '', 3, '2026-11-19 23:10:00+08:00', 'file:///d:/work/app', 'a', 1);
             INSERT INTO conversation_summaries VALUES ('empty', '', '', 0, '2026-11-19 23:10:00+08:00', 'file:///d:/work/app', '', 0);
             INSERT INTO conversation_summaries VALUES ('nowhere', 'y', '', 1, '2026-11-19 23:10:00+08:00', '', '', 0);",
        )
        .unwrap();
        drop(c);
        let mut got = read(&db).unwrap();
        got.sort_by(|a, b| a.id.cmp(&b.id));
        let summary: Vec<(&str, &str, &str)> = got.iter().map(|s| (s.id.as_str(), s.title.as_deref().unwrap(), s.agent.as_str())).collect();
        assert_eq!(summary, [("a", "Fix the build", "agy"), ("b", "what does this do", "agy")]);
        assert_eq!(got[0].cwd, Some(PathBuf::from(r"d:\work\app")));
        assert_eq!(got[0].mtime, 1_795_100_993_000.0);
        assert!(read(&d.join("missing.db")).unwrap().is_empty());
    }
}
