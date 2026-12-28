//! 逐行移植自 Motrix `src/core/engine/aria2/completed-task-startup-guard.ts`
//! （MIT License，Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::error_utils::is_not_found_error;
use crate::engines::motrix::legacy_path::legacy_wire_path;
use crate::engines::motrix::rpc_client::Aria2RpcClient;
use crate::engines::motrix::rpc_client::RpcBoxFuture;
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

static GID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{16}$").unwrap());
static GID_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s+gid=([0-9a-f]{16})\s*$").unwrap());

fn argument<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let prefix = format!("--{name}=");
    args.iter()
        .rev()
        .find(|value| value.starts_with(&prefix))
        .map(|value| &value[prefix.len()..])
}

fn is_gid(value: &str) -> bool {
    GID_RE.is_match(value)
}

/// 只读取身份和原始运行意图；不导出 URL/选项。
/// 返回 gid → 是否曾处于运行意图（未 pause=true）。
pub fn parse_session_run_intent(text: &str) -> Result<HashMap<String, bool>, String> {
    let mut result = HashMap::new();
    let mut in_entry = false;
    let mut gid: Option<String> = None;
    let mut paused = false;
    let finish = |in_entry: bool,
                  gid: &Option<String>,
                  paused: bool,
                  result: &mut HashMap<String, bool>|
     -> Result<(), String> {
        if !in_entry {
            return Ok(());
        }
        match gid {
            None => Err("Ambiguous engine session identity during completed-task recovery".into()),
            Some(gid) if result.contains_key(gid) => {
                Err("Ambiguous engine session identity during completed-task recovery".into())
            }
            Some(gid) => {
                result.insert(gid.clone(), !paused);
                Ok(())
            }
        }
    };
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with(|c: char| c.is_whitespace()) {
            finish(in_entry, &gid, paused, &mut result)?;
            in_entry = true;
            gid = None;
            paused = false;
            continue;
        }
        let option = trimmed;
        if let Some(value) = option.strip_prefix("gid=") {
            if !is_gid(value) || gid.is_some() {
                return Err(
                    "Invalid engine session identity during completed-task recovery".into(),
                );
            }
            gid = Some(value.to_string());
        }
        if option.starts_with("pause=") {
            // 显式 pause=false 会在加载 session 时覆盖 --pause=true；我们的序列化器
            // 不写 false，对不支持的自定义输入 fail closed。
            if option != "pause=true" {
                return Err("Engine session overrides the startup pause barrier".into());
            }
            paused = true;
        }
    }
    finish(in_entry, &gid, paused, &mut result)?;
    Ok(result)
}

fn read_run_intent(
    source: &Path,
    sqlite: bool,
    needs_guard: &dyn Fn(&[String]) -> bool,
) -> Result<HashMap<String, bool>, String> {
    if !sqlite {
        let text = match std::fs::read_to_string(source) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(error) => return Err(error.to_string()),
        };
        let gids: Vec<String> = GID_LINE_RE
            .captures_iter(&text)
            .map(|caps| caps[1].to_string())
            .collect();
        if !needs_guard(&gids) {
            return Ok(HashMap::new());
        }
        return parse_session_run_intent(&text);
    }
    // 主管已确认其托管 RPC 端口未被占用；通过 SQLite（含 WAL）只读访问，
    // 绝不修改其他引擎的表。
    match std::fs::metadata(source) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error.to_string()),
    }
    let connection = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let has_task_table: bool = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='task'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if !has_task_table {
        return Ok(HashMap::new());
    }
    let mut statement = connection
        .prepare("SELECT gid, state, serialized FROM task ORDER BY queue_position")
        .map_err(|e| e.to_string())?;
    let rows: Vec<(String, String, String)> = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let gids: Vec<String> = rows.iter().map(|(gid, _, _)| gid.clone()).collect();
    if !needs_guard(&gids) {
        return Ok(HashMap::new());
    }
    let mut result = HashMap::new();
    for (gid, state, serialized) in rows {
        let parsed = parse_session_run_intent(&serialized)?;
        if parsed.len() != 1
            || !parsed.contains_key(&gid)
            || !(state == "waiting" || state == "paused")
            || result.contains_key(&gid)
        {
            return Err("Unsupported persisted engine run intent".into());
        }
        result.insert(
            gid.clone(),
            state != "paused" && parsed.get(&gid).copied().unwrap_or(false),
        );
    }
    Ok(result)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletedRecoveryJournal {
    pub version: u32,
    pub source: String,
    pub resume: Vec<String>,
}

fn parse_journal(text: &str) -> Result<CompletedRecoveryJournal, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let object = value.as_object().ok_or("Invalid recovery journal")?;
    if object.len() != 3
        || !object.contains_key("version")
        || !object.contains_key("source")
        || !object.contains_key("resume")
    {
        return Err("Invalid recovery journal".into());
    }
    if object.get("version").and_then(|v| v.as_u64()) != Some(1) {
        return Err("Invalid recovery journal".into());
    }
    let source = object
        .get("source")
        .and_then(|v| v.as_str())
        .ok_or("Invalid recovery journal")?
        .to_string();
    let resume_values = object
        .get("resume")
        .and_then(|v| v.as_array())
        .ok_or("Invalid recovery journal")?;
    let mut resume = Vec::new();
    for item in resume_values {
        let gid = item.as_str().ok_or("Invalid recovery journal")?;
        if !is_gid(gid) {
            return Err("Invalid recovery journal".into());
        }
        resume.push(gid.to_string());
    }
    Ok(CompletedRecoveryJournal {
        version: 1,
        source,
        resume,
    })
}

fn write_journal_0600(path: &Path, journal: &CompletedRecoveryJournal) -> Result<(), String> {
    let contents = serde_json::to_string(&serde_json::json!({
        "version": 1,
        "source": journal.source,
        "resume": journal.resume,
    }))
    .map_err(|e| e.to_string())?;
    let temp = PathBuf::from(format!("{}.tmp-{}", path.display(), std::process::id()));
    std::fs::write(&temp, contents).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.to_string());
    }
    Ok(())
}

pub trait CompletedTaskGuardDeps: Send + Sync {
    fn completed_gids(&self) -> HashSet<String>;
    /// 待确认归属的任务：启动时暂停，绝不清理或自动恢复。
    fn held_gids(&self) -> HashSet<String> {
        HashSet::new()
    }
    /// 宿主授予目录权限后，恢复前需确认持久化授权。
    fn has_authorize_resume(&self) -> bool {
        false
    }
    fn authorize_resume<'a>(&'a self, _gid: &'a str) -> RpcBoxFuture<'a, bool> {
        Box::pin(async { true })
    }
    fn remove_result<'a>(&'a self, _gid: &'a str) -> RpcBoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

pub type StoppingFn = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone, Debug)]
pub struct PreparedEngineStartup {
    pub args: Vec<String>,
    journal_path: PathBuf,
    targets: Vec<String>,
    resume: Vec<String>,
    pause_metadata: Option<String>,
}

pub struct CompletedTaskStartupGuard {
    deps: Arc<dyn CompletedTaskGuardDeps>,
    rpc: Arc<Aria2RpcClient>,
}

impl CompletedTaskStartupGuard {
    pub fn new(deps: Arc<dyn CompletedTaskGuardDeps>, rpc: Arc<Aria2RpcClient>) -> Self {
        Self { deps, rpc }
    }

    pub async fn prepare(&self, args: &[String]) -> Result<Option<PreparedEngineStartup>, String> {
        let Some(session_path) = argument(args, "save-session") else {
            return Ok(None);
        };
        let sqlite = argument(args, "enable-sqlite3-persistence") == Some("true");
        let source_arg = if sqlite {
            argument(args, "sqlite3-db-path")
        } else {
            argument(args, "input-file")
        };
        let Some(source_arg) = source_arg else {
            return Ok(None);
        };
        let source = PathBuf::from(source_arg);
        let source = if source.is_absolute() {
            source
        } else {
            std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(source)
        };
        let source_key = source.to_string_lossy().into_owned();
        let journal_path = PathBuf::from(format!("{session_path}.completed-recovery.json"));
        let mut previous: Option<CompletedRecoveryJournal> = None;
        match std::fs::read_to_string(&journal_path) {
            Ok(text) => {
                let journal = parse_journal(&text)?;
                if journal.source != source_key {
                    return Err(
                        "Completed-task recovery journal belongs to a different engine session"
                            .into(),
                    );
                }
                previous = Some(journal);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        let completed = self.deps.completed_gids();
        let held = self.deps.held_gids();
        let has_authorize_resume = self.deps.has_authorize_resume();
        if previous.is_none() && completed.is_empty() && held.is_empty() && !has_authorize_resume {
            return Ok(None);
        }
        let intent = read_run_intent(&source, sqlite, &|gids| {
            previous.is_some()
                || has_authorize_resume
                || gids
                    .iter()
                    .any(|gid| completed.contains(gid) || held.contains(gid))
        })?;
        let targets: Vec<String> = intent
            .keys()
            .filter(|gid| completed.contains(*gid) && !held.contains(*gid))
            .cloned()
            .collect();
        let has_held_task = intent.keys().any(|gid| held.contains(gid));
        if previous.is_none()
            && targets.is_empty()
            && !has_held_task
            && (!has_authorize_resume || intent.is_empty())
        {
            return Ok(None);
        }
        let resume: Vec<String> = match &previous {
            Some(previous) => previous
                .resume
                .iter()
                .filter(|gid| intent.contains_key(*gid))
                .cloned()
                .collect::<Vec<String>>(),
            None => intent
                .iter()
                .filter(|(_, run)| **run)
                .map(|(gid, _)| gid.clone())
                .collect::<Vec<String>>(),
        }
        .into_iter()
        .filter(|gid| !held.contains(gid))
        .collect();
        write_journal_0600(
            &journal_path,
            &CompletedRecoveryJournal {
                version: 1,
                source: source_key,
                resume: resume.clone(),
            },
        )?;
        let mut new_args: Vec<String> = args
            .iter()
            .filter(|value| {
                !value.starts_with("--pause=")
                    && (!has_authorize_resume || !value.starts_with("--pause-metadata="))
            })
            .cloned()
            .collect();
        new_args.push("--pause=true".into());
        if has_authorize_resume {
            new_args.push("--pause-metadata=true".into());
        }
        Ok(Some(PreparedEngineStartup {
            args: new_args,
            journal_path,
            targets,
            resume,
            pause_metadata: argument(args, "pause-metadata").map(|s| s.to_string()),
        }))
    }

    pub async fn reconcile(
        &self,
        prepared: &PreparedEngineStartup,
        is_stopping: &StoppingFn,
    ) -> Result<(), String> {
        let held_now = || self.deps.held_gids();
        for gid in &prepared.targets {
            if is_stopping() {
                return Ok(());
            }
            if held_now().contains(gid) {
                continue;
            }
            let mut state: Option<String> = None;
            match self.rpc.tell_status(gid, None).await {
                Ok(raw) => state = Some(raw.status),
                Err(error) => {
                    if !is_not_found_error(&error.message) {
                        return Err(error.message);
                    }
                }
            }
            if let Some(state) = state.as_deref() {
                if !matches!(state, "complete" | "error" | "removed") {
                    if held_now().contains(gid) {
                        continue;
                    }
                    if let Err(error) = self.rpc.force_remove(gid).await {
                        if !is_not_found_error(&error.message) {
                            return Err(error.message);
                        }
                    }
                }
            }
            if !held_now().contains(gid) {
                self.deps.remove_result(gid).await?;
            }
        }
        // 即使一个必需的清理失败，也不释放任何剩余任务。
        if is_stopping() {
            return Ok(());
        }
        let mut options = Map::new();
        options.insert("pause".into(), Value::String("false".into()));
        if self.deps.has_authorize_resume() {
            options.insert(
                "pause-metadata".into(),
                Value::String(
                    prepared
                        .pause_metadata
                        .clone()
                        .unwrap_or_else(|| "false".into()),
                ),
            );
        }
        self.rpc
            .change_global_option(options)
            .await
            .map_err(|e| e.message)?;
        let completed_now = self.deps.completed_gids();
        for gid in &prepared.resume {
            if is_stopping() {
                return Ok(());
            }
            if completed_now.contains(gid) || held_now().contains(gid) {
                continue;
            }
            if self.deps.has_authorize_resume() && !self.deps.authorize_resume(gid).await {
                continue;
            }
            if is_stopping() {
                return Ok(());
            }
            match self.rpc.tell_status(gid, None).await {
                Ok(raw) => {
                    if raw.status == "paused" && !held_now().contains(gid) {
                        if let Err(error) = self.rpc.unpause(gid).await {
                            if !is_not_found_error(&error.message) {
                                return Err(error.message);
                            }
                        }
                    }
                }
                Err(error) => {
                    if !is_not_found_error(&error.message) {
                        return Err(error.message);
                    }
                }
            }
        }
        if !is_stopping() {
            match std::fs::remove_file(&prepared.journal_path) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(())
    }
}

/// 供适配层构造 `legacyWirePath` 目标路径校验时的别名导出。
pub fn wire_path(target_path: &str) -> Result<String, String> {
    legacy_wire_path(target_path, if cfg!(windows) { "win32" } else { "linux" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_run_intent_and_rejects_ambiguous_or_override() {
        let text = "\
/tmp/a.iso
 gid=0123456789abcdef
 pause=true
/tmp/b.iso
 gid=fedcba9876543210
";
        let intent = parse_session_run_intent(text).unwrap();
        assert_eq!(intent.get("0123456789abcdef"), Some(&false));
        assert_eq!(intent.get("fedcba9876543210"), Some(&true));
        assert!(parse_session_run_intent("/x\n gid=bad\n").is_err());
        assert!(
            parse_session_run_intent("/x\n gid=0123456789abcdef\n pause=false\n")
                .unwrap_err()
                .contains("startup pause barrier")
        );
        assert!(
            parse_session_run_intent("/x\n gid=0123456789abcdef\n gid=fedcba9876543210\n").is_err()
        );
        assert_eq!(
            parse_session_run_intent("/x\n gid=0123456789abcdef\n/x2\n gid=0123456789abcdef\n")
                .unwrap_err(),
            "Ambiguous engine session identity during completed-task recovery"
        );
        // 注释与空行被忽略
        assert!(parse_session_run_intent("# comment\n\n")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn validates_strict_journal() {
        let journal =
            parse_journal(r#"{"version":1,"source":"/tmp/a","resume":["0123456789abcdef"]}"#)
                .unwrap();
        assert_eq!(journal.source, "/tmp/a");
        assert!(parse_journal(r#"{"version":1,"source":"/tmp/a","resume":[],"x":1}"#).is_err());
        assert!(parse_journal(r#"{"version":2,"source":"/tmp/a","resume":[]}"#).is_err());
        assert!(parse_journal(r#"{"version":1,"source":"/tmp/a","resume":["bad"]}"#).is_err());
    }

    #[test]
    fn reads_file_run_intent_only_when_needed() {
        let dir = std::env::temp_dir().join(format!("qw-motrix-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("session.txt");
        std::fs::write(
            &file,
            "/a\n gid=0123456789abcdef\n pause=true\n/b\n gid=fedcba9876543210\n",
        )
        .unwrap();
        let intent = read_run_intent(&file, false, &|gids| {
            gids.iter().any(|g| g == "0123456789abcdef")
        })
        .unwrap();
        assert_eq!(intent.len(), 2);
        assert!(read_run_intent(&file, false, &|_| false)
            .unwrap()
            .is_empty());
        let missing = dir.join("missing.txt");
        assert!(read_run_intent(&missing, false, &|_| true)
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_sqlite_run_intent_readonly() {
        let dir = std::env::temp_dir().join(format!("qw-motrix-guard-db-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("aria2.db");
        let _ = std::fs::remove_file(&db);
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "CREATE TABLE task (queue_position INTEGER, gid TEXT, state TEXT, serialized TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO task VALUES (1, '0123456789abcdef', 'waiting', '/a\n gid=0123456789abcdef\n')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO task VALUES (2, 'fedcba9876543210', 'paused', '/b\n gid=fedcba9876543210\n pause=true\n')",
                [],
            )
            .unwrap();
        }
        let intent = read_run_intent(&db, true, &|_| true).unwrap();
        assert_eq!(intent.get("0123456789abcdef"), Some(&true));
        assert_eq!(intent.get("fedcba9876543210"), Some(&false));
        // 没有 task 表的数据库返回空
        let empty = dir.join("empty.db");
        let _ = std::fs::remove_file(&empty);
        Connection::open(&empty)
            .unwrap()
            .execute("CREATE TABLE x(a)", [])
            .unwrap();
        assert!(read_run_intent(&empty, true, &|_| true).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
