// QW 多线程下载管理器 —— Rust 核心
// 设计来源：FluxDown 的运行时切分/工作窃取、Ghost 的带宽自适应思路、
// MDM 的 32 连接与 IDM 列表兼容、IDM 的队列/断点续传。
// 仅实现 HTTP/HTTPS 直链与 yt-dlp 视频任务；FTP/BT/eD2k 留在 1.1。

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::raw::{c_char, c_int};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub mod autostart;
pub mod engines;
pub mod installer;
pub mod roundwin;
pub mod security;
pub mod update;
pub mod yunx;

pub const VERSION: &str = "1.1.0";
const MIN_STEAL: u64 = 256 * 1024;
const CHUNK: u64 = 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Seg {
    pub start: u64,
    pub end: u64,
    pub written: u64,
    pub owner: u16,
    pub done: bool,
}

pub struct Task {
    pub id: i64,
    pub url: String,
    pub dir: String,
    pub name: String,
    pub conns: u16,
    pub kind: String,
    /// 执行这套任务的上游引擎 id；A=builtin，B-M 对应目录字母。
    pub engine: String,
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub status: AtomicU8, // 0 queued 1 running 2 paused 3 done 4 error 5 canceled
    pub speed: AtomicU64,
    pub error: Mutex<String>,
    /// 发布后实际文件名（容器改写扩展名、播放列表文件夹等）；None 时用创建时的 `name`。
    pub resolved_name: Mutex<Option<String>>,
    /// 逐任务选项（JSON 文本）；当前用于 Ghost m3u8_pack 的轨道/字幕/裁剪/解密/直播等草稿选项。
    pub options: Mutex<String>,
    /// 上游 `Task.category`：Ghost 分类 id，空串表示未匹配/未启用。
    pub category: String,
    /// 上游 `Task.checksums`：已完成任务的校验值（算法 -> 小写十六进制）。
    pub checksums: Mutex<BTreeMap<String, String>>,
    pub segs: Mutex<Vec<Seg>>,
    pub stop: AtomicBool,
    pub pause: AtomicBool,
    pub created: i64,
    pub handle: Mutex<Option<JoinHandle<()>>>,
    /// 上游 `DownloadTask.engineTaskId`：Motrix/aria2 GID（创建后填充，供 task tracker 关联）。
    pub engine_task_id: Mutex<Option<String>>,
}

impl Task {
    /// 当前显示/发布文件名：成功提交后的实际文件名优先，否则是创建时的名字。
    pub fn output_name(&self) -> String {
        self.resolved_name
            .lock()
            .ok()
            .and_then(|value| value.clone())
            .unwrap_or_else(|| self.name.clone())
    }

    pub fn set_output_name(&self, name: impl Into<String>) {
        *self.resolved_name.lock().unwrap_or_else(|e| e.into_inner()) = Some(name.into());
    }
}

pub struct Engine {
    pub db: Mutex<rusqlite::Connection>,
    pub dir: String,
    pub tasks: Mutex<HashMap<i64, Arc<Task>>>,
    pub limit_kbps: AtomicU64,
    /// 上游 Ghost `SpeedMeter`：1 秒窗口内所有 Ghost 任务累计字节，用于 GeneralConfig 限速。
    pub ghost_speed_meter: Arc<engines::ghost::SpeedMeter>,
    /// AB 队列子系统（QueueManager + 文件队列存储），由后台 ticker 推进定时/防抖。
    pub queues: Mutex<engines::ab::QueueManager>,
    /// 上游 `QueueEvent` 的待投递队列；Flutter 每 700ms 取走并提示。
    pub ab_queue_events: Mutex<Vec<engines::ab::QueueEvent>>,
    /// 上游 `ManualDownloadQueue`：限制全局同时下载数（队列控制启动的任务不走这里）。
    pub manual_queue: Mutex<engines::ab::ManualDownloadQueue>,
    /// 上游 `TaskService._checksums` 对应运行态。
    pub checksum_jobs: Mutex<HashMap<i64, ChecksumJob>>,
    pub checksum_progress: Mutex<HashMap<i64, u64>>,
    pub checksum_errors: Mutex<HashMap<i64, String>>,
    pub checksum_token: AtomicU64,
}

#[derive(Clone)]
pub struct ChecksumJob {
    pub token: u64,
    pub cancel: Arc<AtomicBool>,
}

static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();

pub fn engine() -> Option<Arc<Engine>> {
    ENGINE.get().cloned()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn status_name(s: u8) -> &'static str {
    match s {
        0 => "queued",
        1 => "running",
        2 => "paused",
        3 => "done",
        4 => "error",
        5 => "canceled",
        _ => "unknown",
    }
}

/// Ghost 近似层：把统一分段表同步成上游 24 字节 `.ghd` 旁车。
/// 真正逐行实现接入后，这里只保留给 Ghost 模块自己写。
fn sync_ghost_record(t: &Task, segs: &[Seg], finished: bool) {
    if t.engine != "ghost" || t.kind == "video" {
        return;
    }
    let path = PathBuf::from(&t.dir).join(&t.name);
    let mut step = engines::ghost::HttpTaskStep::new(0);
    step.task_output_path = path;
    if finished {
        step.delete_record();
        return;
    }
    let total = t.total.load(Ordering::Relaxed);
    if total == 0 || segs.is_empty() {
        return;
    }
    step.file_size = total as i64;
    step.can_use_range_requests = true;
    step.subworkers = segs
        .iter()
        .enumerate()
        .map(|(index, seg)| engines::ghost::HttpSubworker {
            index,
            start: seg.start as i64,
            end: seg.end.saturating_sub(1) as i64,
            received_bytes: seg.written as i64,
        })
        .collect();
    let _ = step.save_record();
}

fn delete_ghost_record(t: &Task) {
    if t.engine != "ghost" || t.kind == "video" {
        return;
    }
    let mut step = engines::ghost::HttpTaskStep::new(0);
    step.task_output_path = PathBuf::from(&t.dir).join(&t.name);
    step.delete_record();
}

/// 由于同时引入 MDM 的 aws-lc-rs 与 QW/Risuko 的 ring，rustls 无法自动选定进程级
/// CryptoProvider；在进程入口统一安装 ring 默认提供者（MDM 自身仍显式使用 aws-lc-rs）。
fn install_rustls_default_provider() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

impl Engine {
    pub fn open(db_path: &str, download_dir: &str) -> rusqlite::Result<Arc<Engine>> {
        install_rustls_default_provider();
        let conn = rusqlite::Connection::open(db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS tasks(
               id INTEGER PRIMARY KEY AUTOINCREMENT, url TEXT NOT NULL, dir TEXT NOT NULL,
               name TEXT NOT NULL, conns INTEGER NOT NULL, kind TEXT NOT NULL,
               engine TEXT NOT NULL DEFAULT 'builtin',
               total INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL,
               status INTEGER NOT NULL DEFAULT 0, options TEXT NOT NULL DEFAULT '',
               category TEXT NOT NULL DEFAULT '',
               checksums TEXT NOT NULL DEFAULT '{}');
             CREATE TABLE IF NOT EXISTS segments(
               task INTEGER NOT NULL, idx INTEGER NOT NULL, start INTEGER NOT NULL,
               end INTEGER NOT NULL, written INTEGER NOT NULL, done INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS settings(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )?;
        // 旧库升级：SQLite 的 CREATE TABLE IF NOT EXISTS 不会补新列。
        let has_engine = {
            let mut stmt = conn.prepare("PRAGMA table_info(tasks)")?;
            let names: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(|row| row.ok())
                .collect();
            names.iter().any(|name| name == "engine")
        };
        if !has_engine {
            conn.execute(
                "ALTER TABLE tasks ADD COLUMN engine TEXT NOT NULL DEFAULT 'builtin'",
                [],
            )?;
        }
        let has_options = {
            let mut stmt = conn.prepare("PRAGMA table_info(tasks)")?;
            let names: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(|row| row.ok())
                .collect();
            names.iter().any(|name| name == "options")
        };
        if !has_options {
            conn.execute(
                "ALTER TABLE tasks ADD COLUMN options TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        let has_category = {
            let mut stmt = conn.prepare("PRAGMA table_info(tasks)")?;
            let names: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(|row| row.ok())
                .collect();
            names.iter().any(|name| name == "category")
        };
        if !has_category {
            conn.execute(
                "ALTER TABLE tasks ADD COLUMN category TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        let has_checksums = {
            let mut stmt = conn.prepare("PRAGMA table_info(tasks)")?;
            let names: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(|row| row.ok())
                .collect();
            names.iter().any(|name| name == "checksums")
        };
        if !has_checksums {
            conn.execute(
                "ALTER TABLE tasks ADD COLUMN checksums TEXT NOT NULL DEFAULT '{}'",
                [],
            )?;
        }
        let queue_folder = std::path::Path::new(db_path)
            .parent()
            .map(|parent| parent.join("queues"))
            .unwrap_or_else(|| PathBuf::from("queues"));
        let now = engines::ab::current_local_time_snapshot();
        let mut queue_manager = engines::ab::QueueManager::new(Arc::new(
            engines::ab::FileQueueDatabase::new(queue_folder),
        ));
        if queue_manager.boot(now).is_err() {
            // 目录不可写等极端场景：退回内存队列，至少保持本次会话的队列功能。
            let mut fallback =
                engines::ab::QueueManager::new(Arc::new(engines::ab::MemoryQueueDatabase::new()));
            let _ = fallback.boot(now);
            queue_manager = fallback;
        }
        let eng = Arc::new(Engine {
            db: Mutex::new(conn),
            dir: download_dir.to_string(),
            tasks: Mutex::new(HashMap::new()),
            limit_kbps: AtomicU64::new(0),
            ghost_speed_meter: Arc::new(engines::ghost::SpeedMeter::new()),
            queues: Mutex::new(queue_manager),
            ab_queue_events: Mutex::new(Vec::new()),
            manual_queue: Mutex::new(engines::ab::ManualDownloadQueue::new()),
            checksum_jobs: Mutex::new(HashMap::new()),
            checksum_progress: Mutex::new(HashMap::new()),
            checksum_errors: Mutex::new(HashMap::new()),
            checksum_token: AtomicU64::new(1),
        });
        eng.load_all();
        eng.restore_motrix_task_gids();
        eng.spawn_queue_ticker();
        Ok(eng)
    }

    /// 从 `task_tracker_state(motrix_id, state)` 恢复 Motrix 任务的 aria2 GID，
    /// 使重启后运行中的任务仍能执行 task tracker 计划/编辑/恢复。
    fn restore_motrix_task_gids(self: &Arc<Self>) {
        let pairs: Vec<(String, String)> = match self.db.lock() {
            Ok(db) => {
                let _ = db.execute_batch(
                    "CREATE TABLE IF NOT EXISTS task_tracker_state (
                        motrix_id TEXT PRIMARY KEY,
                        state TEXT NOT NULL
                    );",
                );
                let Ok(mut stmt) = db.prepare("SELECT motrix_id, state FROM task_tracker_state") else {
                    return;
                };
                let Ok(rows) = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                }) else {
                    return;
                };
                rows.filter_map(Result::ok).collect()
            }
            Err(_) => return,
        };
        let Ok(tasks) = self.tasks.lock() else {
            return;
        };
        for (id, raw) in pairs {
            let Ok(state) = serde_json::from_str::<engines::motrix::task_tracker::TaskTrackerState>(&raw) else {
                continue;
            };
            if state.engine_gid.is_empty() {
                continue;
            }
            let Ok(task_id) = id.parse::<i64>() else {
                continue;
            };
            let Some(task) = tasks.get(&task_id) else {
                continue;
            };
            if task.engine != "motrix" {
                continue;
            }
            if let Ok(mut slot) = task.engine_task_id.lock() {
                if slot.is_none() {
                    *slot = Some(state.engine_gid);
                }
            }
        }
    }

    fn load_all(self: &Arc<Self>) {
        let rows: Vec<(
            i64,
            String,
            String,
            String,
            i64,
            String,
            String,
            i64,
            i64,
            i64,
            String,
            String,
            String,
        )> = {
            let db = self.db.lock().unwrap();
            let mut stmt = db
                .prepare("SELECT id,url,dir,name,conns,kind,engine,total,created,status,options,category,checksums FROM tasks")
                .unwrap();
            let it = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                        r.get(11)?,
                        r.get(12)?,
                    ))
                })
                .unwrap();
            it.filter_map(|x| x.ok()).collect()
        };
        for (
            id,
            url,
            dir,
            name,
            conns,
            kind,
            engine,
            total,
            created,
            status,
            options,
            category,
            checksums,
        ) in rows
        {
            let segs = self.load_segs(id);
            let parsed_checksums: BTreeMap<String, String> =
                serde_json::from_str(&checksums).unwrap_or_default();
            let st = if status == 1 { 2 } else { status as u8 };
            let engine = engines::profile_for(&engine).id.to_string();
            let t = Arc::new(Task {
                id,
                url,
                dir,
                name,
                conns: conns.clamp(1, 1024) as u16,
                kind,
                engine,
                total: AtomicU64::new(total as u64),
                done: AtomicU64::new(segs.iter().map(|s| s.written).sum()),
                status: AtomicU8::new(st),
                speed: AtomicU64::new(0),
                error: Mutex::new(String::new()),
                resolved_name: Mutex::new(None),
                options: Mutex::new(options),
                category,
                checksums: Mutex::new(parsed_checksums),
                segs: Mutex::new(segs),
                stop: AtomicBool::new(false),
                pause: AtomicBool::new(false),
                created,
                handle: Mutex::new(None),
                engine_task_id: Mutex::new(None),
            });
            self.tasks.lock().unwrap().insert(id, t);
        }
    }

    fn load_segs(&self, id: i64) -> Vec<Seg> {
        let db = self.db.lock().unwrap();
        let mut stmt = db
            .prepare("SELECT start,end,written,done FROM segments WHERE task=?1 ORDER BY idx")
            .unwrap();
        let it = stmt
            .query_map([id], |r| {
                Ok(Seg {
                    start: r.get::<_, i64>(0)? as u64,
                    end: r.get::<_, i64>(1)? as u64,
                    written: r.get::<_, i64>(2)? as u64,
                    owner: 0,
                    done: r.get::<_, i64>(3)? != 0,
                })
            })
            .unwrap();
        it.filter_map(|x| x.ok()).collect()
    }

    pub fn save(&self, t: &Task) {
        let segs = t.segs.lock().unwrap().clone();
        let options = t
            .options
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default();
        let checksums = t
            .checksums
            .lock()
            .map(|value| serde_json::to_string(&*value).unwrap_or_else(|_| "{}".to_string()))
            .unwrap_or_else(|_| "{}".to_string());
        let db = self.db.lock().unwrap();
        let _ = db.execute(
            "UPDATE tasks SET total=?1,status=?2,name=?3,dir=?4,conns=?5,engine=?6,options=?7,category=?8,checksums=?9 WHERE id=?10",
            rusqlite::params![
                t.total.load(Ordering::Relaxed) as i64,
                t.status.load(Ordering::Relaxed) as i64,
                t.output_name(),
                t.dir,
                t.conns as i64,
                t.engine,
                options,
                t.category,
                checksums,
                t.id
            ],
        );
        let _ = db.execute("DELETE FROM segments WHERE task=?1", [t.id]);
        for (idx, s) in segs.iter().enumerate() {
            let _ = db.execute(
                "INSERT INTO segments(task,idx,start,end,written,done) VALUES(?1,?2,?3,?4,?5,?6)",
                rusqlite::params![
                    t.id,
                    idx as i64,
                    s.start as i64,
                    s.end as i64,
                    s.written as i64,
                    s.done as i64
                ],
            );
        }
        drop(db);
        sync_ghost_record(t, &segs, t.status.load(Ordering::Relaxed) == 3);
    }

    pub fn add(
        &self,
        url: &str,
        dir: &str,
        name: &str,
        conns: u16,
        kind: &str,
        engine: &str,
    ) -> i64 {
        let created = now_ms();
        let profile = engines::profile_for(engine);
        let conns = conns.clamp(1, 1024).min(profile.max_conns).max(1);
        let engine = profile.id;
        let mut resolved_dir = if dir.trim().is_empty() {
            self.dir.clone()
        } else {
            dir.to_string()
        };
        // 上游 `TaskService.add`：Ghost 开启分类时按扩展名决定 category 与分类子目录。
        let mut category = String::new();
        if engine == "ghost" {
            let (resolved_category, target_dir) = engines::ghost::current_category_config()
                .output_folder_of(name, &resolved_dir, &self.dir, None);
            category = resolved_category;
            resolved_dir = target_dir;
        }
        // IDM 兼容层：默认目录、分类子目录（Video/Compressed/...）与分类标签。
        if engine == "idm" {
            let config = engines::idm::current_idm_config();
            if dir.trim().is_empty() && !config.default_folder.trim().is_empty() {
                resolved_dir = config.default_folder.trim().to_string();
            }
            if config.categories_enabled {
                category = config
                    .category_for_name(name)
                    .map(|cat| cat.id.clone())
                    .unwrap_or_else(|| "other".into());
                let (_, target_dir) = config.category_folder(name, &resolved_dir);
                resolved_dir = target_dir;
            }
        }
        // Ghost 遵循上游 TaskStore.add 的 nameConflict：已存在同名文件/目录或
        // 被未完成任务占用时，按 keepBoth 生成 `stem(1)ext`；overwrite 仅在
        // 不占用未完成任务时尝试删除旧文件后复用原名。
        let mut replaced_completed: Vec<i64> = Vec::new();
        let resolved_name = if engine == "ghost" {
            let choice = engines::ghost::current_general_config().name_conflict;
            let (reserved, completed) = {
                let map = self.tasks.lock().unwrap();
                let reserved: Vec<PathBuf> = map
                    .values()
                    .filter(|t| t.status.load(Ordering::Relaxed) != 3)
                    .map(|t| PathBuf::from(&t.dir).join(&t.name))
                    .collect();
                let target = PathBuf::from(&resolved_dir).join(name);
                let completed: Vec<i64> = map
                    .values()
                    .filter(|t| {
                        t.status.load(Ordering::Relaxed) == 3
                            && PathBuf::from(&t.dir).join(&t.name) == target
                    })
                    .map(|t| t.id)
                    .collect();
                (reserved, completed)
            };
            let resolved = engines::ghost::resolve_name_conflict(
                &PathBuf::from(&resolved_dir),
                name,
                &choice,
                |path| reserved.iter().any(|item| item == path),
            );
            if resolved == name && choice == "overwrite" {
                replaced_completed = completed;
            }
            // 与上游 `_createPlaceholders` 一致：新占位路径旁的旧 `.ghd` 断点记录必须清掉。
            let _ = std::fs::remove_file(format!(
                "{}.ghd",
                PathBuf::from(&resolved_dir).join(&resolved).display()
            ));
            resolved
        } else if engine == "idm" && engines::idm::current_idm_config().unique_filename {
            let reserved: Vec<PathBuf> = {
                let map = self.tasks.lock().unwrap();
                map.values()
                    .filter(|t| t.status.load(Ordering::Relaxed) != 3)
                    .map(|t| PathBuf::from(&t.dir).join(t.output_name()))
                    .collect()
            };
            let dir_path = PathBuf::from(&resolved_dir);
            if !dir_path.join(name).exists()
                && !reserved.iter().any(|path| path == &dir_path.join(name))
            {
                name.to_string()
            } else {
                let path_obj = std::path::Path::new(name);
                let stem = path_obj
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| name.to_string());
                let ext = path_obj
                    .extension()
                    .map(|s| format!(".{}", s.to_string_lossy()))
                    .unwrap_or_default();
                let mut candidate = name.to_string();
                for index in 1..10_000 {
                    let test = format!("{stem} ({index}){ext}");
                    let full = dir_path.join(&test);
                    if !full.exists() && !reserved.iter().any(|path| path == &full) {
                        candidate = test;
                        break;
                    }
                }
                candidate
            }
        } else {
            name.to_string()
        };
        let (id, dir2) = {
            let db = self.db.lock().unwrap();
            let dir = resolved_dir;
            db.execute(
                "INSERT INTO tasks(url,dir,name,conns,kind,engine,total,created,status,category) VALUES(?1,?2,?3,?4,?5,?6,0,?7,0,?8)",
                rusqlite::params![url, dir, resolved_name, conns as i64, kind, engine, created, category],
            ).unwrap();
            (db.last_insert_rowid(), dir)
        };
        if !replaced_completed.is_empty() {
            let mut map = self.tasks.lock().unwrap();
            let removed: Vec<Arc<Task>> = replaced_completed
                .iter()
                .filter_map(|old_id| map.remove(old_id))
                .collect();
            drop(map);
            if let Ok(db) = self.db.lock() {
                for old_id in &replaced_completed {
                    let _ = db.execute("DELETE FROM tasks WHERE id=?1", [old_id]);
                    let _ = db.execute("DELETE FROM segments WHERE task=?1", [old_id]);
                }
            }
            for old in removed {
                // 文件已被新任务覆盖占用，仅清理旧任务的 .ghd 旁车与快照。
                delete_ghost_record(&old);
                let old_target = PathBuf::from(&old.dir).join(&old.name);
                engines::gopeed::remove_snapshot(&old_target);
                engines::builtin::remove_state(&old_target);
            }
        }
        let t = Arc::new(Task {
            id,
            url: url.to_string(),
            dir: dir2,
            name: resolved_name,
            conns,
            kind: kind.to_string(),
            engine: engine.to_string(),
            total: AtomicU64::new(0),
            done: AtomicU64::new(0),
            status: AtomicU8::new(0),
            speed: AtomicU64::new(0),
            error: Mutex::new(String::new()),
            resolved_name: Mutex::new(None),
            options: Mutex::new(String::new()),
            category,
            checksums: Mutex::new(BTreeMap::new()),
            segs: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            pause: AtomicBool::new(false),
            created,
            handle: Mutex::new(None),
            engine_task_id: Mutex::new(None),
        });
        self.tasks.lock().unwrap().insert(id, t);
        id
    }

    /// 创建任务并直接加入指定队列：不立即启动，由队列运行时的活动状态与
    /// 并发上限调度（对应上游 `DownloadSystem.addDownload(queueId = ...)`）。
    pub fn add_queued(
        self: &Arc<Self>,
        url: &str,
        dir: &str,
        name: &str,
        conns: u16,
        kind: &str,
        engine: &str,
        queue_id: i64,
    ) -> Result<i64, String> {
        {
            let queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
            queues.get_queue(queue_id)?;
        }
        let id = self.add(url, dir, name, conns, kind, engine);
        let now = engines::ab::current_local_time_snapshot();
        let result = {
            let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
            queues.add_to_queue(queue_id, id, now)
        };
        if let Err(error) = result {
            self.remove(id);
            return Err(error);
        }
        Ok(id)
    }

    /// 写入逐任务选项并立即持久化，供 m3u8_pack 等需要草稿选项的引擎读取。
    pub fn set_task_options(&self, id: i64, options: &str) {
        let t = match self.tasks.lock().unwrap().get(&id).cloned() {
            Some(t) => t,
            None => return,
        };
        if let Ok(mut slot) = t.options.lock() {
            *slot = options.to_string();
        }
        let db = self.db.lock().unwrap();
        let _ = db.execute(
            "UPDATE tasks SET options=?1 WHERE id=?2",
            rusqlite::params![options, id],
        );
    }

    /// 用户/FFI 手动启动任务：走上游 `ManualDownloadQueue` 全局并发限制。
    pub fn start(self: &Arc<Self>, id: i64) {
        let mut control = EngineQueueControl {
            engine: self.clone(),
        };
        let mut manual = self.manual_queue.lock().unwrap_or_else(|e| e.into_inner());
        let _ = manual.resume(id, &mut control);
    }

    /// 队列控制回调使用的立即启动入口（不改变队列状态，避免持队列锁时重入）。
    fn start_task_now(self: &Arc<Self>, id: i64) {
        let t = match self.tasks.lock().unwrap().get(&id).cloned() {
            Some(t) => t,
            None => return,
        };
        if t.status.load(Ordering::Relaxed) == 1 || t.status.load(Ordering::Relaxed) == 3 {
            return;
        }
        let previous_status = t.status.load(Ordering::Relaxed);
        if previous_status == 5 {
            // 上游 `TaskService.redownload`：重新下载清空旧校验值。
            if let Ok(mut checksums) = t.checksums.lock() {
                checksums.clear();
            }
        }
        if t.engine == "motrix" {
            engines::motrix::task_tracker_service::note_task_control(self, id, false);
        }
        t.stop.store(false, Ordering::Relaxed);
        t.pause.store(false, Ordering::Relaxed);
        t.status.store(1, Ordering::Relaxed);
        {
            let mut segs = t.segs.lock().unwrap();
            for s in segs.iter_mut() {
                if !s.done {
                    s.owner = 0;
                }
            }
        }
        let eng = self.clone();
        let task = t.clone();
        let h = thread::spawn(move || {
            run_task(eng, task);
        });
        *t.handle.lock().unwrap() = Some(h);
    }

    fn set_pause_flag(&self, id: i64) {
        // 注意：不能把取锁写在 `if let` 条件里——临时 MutexGuard 会活到整个 if 块结束，
        // 块内再碰 self.tasks 就会自锁。下面几个方法都在独立语句里克隆出任务。
        let task = self.tasks.lock().unwrap().get(&id).cloned();
        if let Some(t) = task {
            if t.status.load(Ordering::Relaxed) == 1 {
                t.pause.store(true, Ordering::Relaxed);
                if t.engine == "motrix" {
                    engines::motrix::task_tracker_service::note_task_control(self, id, true);
                }
            }
        }
    }

    /// 用户暂停：先按上游 `ManualDownloadQueue.pause` 清掉裁剪标记，再发暂停信号。
    pub fn pause(self: &Arc<Self>, id: i64) {
        let mut control = EngineQueueControl {
            engine: self.clone(),
        };
        let mut manual = self.manual_queue.lock().unwrap_or_else(|e| e.into_inner());
        manual.pause(id, &mut control);
    }

    fn manual_queue_json(&self) -> Value {
        let manual = self.manual_queue.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "maxConcurrent": manual.max_concurrent,
            "active": manual.active_items,
            "pending": manual
                .total_items
                .iter()
                .filter(|id| !manual.active_items.contains(id))
                .copied()
                .collect::<Vec<i64>>(),
            "total": manual.total_items,
            "trimmed": manual.trimmed_items.iter().copied().collect::<Vec<i64>>(),
        })
    }

    pub fn resume(self: &Arc<Self>, id: i64) {
        let task = self.tasks.lock().unwrap().get(&id).cloned();
        if let Some(t) = task {
            if t.status.load(Ordering::Relaxed) == 0
                || t.status.load(Ordering::Relaxed) == 2
                || t.status.load(Ordering::Relaxed) == 4
            {
                self.start(id);
            }
        }
    }

    /// 对应上游 `TaskService.edit(task, {}, newTask)` 的换链部分：
    /// 仅接受 Ghost HTTP 任务；新链接需支持 Range 且大小与原任务一致，
    /// 保留原任务名/目录与断点记录，运行/失败任务按上游降为暂停，切换 URL 后落库。
    pub fn relink(self: &Arc<Self>, id: i64, new_url: &str) -> Result<(), String> {
        let new_url = new_url.trim();
        if new_url.is_empty()
            || !(new_url.starts_with("http://") || new_url.starts_with("https://"))
        {
            return Err("请输入 http/https 链接".to_string());
        }
        let task = self
            .tasks
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| "任务不存在".to_string())?;
        if task.engine != "ghost" || task.kind != "http" {
            return Err("该链接不能用于更换".to_string());
        }
        let saved_options = task
            .options
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default();
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&saved_options) {
            const HTTP_OPTION_KEYS: &[&str] = &[
                "headers",
                "clientProfile",
                "userAgent",
                "subworkerCount",
                "cookie",
                "authInfo",
                "auth_info",
                "username",
                "password",
            ];
            if map
                .keys()
                .any(|key| !HTTP_OPTION_KEYS.contains(&key.as_str()))
            {
                // M3U8 / 视频等其它 Ghost pack 的步骤不适用 HttpTask.relink。
                return Err("该链接不能用于更换".to_string());
            }
        }
        let old_status = task.status.load(Ordering::Relaxed);
        if old_status == 5 {
            return Err("已取消的任务无法更换链接".to_string());
        }
        let old_total = task.total.load(Ordering::Relaxed);
        if old_total == 0 {
            return Err("新链接的内容与原任务不同，请重新添加任务".to_string());
        }
        let profile = engines::profile_for(&task.engine);
        let mut options = engines::ghost::TaskOptions {
            url: new_url.to_string(),
            output_folder: PathBuf::from(&task.dir),
            headers: engines::ghost::current_headers(),
            client_profile: String::new(),
            user_agent: String::new(),
            source_user_agent: String::new(),
            subworker_count: task.conns.min(profile.max_conns).max(1),
            file: None,
        };
        options = engines::ghost::to_preset_options(
            &options,
            &engines::ghost::current_identity_presets(),
        );
        let remote = engines::ghost::probe(&options).map_err(|error| error.to_string())?;
        if !remote.can_use_range_requests {
            return Err("该链接不能用于更换".to_string());
        }
        if remote.file_size == 0 || remote.file_size != old_total {
            return Err("新链接的内容与原任务不同，请重新添加任务".to_string());
        }
        if task.status.load(Ordering::Relaxed) == 1 {
            self.pause(id);
            let deadline = Instant::now() + Duration::from_secs(5);
            while task.status.load(Ordering::Relaxed) == 1 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if task.status.load(Ordering::Relaxed) == 1 {
                return Err("任务暂停超时，请稍后重试".to_string());
            }
        }
        let handle = task.handle.lock().unwrap().take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        let mut tasks = self.tasks.lock().unwrap();
        if !tasks.contains_key(&id) {
            return Err("任务不存在".to_string());
        }
        let old_status = task.status.load(Ordering::Relaxed);
        let new_status = if old_status == 1 || old_status == 4 {
            2
        } else {
            old_status
        };
        let error = if new_status == 2 || new_status == 0 {
            String::new()
        } else {
            task.error.lock().unwrap().clone()
        };
        let new_task = Arc::new(Task {
            id,
            url: new_url.to_string(),
            dir: task.dir.clone(),
            name: task.name.clone(),
            conns: task.conns,
            kind: task.kind.clone(),
            engine: task.engine.clone(),
            total: AtomicU64::new(remote.file_size),
            done: AtomicU64::new(task.done.load(Ordering::Relaxed)),
            status: AtomicU8::new(new_status),
            speed: AtomicU64::new(0),
            error: Mutex::new(error),
            resolved_name: Mutex::new(Some(task.output_name())),
            // 上游 `task.relink(newTask)` 用新解析出的步骤（默认当前请求头/身份预设）
            // 替换旧步骤，这里清空旧任务选项以恢复默认值。
            options: Mutex::new(String::new()),
            category: task.category.clone(),
            checksums: Mutex::new(task.checksums.lock().unwrap().clone()),
            segs: Mutex::new(task.segs.lock().unwrap().clone()),
            stop: AtomicBool::new(false),
            pause: AtomicBool::new(false),
            created: task.created,
            handle: Mutex::new(None),
            engine_task_id: Mutex::new(None),
        });
        tasks.insert(id, new_task.clone());
        drop(tasks);
        self.save(&new_task);
        let _ = self.db.lock().unwrap().execute(
            "UPDATE tasks SET url=?1 WHERE id=?2",
            rusqlite::params![new_url, id],
        );
        Ok(())
    }

    pub fn cancel(self: &Arc<Self>, id: i64, delete_file: bool) {
        self.cancel_checksum(id);
        let task = self.tasks.lock().unwrap().get(&id).cloned();
        if let Some(t) = task {
            t.stop.store(true, Ordering::Relaxed);
            t.pause.store(false, Ordering::Relaxed);
            let p = PathBuf::from(&t.dir).join(&t.name);
            if delete_file {
                let _ = std::fs::remove_file(&p);
            }
            // 取消后不再保留续传快照（无论是否删除文件）。
            engines::gopeed::remove_snapshot(&p);
            engines::builtin::remove_state(&p);
            t.status.store(5, Ordering::Relaxed);
            let _ = self
                .db
                .lock()
                .unwrap()
                .execute("DELETE FROM segments WHERE task=?1", [id]);
            self.save(&t);
            delete_ghost_record(&t);
        }
        self.notify_manual_canceled(id);
    }

    fn notify_manual_canceled(self: &Arc<Self>, id: i64) {
        let mut control = EngineQueueControl {
            engine: self.clone(),
        };
        let mut manual = self.manual_queue.lock().unwrap_or_else(|e| e.into_inner());
        let _ = manual.on_download_canceled(id, &mut control);
    }

    fn notify_manual_removed(self: &Arc<Self>, id: i64) {
        let mut control = EngineQueueControl {
            engine: self.clone(),
        };
        let mut manual = self.manual_queue.lock().unwrap_or_else(|e| e.into_inner());
        let _ = manual.on_download_removed(id, &mut control);
    }

    pub fn remove(self: &Arc<Self>, id: i64) {
        self.cancel_checksum(id);
        let task = self.tasks.lock().unwrap().remove(&id);
        if let Some(t) = task {
            t.stop.store(true, Ordering::Relaxed);
            let target = PathBuf::from(&t.dir).join(&t.name);
            engines::gopeed::remove_snapshot(&target);
            engines::builtin::remove_state(&target);
            let _ = self
                .db
                .lock()
                .unwrap()
                .execute("DELETE FROM tasks WHERE id=?1", [id]);
            let _ = self
                .db
                .lock()
                .unwrap()
                .execute("DELETE FROM segments WHERE task=?1", [id]);
            delete_ghost_record(&t);
        }
        // 从所属队列里摘掉（上游 OnJobRemoved -> removeFromQueue）。
        if let Ok(mut queues) = self.queues.lock() {
            if let Some(queue_id) = queues.find_item_in_queue(id) {
                let _ = queues.on_download_removed(queue_id, id);
            }
        }
        self.notify_manual_removed(id);
    }

    /// 对应上游 `TaskService.startChecksum`：仅已完成任务、单文件输出，
    /// 4 MiB 分块后台计算并实时写回百分比进度；完成后写入 `Task.checksums` 并持久化。
    pub fn start_checksum(self: &Arc<Self>, id: i64, algorithm: &str) -> Result<(), String> {
        let task = self
            .tasks
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| "任务不存在".to_string())?;
        if task.status.load(Ordering::Relaxed) != 3 {
            return Err("仅已完成任务可计算校验值".to_string());
        }
        let algorithm = algorithm.trim().to_ascii_lowercase();
        if !engines::ghost::ALGORITHMS.contains(&algorithm.as_str()) {
            return Err(format!("不支持的校验算法：{algorithm}"));
        }
        {
            let jobs = self.checksum_jobs.lock().unwrap();
            if jobs.contains_key(&id) {
                return Err("正在计算校验值".to_string());
            }
        }
        let token = self.checksum_token.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.checksum_jobs.lock().unwrap().insert(
            id,
            ChecksumJob {
                token,
                cancel: cancel.clone(),
            },
        );
        self.checksum_progress.lock().unwrap().insert(id, 0);
        self.checksum_errors.lock().unwrap().remove(&id);

        let eng = self.clone();
        let task_for_worker = task.clone();
        let path = PathBuf::from(&task.dir).join(&task.name);
        let algorithm_for_worker = algorithm.clone();
        thread::spawn(move || {
            let progress_cancel = cancel.clone();
            let progress_eng = eng.clone();
            let result = engines::ghost::to_checksum(&path, &algorithm_for_worker, |progress| {
                if progress_cancel.load(Ordering::Relaxed) {
                    return;
                }
                let current = progress_eng
                    .checksum_jobs
                    .lock()
                    .map(|jobs| jobs.get(&id).map(|job| job.token) == Some(token))
                    .unwrap_or(false);
                if current {
                    if let Ok(mut map) = progress_eng.checksum_progress.lock() {
                        map.insert(id, progress);
                    }
                }
            });
            let current = eng
                .checksum_jobs
                .lock()
                .map(|jobs| jobs.get(&id).map(|job| job.token) == Some(token))
                .unwrap_or(false);
            if !current || cancel.load(Ordering::Relaxed) {
                return;
            }
            match result {
                Ok(digest) => {
                    if let Ok(mut checksums) = task_for_worker.checksums.lock() {
                        checksums.insert(algorithm_for_worker.clone(), digest);
                    }
                    eng.save(&task_for_worker);
                }
                Err(error) => {
                    if let Ok(mut errors) = eng.checksum_errors.lock() {
                        errors.insert(id, format!("无法读取文件：{error}"));
                    }
                }
            }
            if let Ok(mut jobs) = eng.checksum_jobs.lock() {
                if jobs.get(&id).map(|job| job.token) == Some(token) {
                    jobs.remove(&id);
                }
            }
            if let Ok(mut map) = eng.checksum_progress.lock() {
                map.remove(&id);
            }
        });
        Ok(())
    }

    /// 对应上游 `TaskService.cancelChecksum`：中止后台线程，不保存任何校验值。
    pub fn cancel_checksum(&self, id: i64) {
        let job = self.checksum_jobs.lock().unwrap().remove(&id);
        if let Some(job) = job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.checksum_progress.lock().unwrap().remove(&id);
        self.checksum_errors.lock().unwrap().remove(&id);
    }

    pub fn checksum_status(&self, id: i64) -> Value {
        let task = self.tasks.lock().unwrap().get(&id).cloned();
        let Some(task) = task else {
            return json!({"success": false, "message": "任务不存在"});
        };
        let running = self
            .checksum_jobs
            .lock()
            .map(|jobs| jobs.contains_key(&id))
            .unwrap_or(false);
        let progress = if running {
            self.checksum_progress
                .lock()
                .ok()
                .and_then(|map| map.get(&id).copied())
                .map(|value| json!(value))
                .unwrap_or_else(|| json!(0))
        } else {
            Value::Null
        };
        let error = self
            .checksum_errors
            .lock()
            .ok()
            .and_then(|map| map.get(&id).cloned())
            .map(Value::String)
            .unwrap_or(Value::Null);
        let checksums = task
            .checksums
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default();
        json!({
            "success": true,
            "running": running,
            "progress": progress,
            "error": error,
            "checksums": checksums,
        })
    }

    pub fn list(&self) -> Value {
        let map = self.tasks.lock().unwrap();
        let mut arr = Vec::new();
        let mut ids: Vec<i64> = map.keys().cloned().collect();
        ids.sort();
        for id in ids {
            if let Some(t) = map.get(&id) {
                arr.push(task_json(t));
            }
        }
        Value::Array(arr)
    }
}

/// 把 AB `QueueRuntime` 序列化成 UI/FFI 友好的 JSON（字段名沿用上游 camelCase）。
fn queue_runtime_json(queue: &engines::ab::QueueRuntime) -> Value {
    let model = &queue.queue.model;
    json!({
        "id": queue.queue_id(),
        "name": model.name,
        "maxConcurrent": model.max_concurrent,
        "queueItems": model.queue_items,
        "scheduledTimes": serde_json::to_value(&model.scheduled_times).unwrap_or(Value::Null),
        "stopQueueOnEmpty": model.stop_queue_on_empty,
        "isActive": queue.queue.is_active,
        "active": queue.queue.active,
        "booted": queue.booted,
        "nextStartMs": queue.next_start_ms,
        "nextStopMs": queue.next_stop_ms,
    })
}

/// 上游 `QueueEvent` 的 JSON 形态：`type` + `queueId`，到点事件带 `wasActive`。
fn queue_event_json(event: &engines::ab::QueueEvent) -> Value {
    match event {
        engines::ab::QueueEvent::QueueEndTimeReached {
            queue_id,
            was_active,
        } => json!({
            "type": "queueEndTimeReached",
            "queueId": queue_id,
            "wasActive": was_active,
        }),
        engines::ab::QueueEvent::OnQueueBecomesEmpty { queue_id } => json!({
            "type": "onQueueBecomesEmpty",
            "queueId": queue_id,
        }),
        engines::ab::QueueEvent::OnQueueStartTimeReached {
            queue_id,
            was_active,
        } => json!({
            "type": "onQueueStartTimeReached",
            "queueId": queue_id,
            "wasActive": was_active,
        }),
    }
}

/// 队列状态机 → QW 任务层的控制桥。`start_job` 直接起任务，`stop_job` 发暂停信号，
/// 都只碰任务原子状态，不重新进入 `Engine.queues` 锁。
struct EngineQueueControl {
    engine: Arc<Engine>,
}

impl engines::ab::QueueControl for EngineQueueControl {
    fn can_activate_job(&self, id: i64) -> bool {
        let task = self.engine.tasks.lock().unwrap().get(&id).cloned();
        match task {
            Some(t) => matches!(t.status.load(Ordering::Relaxed), 0 | 2 | 4),
            None => false,
        }
    }

    fn start_job(&mut self, id: i64) {
        self.engine.start_task_now(id);
    }

    fn stop_job(&mut self, id: i64) {
        self.engine.set_pause_flag(id);
    }
}

impl Engine {
    fn spawn_queue_ticker(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        thread::spawn(move || {
            let mut ticks = 0u64;
            loop {
                thread::sleep(Duration::from_millis(100));
                let Some(eng) = weak.upgrade() else {
                    return;
                };
                eng.tick_ab_queues();
                ticks = ticks.wrapping_add(1);
                if ticks % 10 == 0 {
                    // 对应上游 SpeedMeter 的 1 秒 tick：结算当前速度并清零窗口字节。
                    eng.ghost_speed_meter.tick();
                }
                if ticks % 20 == 0 {
                    eng.remove_missing_tasks(
                        engines::ghost::current_general_config().should_remove_missing_tasks,
                    );
                }
            }
        });
    }

    /// 对应上游 `shouldRemoveMissingTasks`：已完成的输出文件被删除/移走后从列表移除。
    fn remove_missing_tasks(self: &Arc<Self>, enabled: bool) {
        if !enabled {
            return;
        }
        let missing: Vec<i64> = {
            let map = self.tasks.lock().unwrap();
            map.values()
                .filter(|t| {
                    t.status.load(Ordering::Relaxed) == 3
                        && !PathBuf::from(&t.dir).join(&t.name).exists()
                })
                .map(|t| t.id)
                .collect()
        };
        for id in missing {
            self.remove(id);
        }
    }

    /// 把队列 active 集中的任务终态回灌给队列状态机（对应上游事件监听）。
    fn reconcile_ab_queues_locked(&self, queues: &mut engines::ab::QueueManager, now_ms: i64) {
        let snapshot: Vec<(i64, Vec<i64>)> = queues
            .get_all()
            .iter()
            .map(|queue| (queue.queue_id(), queue.queue.active.clone()))
            .collect();
        for (queue_id, active) in snapshot {
            for id in active {
                let status = self
                    .tasks
                    .lock()
                    .unwrap()
                    .get(&id)
                    .map(|t| t.status.load(Ordering::Relaxed));
                match status {
                    Some(3) => {
                        let _ = queues.on_download_finished(queue_id, id, now_ms);
                    }
                    Some(2) | Some(4) | Some(5) | None => {
                        let _ = queues.on_download_canceled(queue_id, id, now_ms);
                    }
                    _ => {}
                }
            }
        }
    }

    /// 推进队列定时器与防抖 shake；由后台 ticker 每 100ms 调用。
    pub fn tick_ab_queues(self: &Arc<Self>) {
        let now = engines::ab::current_local_time_snapshot();
        let mut events = Vec::new();
        {
            let mut control = EngineQueueControl {
                engine: self.clone(),
            };
            let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
            self.reconcile_ab_queues_locked(&mut queues, now.now_ms);
            if let Ok(results) = queues.tick_all(now, &mut control) {
                events.extend(results.into_iter().flat_map(|(_, tick)| tick.events));
            }
        }
        if !events.is_empty() {
            self.ab_queue_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(events);
        }
        let mut control = EngineQueueControl {
            engine: self.clone(),
        };
        let mut manual = self.manual_queue.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot: Vec<(i64, Option<u8>)> = manual
            .active_items
            .iter()
            .map(|id| {
                let status = self
                    .tasks
                    .lock()
                    .unwrap()
                    .get(id)
                    .map(|task| task.status.load(Ordering::Relaxed));
                (*id, status)
            })
            .collect();
        for (id, status) in snapshot {
            match status {
                Some(3) => {
                    let _ = manual.on_download_finished(id, &mut control);
                }
                Some(2) | Some(4) | Some(5) | None => {
                    let _ = manual.on_download_canceled(id, &mut control);
                }
                _ => {}
            }
        }
    }

    /// 取走待投递的 AB 队列事件（对应上游 `QueueEvent` 流监听；FFI 轮询消费）。
    pub fn take_queue_events(&self) -> Vec<engines::ab::QueueEvent> {
        std::mem::take(
            &mut *self
                .ab_queue_events
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// 设置全局同时下载数（对应上游设置 `maxConcurrentDownloads`，0 或负数表示不限）。
    pub fn set_max_concurrent_downloads(self: &Arc<Self>, value: i64) -> engines::ab::ShakeResult {
        let mut control = EngineQueueControl {
            engine: self.clone(),
        };
        let mut manual = self.manual_queue.lock().unwrap_or_else(|e| e.into_inner());
        manual.set_max_concurrent(value, &mut control)
    }

    pub fn manual_queue_status_json(&self) -> Value {
        self.manual_queue_json()
    }

    pub fn queues_json(&self) -> Value {
        let queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        Value::Array(queues.get_all().iter().map(queue_runtime_json).collect())
    }

    pub fn add_queue(&self, name: &str) -> Result<i64, String> {
        let now = engines::ab::current_local_time_snapshot();
        let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        queues.add_queue(name, now)
    }

    pub fn delete_queue(&self, queue_id: i64) -> Result<(), String> {
        let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        queues.delete_queue(queue_id)
    }

    pub fn queue_add_tasks(&self, queue_id: i64, ids: &[i64]) -> Result<(), String> {
        {
            let tasks = self.tasks.lock().unwrap().clone();
            for id in ids {
                if !tasks.contains_key(id) {
                    return Err(format!("task {id} not found"));
                }
            }
        }
        let now = engines::ab::current_local_time_snapshot();
        let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        queues.add_to_queue_many(queue_id, ids, now)
    }

    pub fn queue_remove_tasks(&self, queue_id: i64, ids: &[i64]) -> Result<(), String> {
        let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        queues.update_queue(queue_id, |queue| queue.remove_from_queue(ids))
    }

    pub fn queue_clear(&self, queue_id: i64) -> Result<(), String> {
        let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        queues.clear_queue(queue_id)
    }

    pub fn queue_start(
        self: &Arc<Self>,
        queue_id: i64,
    ) -> Result<engines::ab::ShakeResult, String> {
        let mut control = EngineQueueControl {
            engine: self.clone(),
        };
        let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        queues.start_queue(queue_id, &mut control)
    }

    /// 停止队列：发暂停信号并等待活动任务真正停下，再把它们从 active 集清出
    /// （对应上游 `stopAsync` 等待 stopJobs 完成），避免立刻再 start 时旧任务被误判为 canceled。
    pub fn queue_stop(self: &Arc<Self>, queue_id: i64) -> Result<Vec<i64>, String> {
        let active = {
            let mut control = EngineQueueControl {
                engine: self.clone(),
            };
            let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
            let active = queues.get_queue(queue_id)?.queue.active.clone();
            queues.stop_queue(queue_id, &mut control)?;
            active
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let all_stopped = {
                let tasks = self.tasks.lock().unwrap();
                active.iter().all(|id| match tasks.get(id) {
                    Some(t) => t.status.load(Ordering::Relaxed) != 1,
                    None => true,
                })
            };
            if all_stopped {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        {
            let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
            self.reconcile_ab_queues_locked(&mut queues, now_ms());
        }
        Ok(active)
    }

    pub fn queue_update(&self, queue_id: i64, patch: &str) -> Result<(), String> {
        let patch: Value =
            serde_json::from_str(patch).map_err(|e| format!("invalid patch: {e}"))?;
        let object = patch
            .as_object()
            .ok_or_else(|| "patch must be a JSON object".to_string())?;
        let now = engines::ab::current_local_time_snapshot();
        let mut queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(name) = object.get("name").and_then(|v| v.as_str()) {
            queues.set_name(queue_id, name)?;
        }
        if let Some(value) = object.get("maxConcurrent").and_then(|v| v.as_i64()) {
            queues.set_max_concurrent(queue_id, value, now.now_ms)?;
        }
        if let Some(enabled) = object.get("stopQueueOnEmpty").and_then(|v| v.as_bool()) {
            queues.set_stop_queue_on_empty(queue_id, enabled, now.now_ms)?;
        }
        if let Some(times) = object.get("scheduledTimes") {
            let times: engines::ab::ScheduleTimes = if times.is_null() {
                engines::ab::ScheduleTimes::default()
            } else {
                serde_json::from_value(times.clone())
                    .map_err(|e| format!("invalid scheduledTimes: {e}"))?
            };
            queues.set_scheduled_times(queue_id, times, now)?;
        }
        if object.get("clear").and_then(|v| v.as_bool()) == Some(true) {
            queues.clear_queue(queue_id)?;
        }
        if let Some(items) = object.get("addItems").and_then(|v| v.as_array()) {
            let ids: Vec<i64> = items.iter().filter_map(|v| v.as_i64()).collect();
            {
                let tasks = self.tasks.lock().unwrap().clone();
                for id in &ids {
                    if !tasks.contains_key(id) {
                        return Err(format!("task {id} not found"));
                    }
                }
            }
            queues.add_to_queue_many(queue_id, &ids, now)?;
        }
        if let Some(items) = object.get("removeItems").and_then(|v| v.as_array()) {
            let ids: Vec<i64> = items.iter().filter_map(|v| v.as_i64()).collect();
            queues.update_queue(queue_id, |queue| queue.remove_from_queue(&ids))?;
        }
        if let Some(mov) = object.get("move").and_then(|v| v.as_object()) {
            let ids: Vec<i64> = mov
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|items| items.iter().filter_map(|v| v.as_i64()).collect())
                .unwrap_or_default();
            let diff = mov.get("diff").and_then(|v| v.as_i64()).unwrap_or(0);
            queues.update_queue(queue_id, |queue| queue.move_items(&ids, diff))?;
        }
        if let Some(swap) = object.get("swap").and_then(|v| v.as_object()) {
            let order = swap.get("order").and_then(|v| v.as_i64()).unwrap_or(0);
            let to_order = swap.get("toOrder").and_then(|v| v.as_i64()).unwrap_or(0);
            if order >= 0 && to_order >= 0 {
                queues.update_queue(queue_id, |queue| {
                    queue.swap_orders(order as usize, to_order as usize)
                })?;
            }
        }
        Ok(())
    }
}

pub fn task_json(t: &Task) -> Value {
    let total = t.total.load(Ordering::Relaxed);
    let done = t.done.load(Ordering::Relaxed);
    let speed = t.speed.load(Ordering::Relaxed);
    let eta = if speed > 0 && total > done {
        (total - done) / speed
    } else {
        0
    };
    let segs = t.segs.lock().unwrap();
    let seg_json: Vec<Value> = segs
        .iter()
        .map(|s| {
            json!({
                "start": s.start, "end": s.end, "written": s.written, "done": s.done
            })
        })
        .collect();
    let has_options = t
        .options
        .lock()
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    json!({
        "id": t.id, "url": t.url, "dir": t.dir, "name": t.output_name(), "conns": t.conns,
        "kind": t.kind, "engine": t.engine, "total": total, "done": done,
        "speed": speed, "eta": eta,
        "status": status_name(t.status.load(Ordering::Relaxed)),
        "statusCode": t.status.load(Ordering::Relaxed),
        "error": t.error.lock().unwrap().clone(),
        "created": t.created, "category": t.category,
        "checksums": t.checksums.lock().map(|value| value.clone()).unwrap_or_default(),
        "hasOptions": has_options, "segments": seg_json,
        "engineTaskId": t.engine_task_id.lock().ok().and_then(|g| g.clone()).unwrap_or_default(),
    })
}

fn sanitize_name(s: &str) -> String {
    let s = s.split(['?', '#']).next().unwrap_or(s);
    let base = s.rsplit('/').next().unwrap_or("download.bin");
    let base = if base.is_empty() {
        "download.bin"
    } else {
        base
    };
    base.chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c })
        .collect()
}

fn parse_total_from_cr(v: &str) -> Option<u64> {
    // bytes 0-0/12345
    v.rsplit('/').next()?.trim().parse::<u64>().ok()
}

fn probe(client: &reqwest::blocking::Client, url: &str) -> Result<(u64, bool), String> {
    let resp = client
        .get(url)
        .header("Range", "bytes=0-0")
        .send()
        .map_err(|e| e.to_string())?;
    let code = resp.status().as_u16();
    let headers = resp.headers().clone();
    if code == 206 {
        let total = headers
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_total_from_cr)
            .unwrap_or(0);
        if total > 0 {
            return Ok((total, true));
        }
    }
    let total = headers
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    Ok((total, false))
}

fn build_client(profile: &engines::EngineProfile) -> reqwest::blocking::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT_ENCODING,
        reqwest::header::HeaderValue::from_static("identity"),
    );
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(20))
        .user_agent(profile.user_agent)
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .unwrap_or_else(|_| reqwest::blocking::Client::new())
}

fn init_segments(t: &Task, total: u64, conns: u16) -> Vec<Seg> {
    let n = conns.clamp(1, 1024) as u64;
    let mut segs = Vec::new();
    let step = (total + n - 1) / n;
    let mut pos = 0u64;
    while pos < total {
        let end = (pos + step).min(total);
        segs.push(Seg {
            start: pos,
            end,
            written: 0,
            owner: 0,
            done: false,
        });
        pos = end;
    }
    if segs.is_empty() {
        segs.push(Seg {
            start: 0,
            end: total,
            written: 0,
            owner: 0,
            done: false,
        });
    }
    t.total.store(total, Ordering::Relaxed);
    segs
}

fn claim(segs: &Mutex<Vec<Seg>>, worker: u16) -> Option<usize> {
    let mut v = segs.lock().unwrap();
    for (i, s) in v.iter_mut().enumerate() {
        if !s.done && s.owner == 0 {
            s.owner = worker;
            return Some(i);
        }
    }
    let mut best: Option<(usize, u64)> = None;
    for (i, s) in v.iter().enumerate() {
        if s.owner != 0 && !s.done {
            let rem = s.end.saturating_sub(s.start + s.written);
            if rem > MIN_STEAL * 2 && best.map(|(_, r)| rem > r).unwrap_or(true) {
                best = Some((i, rem));
            }
        }
    }
    if let Some((i, rem)) = best {
        let mid = v[i].start + v[i].written + rem / 2;
        let old_end = v[i].end;
        if mid >= old_end {
            return None;
        }
        v[i].end = mid; // 原 worker 下次读 end 会自动缩短
        v.push(Seg {
            start: mid,
            end: old_end,
            written: 0,
            owner: worker,
            done: false,
        });
        return Some(v.len() - 1);
    }
    None
}

fn finish_seg(segs: &Mutex<Vec<Seg>>, idx: usize) {
    if let Some(s) = segs.lock().unwrap().get_mut(idx) {
        s.done = true;
    }
}

fn run_stream(eng: Arc<Engine>, t: Arc<Task>, total: u64) {
    let profile = engines::profile_for(&t.engine);
    let client = build_client(profile);
    let mut resp = match client.get(&t.url).send() {
        Ok(r) if r.status().is_success() => r,
        _ => {
            *t.error.lock().unwrap() = "服务器不支持分段，且单流请求失败".into();
            t.status.store(4, Ordering::Relaxed);
            eng.save(&t);
            return;
        }
    };
    let mut file = match OpenOptions::new()
        .create(true)
        .write(true)
        .open(PathBuf::from(&t.dir).join(&t.name))
    {
        Ok(f) => f,
        Err(e) => {
            *t.error.lock().unwrap() = format!("无法创建文件: {e}");
            t.status.store(4, Ordering::Relaxed);
            eng.save(&t);
            return;
        }
    };
    t.total.store(total, Ordering::Relaxed);
    let mut last = Instant::now();
    let mut last_bytes = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
            break;
        }
        match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if file.write_all(&buf[..n]).is_err() {
                    break;
                }
                let _ = file.flush();
                t.done.fetch_add(n as u64, Ordering::Relaxed);
                if last.elapsed() >= Duration::from_millis(400) {
                    let dt = last.elapsed().as_secs_f64().max(0.001);
                    let d = t.done.load(Ordering::Relaxed).saturating_sub(last_bytes);
                    t.speed.store((d as f64 / dt) as u64, Ordering::Relaxed);
                    last = Instant::now();
                    last_bytes = t.done.load(Ordering::Relaxed);
                    eng.save(&t);
                    let limit = eng.limit_kbps.load(Ordering::Relaxed);
                    if limit > 0 {
                        let secs = n as f64 / (limit as f64 * 1024.0);
                        if secs > 0.002 {
                            thread::sleep(Duration::from_secs_f64(secs));
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }
    t.speed.store(0, Ordering::Relaxed);
    let done = t.done.load(Ordering::Relaxed);
    if t.stop.load(Ordering::Relaxed) {
        t.status.store(5, Ordering::Relaxed);
    } else if t.pause.load(Ordering::Relaxed) {
        t.status.store(2, Ordering::Relaxed);
    } else if total > 0 && done >= total {
        t.status.store(3, Ordering::Relaxed);
    } else {
        t.status.store(4, Ordering::Relaxed);
        if t.error.lock().unwrap().is_empty() {
            *t.error.lock().unwrap() = "下载中断".into();
        }
    }
    eng.save(&t);
}

fn fail_task(eng: &Arc<Engine>, t: &Arc<Task>, message: impl Into<String>) {
    *t.error.lock().unwrap() = message.into();
    t.status.store(4, Ordering::Relaxed);
    t.speed.store(0, Ordering::Relaxed);
    eng.save(t);
}

/// 对应 `features/m3u8_pack` 的执行段：`M3U8Parser.parse(options)` 已在解析器链里完成，
/// 这里把任务选项（保存的轨道/字幕/密钥等）应用到任务上，并跑主步骤与字幕步骤。
fn execute_ghost_m3u8_task(
    eng: Arc<Engine>,
    t: Arc<Task>,
    mut task: engines::ghost::M3U8Task,
    config: engines::ghost::M3U8Config,
) {
    let runtime = engines::ghost::M3U8Runtime::new(config.install_folder.clone());
    let saved_options = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    if let Ok(value) = serde_json::from_str::<Value>(&saved_options) {
        engines::ghost::apply_m3u8_options(&mut task, &value);
    }
    t.status.store(1, Ordering::Relaxed);
    let ffmpeg_path = engines::ghost::FFmpegRuntime::default().path();

    let cancel = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    {
        let watch_task = t.clone();
        let watch_cancel = cancel.clone();
        let watch_finished = finished.clone();
        thread::spawn(move || {
            while !watch_finished.load(Ordering::Relaxed) {
                if watch_task.stop.load(Ordering::Relaxed)
                    || watch_task.pause.load(Ordering::Relaxed)
                {
                    watch_cancel.store(true, Ordering::Relaxed);
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
    }

    let progress_task = t.clone();
    let progress_eng = eng.clone();
    let mut last_save = Instant::now();
    let mut on_step = |step: &engines::ghost::M3U8TaskStep, file_size: u64| {
        let total = if file_size > 0 { file_size } else { 100 };
        let done = if file_size > 0 {
            step.received_bytes.min(file_size)
        } else {
            step.progress.clamp(0.0, 100.0) as u64
        };
        progress_task.total.store(total, Ordering::Relaxed);
        progress_task.done.store(done, Ordering::Relaxed);
        progress_task.speed.store(step.speed, Ordering::Relaxed);
        if last_save.elapsed() >= Duration::from_millis(400) {
            last_save = Instant::now();
            progress_eng.save(&progress_task);
        }
    };
    let hooks = ghost_run_hooks(eng.clone(), t.clone());
    let main_result = engines::ghost::run_main_step_with_hooks(
        &mut task,
        &runtime,
        &config,
        &ffmpeg_path,
        cancel.clone(),
        Some(&mut on_step),
        Some(&hooks),
    );
    if let Err(error) = main_result {
        finished.store(true, Ordering::Relaxed);
        fail_task(&eng, &t, error.to_string());
        return;
    }

    let main_completed = task.main_step.status == engines::ghost::TaskStatus::Completed;
    let mut subtitle_error: Option<String> = None;
    if main_completed {
        for index in 0..task.subtitle_steps.len() {
            let key = task.subtitle_steps[index].key();
            if !task.subtitle_languages.contains(&key) {
                continue;
            }
            if let Err(error) = engines::ghost::run_subtitle_step_with_hooks(
                &mut task,
                index,
                &runtime,
                &config,
                &ffmpeg_path,
                cancel.clone(),
                Some(&hooks),
            ) {
                subtitle_error = Some(error.to_string());
                break;
            }
            if cancel.load(Ordering::Relaxed) {
                break;
            }
        }
    }
    finished.store(true, Ordering::Relaxed);

    if let Some(error) = subtitle_error {
        fail_task(&eng, &t, error);
        return;
    }
    t.speed.store(0, Ordering::Relaxed);
    if cancel.load(Ordering::Relaxed)
        || task.status == engines::ghost::TaskStatus::Paused
        || task.status == engines::ghost::TaskStatus::Waiting
    {
        let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
        t.status.store(status, Ordering::Relaxed);
    } else if task.status == engines::ghost::TaskStatus::Failed {
        let message = task
            .main_step
            .error
            .as_ref()
            .map(|error| error.to_string())
            .unwrap_or_else(|| "M3U8 下载失败".to_string());
        fail_task(&eng, &t, message);
        return;
    } else {
        let size = task.file_size.max(1);
        t.total.store(size, Ordering::Relaxed);
        t.done.store(size, Ordering::Relaxed);
        t.status.store(3, Ordering::Relaxed);
    }
    eng.save(&t);
}

/// Ghost 解析器链配置（对应上游各 pack 的 `config.py` 开关；配置页尚未接入，
/// 先取上游默认值：`githubConfig.enabled = false`、`arxivConfig.isEnabled = true`）。
fn ghost_parser_chain_config() -> engines::ghost::ParserChainConfig {
    engines::ghost::current_parser_chain_config()
}

/// 该解析器是否已在 Rust 侧接入执行层（`run_ghost_parse_chain` 能真正把它跑起来）。
fn ghost_parser_wired(parser: engines::ghost::GhostParserId) -> bool {
    use engines::ghost::GhostParserId as Id;
    matches!(
        parser,
        Id::WrappedLink
            | Id::Ed2k
            | Id::Bili
            | Id::YtDlp
            | Id::Bittorrent
            | Id::GitHub
            | Id::M3U8
            | Id::Arxiv
            | Id::HuggingFace
            | Id::Ftp
            | Id::Zip
            | Id::Video
            | Id::Http
    )
}

/// 解析器链运行结果：`Done` 表示任务已走到终态；`Retry` 表示解析阶段失败、可按链回落。
enum GhostParserRun {
    Done,
    Retry(String),
}

/// Ghost 统一任务入口，对应上游 `feature_service._parse(options)`：
/// 先按 `priority` 稳定排序匹配全部解析器；未 probe 只跑 `matched[0]`，
/// 已 probe 依次尝试并在解析失败时记「无法按内容解析，按普通文件下载」回落，
/// 最后一个解析器的失败才让任务失败。
fn run_ghost_task(eng: Arc<Engine>, t: Arc<Task>) {
    let profile = engines::profile_for(&t.engine);
    let saved_options = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let saved_value = serde_json::from_str::<Value>(&saved_options).ok();
    // 对应上游 `TaskOptions.headers` 默认 `currentHeaders()`：任务显式提供
    // headers 对象时使用任务值（含空对象），否则取当前选中的请求头预设。
    let headers: HashMap<String, String> =
        match saved_value.as_ref().and_then(|value| value.get("headers")) {
            Some(Value::Object(map)) => map
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect(),
            _ => engines::ghost::current_headers(),
        };
    // 对应上游 `TaskOptions.fromOptions`：逐任务选项可覆盖 clientProfile / userAgent /
    // sourceUserAgent / subworkerCount；未提供时沿用默认值（clientProfile 留空以便
    // `toPresetOptions` 套用身份预设）。
    let saved_str = |key: &str| -> Option<String> {
        saved_value
            .as_ref()
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    };
    let client_profile = saved_str("clientProfile").unwrap_or_default();
    let user_agent = saved_str("userAgent").unwrap_or_else(|| profile.user_agent.to_string());
    let source_user_agent = saved_str("sourceUserAgent").unwrap_or_default();
    let subworker_count = saved_value
        .as_ref()
        .and_then(|value| value.get("subworkerCount"))
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .map(|value| value.clamp(1, 1024) as u16)
        .unwrap_or_else(|| t.conns.min(profile.max_conns).max(1));
    let options = engines::ghost::TaskOptions {
        url: t.url.clone(),
        output_folder: PathBuf::from(&t.dir),
        headers,
        client_profile,
        user_agent,
        source_user_agent,
        subworker_count,
        file: None,
    };
    let config = ghost_parser_chain_config();
    run_ghost_parse_chain(eng, t, options, &config);
}

fn run_ghost_parse_chain(
    eng: Arc<Engine>,
    t: Arc<Task>,
    options: engines::ghost::TaskOptions,
    config: &engines::ghost::ParserChainConfig,
) {
    // 对应上游 `_parse` 开头 `options = toPresetOptions(options)`。
    let options =
        engines::ghost::to_preset_options(&options, &engines::ghost::current_identity_presets());
    let matched = engines::ghost::matched_parsers(&options, config);
    if matched.is_empty() {
        fail_task(&eng, &t, "不支持该链接");
        return;
    }
    // 未 probe 时上游只允许 matched[0]；如果它尚未接入执行层，按“解析失败回落”
    // 处理，继续尝试 matched 里后续的解析器（通常是 http）。当前已移植解析器均接入执行层。
    let end = if !options.is_probed() && ghost_parser_wired(matched[0]) {
        1
    } else {
        matched.len()
    };
    let last = end - 1;
    for (index, parser) in matched[..end].iter().enumerate() {
        match ghost_run_parser(&eng, &t, *parser, &options, config) {
            GhostParserRun::Done => return,
            GhostParserRun::Retry(reason) => {
                if index == last {
                    fail_task(&eng, &t, reason);
                    return;
                }
                eprintln!(
                    "无法按内容解析，按普通文件下载 {}（{}）：{}",
                    options.url,
                    parser.parser_id(),
                    reason
                );
            }
        }
    }
}

fn ghost_run_parser(
    eng: &Arc<Engine>,
    t: &Arc<Task>,
    parser: engines::ghost::GhostParserId,
    options: &engines::ghost::TaskOptions,
    config: &engines::ghost::ParserChainConfig,
) -> GhostParserRun {
    use engines::ghost::GhostParserId as Id;
    match parser {
        Id::Bili => {
            let parser = engines::ghost::BilibiliParser::new();
            match parser.parse_options(options) {
                Ok(mut task) => {
                    // 应用侧新建任务时填写的文件名优先：覆盖解析器生成的默认名，保持
                    // 任务表里的 name 与实际落盘路径一致（打开文件夹、续传都依赖它）。
                    let mut has_saved_base_name = false;
                    if let Ok(raw) = t.options.lock() {
                        if let Ok(saved) = serde_json::from_str::<Value>(&raw) {
                            if let Some(options) =
                                saved.get("bili").or_else(|| saved.get("biliOptions"))
                            {
                                has_saved_base_name = options
                                    .get("baseName")
                                    .and_then(Value::as_str)
                                    .map(|value| !value.trim().is_empty())
                                    .unwrap_or(false);
                                task.apply_options_json(options);
                            }
                        }
                    }
                    if !has_saved_base_name && !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    let total = task.file_size.max(0) as u64;
                    t.total.store(total, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    let hooks = ghost_run_hooks(eng.clone(), t.clone());
                    let runtime = engines::ghost::FFmpegRuntime::default();
                    match engines::ghost::run_bilibili_task(&mut task, hooks, &runtime) {
                        Ok(engines::ghost::RunOutcome::Completed) => {
                            let total = task.file_size.max(0) as u64;
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Ok(engines::ghost::RunOutcome::Cancelled) => {
                            let received: u64 = task
                                .steps
                                .iter()
                                .map(|step| step.received_bytes.max(0) as u64)
                                .sum();
                            t.done.store(received, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
                            t.status.store(status, Ordering::Relaxed);
                        }
                        Err(error) => {
                            fail_task(eng, t, error.to_string());
                            return GhostParserRun::Done;
                        }
                    }
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::WrappedLink => {
            // 对应上游 `WrappedLinkParser.parse`：解包后 `self.pack.parse` 重新走整条链。
            match engines::ghost::WrappedLinkParser::new().unwrap_options(options) {
                Ok(inner) => run_ghost_parse_chain(eng.clone(), t.clone(), inner, config),
                Err(error) => return GhostParserRun::Retry(error.to_string()),
            }
            GhostParserRun::Done
        }
        Id::M3U8 => {
            let m3u8_config = engines::ghost::current_m3u8_config();
            let runtime = engines::ghost::M3U8Runtime::new(m3u8_config.install_folder.clone());
            match engines::ghost::parse_m3u8_options(
                options,
                &m3u8_config,
                &runtime,
                Some(t.name.as_str()),
            ) {
                Ok(task) => {
                    execute_ghost_m3u8_task(eng.clone(), t.clone(), task, m3u8_config);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::Http => {
            if !options.is_probed() {
                // 对应上游 `HttpParser.parse`：未 probe → probe → `self.pack.parse(已 probe)` 回到链上。
                if t.total.load(Ordering::Relaxed) > 0 {
                    // 续传路径：任务表已有总大小，沿用原行为不再探测。
                    run_ghost_http_task(eng.clone(), t.clone(), None, &options, &options.url);
                    return GhostParserRun::Done;
                }
                match engines::ghost::probe(options) {
                    Ok(remote) => {
                        let mut probed = options.clone();
                        probed.file = Some(remote);
                        run_ghost_parse_chain(eng.clone(), t.clone(), probed, config);
                        return GhostParserRun::Done;
                    }
                    Err(error) => fail_task(eng, t, error.to_string()),
                }
                return GhostParserRun::Done;
            }
            run_ghost_http_task(
                eng.clone(),
                t.clone(),
                options.file.clone(),
                &options,
                &options.url,
            );
            GhostParserRun::Done
        }
        Id::GitHub => {
            let mut github = config.github.clone();
            match github.parse(options) {
                Ok(mut task) => {
                    // 应用侧新建任务时填写的文件名优先：覆盖解析器生成的默认名，保持
                    // 任务表里的 name 与实际落盘路径一致（打开文件夹、续传都依赖它）。
                    if !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    let total = task.task.file_size;
                    t.total.store(total, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    let hooks = ghost_run_hooks(eng.clone(), t.clone());
                    match task.step.run(hooks) {
                        Ok(engines::ghost::RunOutcome::Completed) => {
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Ok(engines::ghost::RunOutcome::Cancelled) => {
                            t.done
                                .store(task.step.step.base.received_bytes, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
                            t.status.store(status, Ordering::Relaxed);
                        }
                        Err(error) => {
                            fail_task(eng, t, error.to_string());
                            return GhostParserRun::Done;
                        }
                    }
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::Ftp => {
            let parser = engines::ghost::FtpParser::new();
            match parser.parse(options) {
                Ok(mut task) => {
                    // 应用侧新建任务时填写的文件名优先：覆盖解析器生成的默认名，保持
                    // 任务表里的 name 与实际落盘路径一致（打开文件夹、续传都依赖它）。
                    if !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    let total = task.task.file_size;
                    t.total.store(total, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    // 对应上游 `setStatus(Running)`：FtpTask::run 只执行 Running 状态下的待办步骤。
                    task.set_status(engines::ghost::TaskStatus::Running);
                    let hooks = ghost_run_hooks(eng.clone(), t.clone());
                    match task.run(hooks) {
                        Ok(engines::ghost::RunOutcome::Completed) => {
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Ok(engines::ghost::RunOutcome::Cancelled) => {
                            let received: u64 =
                                task.task.steps.iter().map(|step| step.received_bytes).sum();
                            t.done.store(received, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
                            t.status.store(status, Ordering::Relaxed);
                        }
                        Err(error) => {
                            fail_task(eng, t, error.to_string());
                            return GhostParserRun::Done;
                        }
                    }
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::HuggingFace => {
            let parser = engines::ghost::HuggingFaceParser::new(config.huggingface.clone());
            match parser.parse(options) {
                Ok(mut task) => {
                    // 应用侧新建任务时填写的文件名优先：覆盖解析器生成的默认名，保持
                    // 任务表里的 name 与实际落盘路径一致（打开文件夹、续传都依赖它）。
                    if !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    let total = task.task.file_size;
                    t.total.store(total, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    task.set_status(engines::ghost::TaskStatus::Running);
                    let hooks = ghost_run_hooks(eng.clone(), t.clone());
                    match task.run(hooks, &config.huggingface) {
                        Ok(engines::ghost::RunOutcome::Completed) => {
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Ok(engines::ghost::RunOutcome::Cancelled) => {
                            let received: u64 =
                                task.task.steps.iter().map(|step| step.received_bytes).sum();
                            t.done.store(received, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
                            t.status.store(status, Ordering::Relaxed);
                        }
                        Err(error) => {
                            fail_task(eng, t, error.to_string());
                            return GhostParserRun::Done;
                        }
                    }
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::Arxiv => {
            let parser = engines::ghost::ArxivParser::new();
            match parser.parse(options) {
                Ok(mut task) => {
                    // 应用侧新建任务时填写的文件名优先：覆盖解析器生成的默认名，保持
                    // 任务表里的 name 与实际落盘路径一致（打开文件夹、续传都依赖它）。
                    if !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    // 保存的源码/BibTeX 勾选对应上游 `ArxivTask.setOptions`。
                    let saved = t
                        .options
                        .lock()
                        .map(|value| value.clone())
                        .unwrap_or_default();
                    if !saved.trim().is_empty() {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&saved) {
                            task.set_options(&value);
                        }
                    }
                    let total = task.task.file_size;
                    t.total.store(total, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    task.set_status(engines::ghost::TaskStatus::Running);
                    let hooks = ghost_run_hooks(eng.clone(), t.clone());
                    match task.run(hooks) {
                        Ok(engines::ghost::RunOutcome::Completed) => {
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Ok(engines::ghost::RunOutcome::Cancelled) => {
                            let received: u64 =
                                task.task.steps.iter().map(|step| step.received_bytes).sum();
                            t.done.store(received, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
                            t.status.store(status, Ordering::Relaxed);
                        }
                        Err(error) => {
                            fail_task(eng, t, error.to_string());
                            return GhostParserRun::Done;
                        }
                    }
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::Zip => {
            let parser = engines::ghost::ZipParser::new();
            match parser.parse(options) {
                Ok(mut task) => {
                    // 应用侧新建任务时填写的文件名优先：覆盖解析器生成的默认名，保持
                    // 任务表里的 name 与实际落盘路径一致（打开文件夹、续传都依赖它）。
                    if !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    let total = task.task.file_size;
                    t.total.store(total, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    // 对应上游 `setStatus(Running)`：ZipTask::run 只执行 Running 状态下的待办步骤。
                    task.set_status(engines::ghost::TaskStatus::Running);
                    let hooks = ghost_run_hooks(eng.clone(), t.clone());
                    match task.run(hooks) {
                        Ok(engines::ghost::RunOutcome::Completed) => {
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Ok(engines::ghost::RunOutcome::Cancelled) => {
                            let received: u64 =
                                task.task.steps.iter().map(|step| step.received_bytes).sum();
                            t.done.store(received, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
                            t.status.store(status, Ordering::Relaxed);
                        }
                        Err(error) => {
                            fail_task(eng, t, error.to_string());
                            return GhostParserRun::Done;
                        }
                    }
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::Video => {
            let parser = engines::ghost::VideoParser::new();
            match parser.parse(options) {
                Ok(mut task) => {
                    // 应用侧新建任务时填写的文件名优先：覆盖解析器生成的默认名，保持
                    // 任务表里的 name 与实际落盘路径一致（打开文件夹、续传都依赖它）。
                    if !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    let total = task.task.file_size;
                    t.total.store(total, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    task.set_status(engines::ghost::TaskStatus::Running);
                    let hooks = ghost_run_hooks(eng.clone(), t.clone());
                    // 未裁剪且无独立音轨时直接按 Range 步骤下载原视频，不需要 ffmpeg 二进制；
                    // 需要合并/裁剪时才在 FFmpegStep 里调用 FFmpegRuntime。
                    let runtime = engines::ghost::FFmpegRuntime::default();
                    match task.run_with_runtime(hooks, &runtime) {
                        Ok(engines::ghost::RunOutcome::Completed) => {
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Ok(engines::ghost::RunOutcome::Cancelled) => {
                            let (_, _, received) = task.current_snapshot();
                            t.done.store(received, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
                            t.status.store(status, Ordering::Relaxed);
                        }
                        Err(error) => {
                            fail_task(eng, t, error.to_string());
                            return GhostParserRun::Done;
                        }
                    }
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::YtDlp => {
            let runtime = engines::ghost::default_yt_dlp_runtime();
            let parser = engines::ghost::YtDlpParser::new(runtime.clone());
            match parser.parse(options) {
                Ok(mut task) => {
                    if !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    if let Ok(raw) = t.options.lock() {
                        if let Ok(saved) = serde_json::from_str::<Value>(&raw) {
                            if let Some(saved_options) =
                                saved.get("ytdlp").or_else(|| saved.get("ytDlpOptions"))
                            {
                                engines::ghost::apply_youtube_options_json(
                                    &mut task,
                                    saved_options,
                                );
                            }
                        }
                    }
                    let total = task.file_size.max(0) as u64;
                    t.total.store(total, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    let hooks = ghost_run_hooks(eng.clone(), t.clone());
                    let runtime_config = engines::ghost::current_yt_dlp_config();
                    let ffmpeg = engines::ghost::FFmpegRuntime::default();
                    match engines::ghost::run_youtube_task(
                        &mut task,
                        &runtime,
                        &ffmpeg,
                        &runtime_config,
                        hooks,
                    ) {
                        Ok(engines::ghost::RunOutcome::Completed) => {
                            let total = task.file_size.max(t.total.load(Ordering::Relaxed));
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Ok(engines::ghost::RunOutcome::Cancelled) => {
                            t.done.store(task.received_bytes, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
                            t.status.store(status, Ordering::Relaxed);
                        }
                        Err(error) => {
                            fail_task(eng, t, error.to_string());
                            return GhostParserRun::Done;
                        }
                    }
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::Bittorrent => {
            let parser = engines::ghost::TorrentParser::new(config.bittorrent.clone());
            match parser.parse(options) {
                Ok(mut task) => {
                    if !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    if let Ok(raw) = t.options.lock() {
                        if let Ok(saved) = serde_json::from_str::<Value>(&raw) {
                            if let Some(saved_options) =
                                saved.get("bt").or_else(|| saved.get("btOptions"))
                            {
                                task.apply_options_json(saved_options);
                            }
                        }
                    }
                    let total: u64 = task
                        .files
                        .iter()
                        .filter(|file| file.selected)
                        .map(|file| file.size)
                        .sum();
                    t.total.store(total, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    let cancel = engines::risuko::mirror::CancelToken::new();
                    let cancel_thread = cancel.clone();
                    let stop_task = t.clone();
                    let monitor_done = Arc::new(AtomicBool::new(false));
                    let monitor_done_thread = monitor_done.clone();
                    let monitor = thread::spawn(move || {
                        while !monitor_done_thread.load(Ordering::Relaxed) {
                            if stop_task.stop.load(Ordering::Relaxed)
                                || stop_task.pause.load(Ordering::Relaxed)
                            {
                                cancel_thread.cancel();
                                break;
                            }
                            thread::sleep(Duration::from_millis(100));
                        }
                    });
                    let tracker_texts = engines::ghost::fetch_tracker_texts(&config.bittorrent);
                    let progress_task = t.clone();
                    let progress_eng = eng.clone();
                    let result = engines::ghost::run_bittorrent_task(
                        &mut task,
                        &config.bittorrent,
                        &tracker_texts,
                        cancel,
                        |snapshot| {
                            if snapshot.total_wanted > 0 {
                                progress_task
                                    .total
                                    .store(snapshot.total_wanted, Ordering::Relaxed);
                            }
                            progress_task
                                .done
                                .store(snapshot.received_bytes, Ordering::Relaxed);
                            progress_task
                                .speed
                                .store(snapshot.download_rate, Ordering::Relaxed);
                        },
                    );
                    monitor_done.store(true, Ordering::Relaxed);
                    let _ = monitor.join();
                    match result {
                        Ok(run_result) => {
                            let total = task
                                .file_size
                                .max(run_result.files.iter().map(|file| file.length).sum::<u64>());
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Err(error) => {
                            let cancelled =
                                t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed);
                            if cancelled && !t.stop.load(Ordering::Relaxed) {
                                t.done.store(task.received_bytes, Ordering::Relaxed);
                                t.speed.store(0, Ordering::Relaxed);
                                t.status.store(2, Ordering::Relaxed);
                            } else if cancelled {
                                t.done.store(task.received_bytes, Ordering::Relaxed);
                                t.speed.store(0, Ordering::Relaxed);
                                t.status.store(5, Ordering::Relaxed);
                            } else {
                                fail_task(eng, t, error.to_string());
                                return GhostParserRun::Done;
                            }
                        }
                    }
                    let _ = progress_eng;
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        Id::Ed2k => {
            let parser = engines::ghost::Ed2kParser::new();
            match parser.parse(options) {
                Ok(mut task) => {
                    if !t.name.trim().is_empty() {
                        task.set_name(&t.name);
                    }
                    t.total.store(task.file_size, Ordering::Relaxed);
                    t.status.store(1, Ordering::Relaxed);
                    let cancel = engines::risuko::mirror::CancelToken::new();
                    let cancel_thread = cancel.clone();
                    let stop_task = t.clone();
                    let monitor_done = Arc::new(AtomicBool::new(false));
                    let monitor_done_thread = monitor_done.clone();
                    let monitor = thread::spawn(move || {
                        while !monitor_done_thread.load(Ordering::Relaxed) {
                            if stop_task.stop.load(Ordering::Relaxed)
                                || stop_task.pause.load(Ordering::Relaxed)
                            {
                                cancel_thread.cancel();
                                break;
                            }
                            thread::sleep(Duration::from_millis(100));
                        }
                    });
                    let ed2k_config = engines::ghost::current_ed2k_config();
                    let cache_dir = dirs::data_local_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join("GhostDownloader");
                    let servers =
                        engines::ghost::load_or_fetch_server_endpoints(&ed2k_config, &cache_dir);
                    let progress_task = t.clone();
                    let result = engines::ghost::run_ed2k_task(
                        &mut task,
                        &ed2k_config,
                        servers,
                        cancel,
                        |snapshot| {
                            if snapshot.file_size > 0 {
                                progress_task
                                    .total
                                    .store(snapshot.file_size, Ordering::Relaxed);
                            }
                            progress_task
                                .done
                                .store(snapshot.received_bytes, Ordering::Relaxed);
                            progress_task.speed.store(snapshot.speed, Ordering::Relaxed);
                        },
                    );
                    monitor_done.store(true, Ordering::Relaxed);
                    let _ = monitor.join();
                    match result {
                        Ok(_) => {
                            let total = task.file_size.max(t.total.load(Ordering::Relaxed));
                            t.total.store(total, Ordering::Relaxed);
                            t.done.store(total, Ordering::Relaxed);
                            t.speed.store(0, Ordering::Relaxed);
                            t.status.store(3, Ordering::Relaxed);
                        }
                        Err(error) => {
                            let cancelled =
                                t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed);
                            if cancelled && !t.stop.load(Ordering::Relaxed) {
                                t.done.store(task.received_bytes, Ordering::Relaxed);
                                t.speed.store(0, Ordering::Relaxed);
                                t.status.store(2, Ordering::Relaxed);
                            } else if cancelled {
                                t.done.store(task.received_bytes, Ordering::Relaxed);
                                t.speed.store(0, Ordering::Relaxed);
                                t.status.store(5, Ordering::Relaxed);
                            } else {
                                fail_task(eng, t, error.to_string());
                                return GhostParserRun::Done;
                            }
                        }
                    }
                    eng.save(t);
                    GhostParserRun::Done
                }
                Err(error) => GhostParserRun::Retry(error.to_string()),
            }
        }
        other => GhostParserRun::Retry(format!("{} 尚未接入执行层", other.parser_id())),
    }
}

/// 把 Ghost 执行层的 `RunHooks` 映射到任务表：限速、暂停/取消、每秒进度与落库。
fn ghost_run_hooks(eng: Arc<Engine>, t: Arc<Task>) -> engines::ghost::RunHooks {
    let chunk = Arc::new(AtomicU64::new(0));
    let report_chunk = chunk.clone();
    let report_meter = eng.ghost_speed_meter.clone();
    let report_speed: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |bytes: u64| {
        report_meter.add_speed(bytes);
        report_chunk.store(bytes, Ordering::Relaxed);
    });

    let wait_meter = eng.ghost_speed_meter.clone();
    let wait_task = t.clone();
    let limit_eng = eng.clone();
    let limit_chunk = chunk.clone();
    let wait_speed_limit: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let config = engines::ghost::current_general_config();
        if config.speed_limit_enabled {
            // 上游 GeneralDownload 限速：跨所有 Ghost 任务共享 1 秒窗口。
            wait_meter.wait_for_speed_limit(&|| {
                wait_task.stop.load(Ordering::Relaxed) || wait_task.pause.load(Ordering::Relaxed)
            });
            return;
        }
        let limit = limit_eng.limit_kbps.load(Ordering::Relaxed);
        if limit > 0 {
            let bytes = limit_chunk.load(Ordering::Relaxed);
            let seconds = bytes as f64 / (limit as f64 * 1024.0);
            if seconds > 0.002 {
                thread::sleep(Duration::from_secs_f64(seconds));
            }
        }
    });

    let cancel_task = t.clone();
    let cancelled: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
        cancel_task.stop.load(Ordering::Relaxed) || cancel_task.pause.load(Ordering::Relaxed)
    });

    let progress_task = t.clone();
    let progress_eng = eng;
    let progress: Arc<dyn Fn(u64, u64, f64) + Send + Sync> =
        Arc::new(move |received: u64, speed: u64, percent: f64| {
            progress_task.done.store(received, Ordering::Relaxed);
            progress_task.speed.store(speed, Ordering::Relaxed);
            let total = progress_task.total.load(Ordering::Relaxed);
            if percent >= 100.0 && total > 0 {
                progress_task.done.store(total, Ordering::Relaxed);
            }
            progress_eng.save(&progress_task);
        });

    engines::ghost::RunHooks {
        report_speed,
        wait_speed_limit,
        cancelled,
        progress,
        auto_speed_up: engines::ghost::current_general_config().auto_speed_up,
    }
}

fn run_ghost_http_task(
    eng: Arc<Engine>,
    t: Arc<Task>,
    probed: Option<engines::ghost::RemoteFile>,
    options: &engines::ghost::TaskOptions,
    url: &str,
) {
    let profile = engines::profile_for(&t.engine);
    let known = t.total.load(Ordering::Relaxed);
    let mut last_modified = String::new();
    let (mut total, ranges) = if known == 0 {
        match probed {
            Some(remote) => {
                last_modified = remote.last_modified;
                (remote.file_size, remote.can_use_range_requests)
            }
            None => (known, true),
        }
    } else {
        (known, true)
    };

    let mut step = engines::ghost::HttpTaskStep::new(0);
    // 包裹链接/重定向后实际下载地址是解析链里的 options.url，不一定是任务表里的原始 URL。
    step.url = url.to_string();
    step.file_size = total as i64;
    step.can_use_range_requests = ranges && total > 0;
    step.subworker_count = options.subworker_count.min(profile.max_conns).max(1);
    // 沿用解析链上已套用身份预设与任务保存请求头的选项（对应上游 buildStep）。
    step.headers = options.headers.clone();
    step.client_profile = options.client_profile.clone();
    step.user_agent = if options.user_agent.is_empty() {
        profile.user_agent.to_string()
    } else {
        options.user_agent.clone()
    };
    step.last_modified = last_modified;
    step.task_output_path = PathBuf::from(&t.dir).join(&t.name);
    t.total.store(total, Ordering::Relaxed);
    t.status.store(1, Ordering::Relaxed);

    let hooks = ghost_run_hooks(eng.clone(), t.clone());
    let outcome = step.run(hooks);
    match outcome {
        Ok(engines::ghost::RunOutcome::Completed) => {
            total = step.base.received_bytes.max(total);
            t.total.store(total, Ordering::Relaxed);
            t.done.store(total, Ordering::Relaxed);
            t.speed.store(0, Ordering::Relaxed);
            t.status.store(3, Ordering::Relaxed);
        }
        Ok(engines::ghost::RunOutcome::Cancelled) => {
            t.done.store(step.base.received_bytes, Ordering::Relaxed);
            t.speed.store(0, Ordering::Relaxed);
            let status = if t.stop.load(Ordering::Relaxed) { 5 } else { 2 };
            t.status.store(status, Ordering::Relaxed);
        }
        Err(error) => {
            fail_task(&eng, &t, error.to_string());
            return;
        }
    }
    eng.save(&t);
}

/// Gopeed 执行层接入：按上游 `Resolve` + `Start` 的 Range 分段/顺序流跑完整任务。
/// 把统一任务与逐任务 options 映射成 Gopeed 上游 `base.Request`（附加请求头放进 ReqExtra）。
fn gopeed_request_for_task(t: &Task) -> engines::gopeed::base::Request {
    let mut req = engines::gopeed::base::Request::default();
    req.raw_url = t.url.clone();
    req.url = t.url.clone();
    let request_options = task_request_options(t);
    if request_options.headers.is_some() || request_options.cookie.is_some() {
        let mut header: std::collections::BTreeMap<String, String> = request_options
            .headers
            .unwrap_or_default()
            .into_iter()
            .collect();
        if let Some(cookie) = request_options.cookie {
            header.entry("Cookie".to_string()).or_insert(cookie);
        }
        req.extra = Some(engines::gopeed::http::ReqExtra {
            method: String::new(),
            header,
            body: String::new(),
        });
    }
    // 任务选项 `gopeed.httpHeaderRules` 对应上游 DownloaderStoreConfig.HTTPHeaderRules：
    // 规则头只填默认值（任务已有头优先），合并结果随任务请求保存。
    let rules: Vec<engines::gopeed::HttpHeaderRule> = t
        .options
        .lock()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("gopeed")
                .and_then(|gopeed| gopeed.get("httpHeaderRules"))
                .cloned()
        })
        .and_then(|rules| serde_json::from_value(rules).ok())
        .unwrap_or_default();
    if !rules.is_empty() {
        engines::gopeed::apply_http_header_rules(&mut req, &rules);
    }
    req
}

fn run_gopeed_task(eng: Arc<Engine>, t: Arc<Task>) {
    let lower_entry = t.url.trim().to_ascii_lowercase();
    let path_entry = lower_entry.split(['?', '#']).next().unwrap_or(&lower_entry);
    let is_magnet = lower_entry.starts_with("magnet:");
    let is_torrent_url = ((lower_entry.starts_with("http://")
        || lower_entry.starts_with("https://")
        || lower_entry.starts_with("file://"))
        && path_entry.ends_with(".torrent"))
        || (!lower_entry.contains("://") && path_entry.ends_with(".torrent"));
    if is_magnet || is_torrent_url {
        if is_magnet {
            if let Err(error) = engines::gopeed::bt::parse_magnet(&t.url) {
                fail_task(&eng, &t, error);
                return;
            }
        }
        run_bt_download_task(eng, t);
        return;
    }
    if lower_entry.starts_with("ed2k:") {
        run_risuko_ed2k_task(eng, t);
        return;
    }
    let is_streaming_or_ftp = lower_entry.starts_with("ftp://")
        || lower_entry.starts_with("ftps://")
        || lower_entry.starts_with("sftp://")
        || path_entry.ends_with(".m3u8")
        || path_entry.ends_with(".m3u");
    if is_streaming_or_ftp {
        // 上游 Gopeed 的 FTP/HLS 协议执行层复用 vendored Risuko 协议栈（阻塞任务入口）。
        run_risuko_task(eng, t);
        return;
    }
    let profile = engines::profile_for(&t.engine);
    let mut config = engines::gopeed::Config::default();
    config.user_agent = profile.user_agent.to_string();
    config.connections = t.conns.min(profile.max_conns).max(1) as i32;
    let req = gopeed_request_for_task(&t);

    let cancelled = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));

    // 上游只认 context 取消；这里把任务级 stop/pause 映射成引擎取消信号。
    {
        let watch_task = t.clone();
        let watch_cancel = cancelled.clone();
        let watch_finished = finished.clone();
        thread::spawn(move || {
            while !watch_finished.load(Ordering::Relaxed) {
                if watch_task.stop.load(Ordering::Relaxed)
                    || watch_task.pause.load(Ordering::Relaxed)
                {
                    watch_cancel.store(true, Ordering::Relaxed);
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
    }

    t.status.store(1, Ordering::Relaxed);
    let outcome = match engines::gopeed::resolve(&req, &config, &cancelled) {
        Ok(outcome) => outcome,
        Err(error) => {
            finished.store(true, Ordering::Relaxed);
            if t.stop.load(Ordering::Relaxed) {
                t.status.store(5, Ordering::Relaxed);
            } else if t.pause.load(Ordering::Relaxed) {
                t.status.store(2, Ordering::Relaxed);
            } else {
                fail_task(&eng, &t, error.to_string());
                return;
            }
            eng.save(&t);
            return;
        }
    };

    if outcome.meta.resource.size > 0 {
        t.total
            .store(outcome.meta.resource.size as u64, Ordering::Relaxed);
    }
    // 任务名优先；上游解析出的文件名只在任务没名字时补位。
    let mut name = t.name.clone();
    if name.trim().is_empty() {
        name = if outcome.meta.resource.name.is_empty() {
            "download.bin".to_string()
        } else {
            outcome.meta.resource.name.clone()
        };
    }
    let target = PathBuf::from(&t.dir).join(&name);

    let progress = Arc::new(engines::gopeed::GopeedProgress::default());
    // 全局限速与统一核心同口径：按本块字节数折算休眠。
    let limit_eng = eng.clone();
    progress.set_pacer(Some(Arc::new(move |bytes: u64| {
        let limit = limit_eng.limit_kbps.load(Ordering::Relaxed);
        if limit > 0 {
            let seconds = bytes as f64 / (limit as f64 * 1024.0);
            if seconds > 0.002 {
                thread::sleep(Duration::from_secs_f64(seconds));
            }
        }
    })));

    // 进度采样线程：每 400ms 把 Gopeed 内部计数器同步到任务记录。
    let reporter = {
        let report_task = t.clone();
        let report_eng = eng.clone();
        let report_progress = progress.clone();
        let report_finished = finished.clone();
        thread::spawn(move || {
            let mut last = Instant::now();
            let mut last_bytes = 0u64;
            loop {
                thread::sleep(Duration::from_millis(400));
                if report_finished.load(Ordering::Relaxed) {
                    break;
                }
                let downloaded = report_progress.downloaded().max(0) as u64;
                let total = report_progress.total().max(0) as u64;
                let dt = last.elapsed().as_secs_f64().max(0.001);
                let delta = downloaded.saturating_sub(last_bytes);
                report_task.done.store(downloaded, Ordering::Relaxed);
                if total > 0 {
                    report_task.total.store(total, Ordering::Relaxed);
                }
                report_task
                    .speed
                    .store((delta as f64 / dt) as u64, Ordering::Relaxed);
                last = Instant::now();
                last_bytes = downloaded;
                report_eng.save(&report_task);
            }
        })
    };

    let result = engines::gopeed::start_gopeed(
        outcome,
        &config,
        &target,
        progress.clone(),
        cancelled.clone(),
    );
    finished.store(true, Ordering::Relaxed);
    let _ = reporter.join();

    t.speed.store(0, Ordering::Relaxed);
    t.done
        .store(progress.downloaded().max(0) as u64, Ordering::Relaxed);
    if progress.total() > 0 {
        t.total
            .store(progress.total().max(0) as u64, Ordering::Relaxed);
    }
    match result {
        Ok(outcome) => {
            let final_size = outcome.size.max(0) as u64;
            t.total.store(final_size, Ordering::Relaxed);
            t.done.store(final_size, Ordering::Relaxed);
            t.status.store(3, Ordering::Relaxed);
        }
        Err(error) => {
            if error.cancelled {
                let stopped = t.stop.load(Ordering::Relaxed);
                let status = if stopped { 5 } else { 2 };
                if stopped {
                    // 用户取消：清掉暂停/中断时留下的续传快照。
                    engines::gopeed::remove_snapshot(&target);
                }
                t.status.store(status, Ordering::Relaxed);
            } else {
                fail_task(&eng, &t, error.to_string());
                return;
            }
        }
    }
    eng.save(&t);
}

/// 逐任务 options 中的通用 HTTP 请求选项（与 Ghost m3u8 草稿共用同一个 JSON）。
/// 支持 `headers` 对象、`cookie` 字符串以及 `authInfo`/`auth_info`（username + password）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TaskRequestOptions {
    headers: Option<HashMap<String, String>>,
    cookie: Option<String>,
    username: Option<String>,
    password: Option<String>,
}

fn task_request_options(t: &Task) -> TaskRequestOptions {
    let raw = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    parse_task_request_options(&raw)
}

fn parse_task_request_options(raw: &str) -> TaskRequestOptions {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return TaskRequestOptions::default();
    };
    let Some(object) = value.as_object() else {
        return TaskRequestOptions::default();
    };
    let headers = object
        .get("headers")
        .and_then(|v| v.as_object())
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect::<HashMap<String, String>>()
        })
        .filter(|map| !map.is_empty());
    let cookie = object
        .get("cookie")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string);
    let auth = object
        .get("authInfo")
        .or_else(|| object.get("auth_info"))
        .and_then(|v| v.as_object());
    let pick = |keys: &[&str]| -> Option<String> {
        if let Some(auth) = auth {
            for key in keys {
                if let Some(text) = auth
                    .get(*key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    return Some(text.to_string());
                }
            }
        }
        for key in keys {
            if let Some(text) = object
                .get(*key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                return Some(text.to_string());
            }
        }
        None
    };
    let username = pick(&["userName", "username", "user_name"]);
    let password = pick(&["password"]);
    TaskRequestOptions {
        headers,
        cookie,
        username,
        password,
    }
}

/// 把逐任务 options 里的请求头与 Basic 凭据写入 AB `HttpDownloadItem`。
fn apply_request_options_to_ab_item(
    item: &mut engines::ab::HttpDownloadItem,
    options: &TaskRequestOptions,
) {
    if let Some(headers) = options.headers.clone() {
        item.headers = Some(headers);
    }
    if options.username.is_some() || options.password.is_some() {
        item.username = options.username.clone();
        item.password = options.password.clone();
    }
}

/// AB 执行层接入：用上游 `HttpDownloadJob` + `AbJobRunner` 的 Range 分片、
/// `.json` 分片存档、暂停/恢复和限速跑完整任务。
fn run_ab_task(eng: Arc<Engine>, t: Arc<Task>) {
    use engines::ab::{
        AbJobRunner, FileDestination, HttpDownloadItem, HttpDownloadJob, PartListFileStorage,
        ReqwestAbClient, LENGTH_UNKNOWN,
    };

    let profile = engines::profile_for(&t.engine);
    let known = t.total.load(Ordering::Relaxed);
    let conns = t.conns.min(profile.max_conns).max(1) as i64;
    let path = PathBuf::from(&t.dir).join(&t.name);
    let destination = match FileDestination::open(&path) {
        Ok(destination) => destination,
        Err(error) => {
            fail_task(&eng, &t, format!("无法创建文件: {error}"));
            return;
        }
    };
    let mut item = HttpDownloadItem::new(t.url.clone(), t.id, t.dir.clone(), t.name.clone());
    item.content_length = if known > 0 {
        known as i64
    } else {
        LENGTH_UNKNOWN
    };
    item.preferred_connection_count = Some(conns as i32);
    item.user_agent = Some(profile.user_agent.to_string());
    item.speed_limit = eng.limit_kbps.load(Ordering::Relaxed).saturating_mul(1024) as i64;
    apply_request_options_to_ab_item(&mut item, &task_request_options(&t));
    t.total.store(known, Ordering::Relaxed);

    let job = HttpDownloadJob::new(item);
    let store = PartListFileStorage::new(PathBuf::from(&t.dir).join(".qwget-ab"));
    let progress_task = t.clone();
    let progress_sample = Arc::new(Mutex::new((Instant::now(), 0u64)));
    let progress: Arc<dyn Fn(i64, Vec<engines::ab::RangedPart>) + Send + Sync> =
        Arc::new(move |downloaded: i64, _parts| {
            let downloaded = downloaded.max(0) as u64;
            progress_task.done.store(downloaded, Ordering::Relaxed);
            let mut sample = progress_sample.lock().unwrap();
            let elapsed = sample.0.elapsed();
            if elapsed >= Duration::from_millis(400) {
                let delta = downloaded.saturating_sub(sample.1);
                progress_task.speed.store(
                    (delta as f64 / elapsed.as_secs_f64().max(0.001)) as u64,
                    Ordering::Relaxed,
                );
                *sample = (Instant::now(), downloaded);
            }
        });

    let mut runner = AbJobRunner::new(
        job,
        Arc::new(ReqwestAbClient::new()),
        destination,
        conns,
        512 * 1024,
    )
    .with_parts_store(store)
    .with_progress_callback(progress);
    let control = runner.control();

    let monitor_done = Arc::new(AtomicBool::new(false));
    let monitor_task = t.clone();
    let monitor_done_flag = monitor_done.clone();
    let monitor = thread::spawn(move || {
        while !monitor_done_flag.load(Ordering::Relaxed) {
            if monitor_task.stop.load(Ordering::Relaxed) {
                control.cancel();
                return;
            }
            if monitor_task.pause.load(Ordering::Relaxed) {
                control.pause();
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    });

    let result = runner.run();
    monitor_done.store(true, Ordering::Relaxed);
    let _ = monitor.join();

    let result = match result {
        Ok(result) => result,
        Err(error) => {
            fail_task(&eng, &t, error.to_string());
            return;
        }
    };
    let final_total = runner.job.item.content_length.max(0) as u64;
    let final_total = if final_total > 0 {
        final_total
    } else {
        runner.job.downloaded_size().max(0) as u64
    };
    t.total.store(final_total, Ordering::Relaxed);
    t.done.store(
        runner.job.downloaded_size().max(0) as u64,
        Ordering::Relaxed,
    );
    t.speed.store(0, Ordering::Relaxed);

    if result.completed {
        t.done.store(final_total, Ordering::Relaxed);
        t.status.store(3, Ordering::Relaxed);
    } else if t.stop.load(Ordering::Relaxed) {
        t.status.store(5, Ordering::Relaxed);
    } else if result.paused && t.pause.load(Ordering::Relaxed) {
        t.status.store(2, Ordering::Relaxed);
    } else if result.paused {
        // 用户已经点了恢复，新的执行线程会接管，旧线程只退出。
        return;
    } else {
        let message = result
            .errors
            .first()
            .map(|(from, error)| format!("part {from}: {error}"))
            .unwrap_or_else(|| "下载失败".into());
        fail_task(&eng, &t, message);
        return;
    }
    eng.save(&t);
}

/// 把统一的 QW 任务与逐任务 options 映射成上游 `HttpDownloadTaskInfo`。
fn xdm_task_info_from_task(t: &Task, max_piece: i32) -> engines::xdm::host::HttpDownloadTaskInfo {
    let request_options = task_request_options(t);
    let auth_info = request_options
        .username
        .clone()
        .map(|user_name| engines::xdm::AuthInfo {
            user_name,
            password: request_options.password.clone(),
        });
    let download_in_order = t
        .options
        .lock()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("xdm")
                .and_then(|xdm| xdm.get("downloadInOrder"))
                .and_then(|flag| flag.as_bool())
        })
        .unwrap_or(false);
    engines::xdm::host::HttpDownloadTaskInfo {
        id: t.id,
        url: t.url.clone(),
        file_name: t.name.clone(),
        respect_file_name: true,
        cookie: request_options.cookie,
        headers: request_options.headers,
        origin: None,
        category_id: None,
        target_folder: t.dir.clone(),
        max_piece,
        auth_info,
        known_file_size: None,
        download_in_order,
    }
}

/// 上游 `partFileName(id)`（XDM `downloaders/Models.kt`）：流式输出的部分文件名。
fn xdm_part_file_name(id: i64) -> String {
    format!(".{:x}.xdm-part", id as u64)
}

/// 上游 `FileNameHelper.getExtension(file)`：含点扩展名；没有前置字符的点返回空。
fn xdm_name_extension(file: &str) -> String {
    match file.rfind('.') {
        Some(index) if index > 0 => file[index..].to_string(),
        _ => String::new(),
    }
}

/// 上游 `FileNameHelper.getFileNameWithoutExtension(name)`。
fn xdm_name_without_extension(name: &str) -> String {
    match name.rfind('.') {
        Some(index) if index > 0 => name[..index].to_string(),
        _ => name.to_string(),
    }
}

/// 上游 `uniqueFileName(name, taken)`：已占用时为 `stem_1.ext`、`stem_2.ext`……
fn xdm_unique_name(name: &str, taken: &dyn Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let base = xdm_name_without_extension(name);
    let ext = xdm_name_extension(name);
    let mut n = 0u32;
    loop {
        n += 1;
        let candidate = format!("{base}_{n}{ext}");
        if !taken(&candidate) {
            return candidate;
        }
    }
}

/// 上游 `moveTree(from, to)`：同卷改名，否则递归复制后删除源。
fn xdm_move_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
        let meta = std::fs::metadata(from)?;
        if meta.is_dir() {
            std::fs::create_dir_all(to)?;
            for entry in std::fs::read_dir(from)? {
                let entry = entry?;
                copy_tree(&entry.path(), &to.join(entry.file_name()))?;
            }
        } else {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(from, to)?;
        }
        Ok(())
    }
    copy_tree(from, to)?;
    let removed = if from.is_dir() {
        std::fs::remove_dir_all(from)
    } else {
        std::fs::remove_file(from)
    };
    if let Err(err) = removed {
        let _ = if to.is_dir() {
            std::fs::remove_dir_all(to)
        } else {
            std::fs::remove_file(to)
        };
        return Err(err);
    }
    Ok(())
}

fn xdm_is_out_of_space(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "enospc",
        "no space left on device",
        "not enough space on the disk",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// 等 XDM 流式任务结束、被停止或暂停，并把最终状态写回 QW 任务。
fn monitor_xdm_stream_task(
    eng: Arc<Engine>,
    t: Arc<Task>,
    task: Arc<engines::xdm::StreamingDownloaderTask>,
) {
    // 运行中的 HLS/DASH 任务登记为预览源：预览服务请求 `/play/<token>/index.m3u8` 时从这里取。
    {
        let preview_task = task.clone();
        engines::xdm::previews::register_preview_source(t.id, move || preview_task.preview());
    }
    loop {
        let status = t.status.load(Ordering::Relaxed);
        if status == 2 || status == 3 || status == 4 {
            break;
        }
        if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
            // 停止/暂停由 `stop()` 等工作线程收尾并回报 Paused；等它回报后再清理。
            task.stop();
            loop {
                let status = t.status.load(Ordering::Relaxed);
                if status == 2 || status == 3 || status == 4 || status == 5 {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if t.stop.load(Ordering::Relaxed) {
        t.status.store(5, Ordering::Relaxed);
        t.speed.store(0, Ordering::Relaxed);
        task.delete_temp();
    }
    // 暂停保留预览入口与令牌（恢复后同一链接继续可用）；结束/停止则注销并切断旧链接。
    if t.status.load(Ordering::Relaxed) == 2 {
        engines::xdm::previews::unregister_preview_source(t.id);
    } else {
        engines::xdm::previews::close_preview(t.id);
    }
    eng.save(&t);
}

fn motrix_manual_trackers(t: &Task) -> Vec<String> {
    let raw = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for object in [Some(&value), value.get("motrix")].into_iter().flatten() {
        for key in ["btTrackers", "manualTrackers", "trackers"] {
            if let Some(items) = object.get(key).and_then(Value::as_array) {
                for item in items.iter().filter_map(Value::as_str) {
                    let item = item.trim().to_string();
                    if !item.is_empty() && !out.contains(&item) {
                        out.push(item);
                    }
                }
            }
        }
    }
    out
}

fn motrix_task_option(t: &Task, keys: &[&str]) -> Option<String> {
    let raw = t.options.lock().ok()?.clone();
    let value: Value = serde_json::from_str(&raw).ok()?;
    for key in keys {
        if let Some(text) = value.get(*key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return Some(text.trim().to_string());
            }
        }
    }
    None
}

fn set_motrix_task_options(t: &Task, updates: &[(&str, Value)]) {
    let raw = t.options.lock().map(|value| value.clone()).unwrap_or_default();
    let mut value = serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({}));
    if !value.is_object() {
        value = json!({});
    }
    if let Some(object) = value.as_object_mut() {
        for (key, item) in updates {
            object.insert((*key).to_string(), item.clone());
        }
    }
    if let Ok(text) = serde_json::to_string(&value) {
        if let Ok(mut slot) = t.options.lock() {
            *slot = text;
        }
    }
}

fn motrix_reserve_gid() -> String {
    for _ in 0..8 {
        let mut bytes = [0u8; 8];
        if getrandom::getrandom(&mut bytes).is_ok() {
            let gid: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            if gid.chars().any(|c| c != '0') {
                return gid;
            }
        }
    }
    format!("{:016x}", now_ms() as u64)
}

fn motrix_torrent_source(t: &Task) -> bool {
    if motrix_task_option(t, &["motrixTorrentMetaPath", "torrentMetaPath"]).is_some() {
        return true;
    }
    let lower = t.url.trim().to_ascii_lowercase();
    if lower.starts_with("magnet:") {
        return false;
    }
    let path = lower.split(['?', '#']).next().unwrap_or(&lower);
    path.ends_with(".torrent")
}

/// 读取/下载 `.torrent` 元数据并落盘到任务目录 `.motrix/<task>.torrent`。
async fn load_motrix_torrent_metadata(
    t: &Task,
    settings: &engines::motrix::config_builder::EngineSettings,
    headers: &[(String, String)],
) -> Result<Vec<u8>, String> {
    if let Some(path) = motrix_task_option(t, &["motrixTorrentMetaPath", "torrentMetaPath"]) {
        if std::path::Path::new(&path).is_file() {
            return std::fs::read(&path).map_err(|error| error.to_string());
        }
    }
    let url = t.url.trim();
    let lower = url.to_ascii_lowercase();
    let bytes = if lower.starts_with("file://") {
        let parsed = url::Url::parse(url).map_err(|error| error.to_string())?;
        let path = parsed.to_file_path().map_err(|_| "无效的 file:// 种子路径".to_string())?;
        std::fs::read(path).map_err(|error| error.to_string())?
    } else if !lower.contains("://") {
        std::fs::read(url).map_err(|error| error.to_string())?
    } else if lower.starts_with("http://") || lower.starts_with("https://") {
        let client = reqwest::Client::builder()
            .user_agent(&settings.user_agent)
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .map_err(|error| error.to_string())?;
        let mut request = client.get(url);
        for (name, value) in headers {
            let Ok(header_name) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            let Ok(header_value) = reqwest::header::HeaderValue::from_str(value) else {
                continue;
            };
            request = request.header(header_name, header_value);
        }
        let response = request.send().await.map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("下载种子文件失败：HTTP {}", response.status()));
        }
        if response.content_length().unwrap_or(0) > 64 * 1024 * 1024 {
            return Err("种子文件过大（超过 64 MiB）".into());
        }
        let bytes = response.bytes().await.map_err(|error| error.to_string())?;
        if bytes.len() > 64 * 1024 * 1024 {
            return Err("种子文件过大（超过 64 MiB）".into());
        }
        bytes.to_vec()
    } else {
        return Err(format!("不支持的种子地址：{url}"));
    };
    let meta_dir = PathBuf::from(&t.dir).join(".motrix");
    std::fs::create_dir_all(&meta_dir).map_err(|error| error.to_string())?;
    let path = meta_dir.join(format!("{}.torrent", t.id));
    std::fs::write(&path, &bytes).map_err(|error| error.to_string())?;
    set_motrix_task_options(
        t,
        &[(
            "motrixTorrentMetaPath",
            json!(path.to_string_lossy().to_string()),
        )],
    );
    Ok(bytes)
}

/// 把 QW 任务交给 Motrix 适配层：连接本地 aria2 JSON-RPC，
/// 通过 `Aria2Adapter::create_download` / `add_torrent` 创建任务并轮询状态。
fn run_motrix_task(eng: Arc<Engine>, t: Arc<Task>) {
    use engines::motrix::aria2_adapter::{
        connect_motrix_adapter, AddTorrentParams, CreateDownloadParams, ResumePolicy,
    };
    use engines::motrix::settings_store::load_motrix_settings;
    use engines::motrix::task_tracker_service::TaskTrackerService;
    use engines::motrix::translate::translate_raw_to_task;
    use engines::motrix::types::{Aria2TaskStatus, TaskStatus};

    let _ = std::thread::Builder::new()
        .name("qw-motrix-task".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    *t.error.lock().unwrap() = format!("Motrix runtime init failed: {e}");
                    t.status.store(4, Ordering::Relaxed);
                    eng.save(&t);
                    return;
                }
            };
            rt.block_on(async move {
                let settings = load_motrix_settings();
                let mut connected =
                    connect_motrix_adapter(settings.rpc_port, &settings.rpc_secret).await;
                if connected.is_err() {
                    if let Err(start_error) =
                        engines::motrix::host::ensure_motrix_engine(&t.dir, &settings).await
                    {
                        *t.error.lock().unwrap() =
                            format!("Motrix aria2c start failed: {start_error}");
                        t.status.store(4, Ordering::Relaxed);
                        eng.save(&t);
                        return;
                    }
                    for _ in 0..20 {
                        connected =
                            connect_motrix_adapter(settings.rpc_port, &settings.rpc_secret).await;
                        if connected.is_ok() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                }
                let adapter = match connected {
                    Ok(adapter) => adapter,
                    Err(e) => {
                        *t.error.lock().unwrap() = format!(
                            "{e}（aria2c 未安装或 Motrix RPC 端口 {} 不可用）",
                            settings.rpc_port
                        );
                        t.status.store(4, Ordering::Relaxed);
                        eng.save(&t);
                        return;
                    }
                };
                adapter.set_seeding_defaults(
                    Some(settings.seed_time as i64 * 60),
                    Some(settings.seed_ratio),
                );
                // 引擎恢复：让 tracker 宿主推送缓存全局项并恢复任务归属。
                engines::motrix::tracker_host::ensure_started(eng.clone());
                engines::motrix::tracker_host::notify_engine_ready(eng.clone());

                let request_options = task_request_options(&t);
                let mut headers: Vec<(String, String)> = request_options
                    .headers
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                if let Some(cookie) = request_options.cookie {
                    headers.push(("Cookie".to_string(), cookie));
                }
                let mut extra = serde_json::Map::new();
                if let Some(user) = request_options.username {
                    extra.insert("http-user".into(), serde_json::json!(user));
                }
                if let Some(password) = request_options.password {
                    extra.insert("http-passwd".into(), serde_json::json!(password));
                }
                let lower_url = t.url.trim().to_ascii_lowercase();
                let is_magnet = lower_url.starts_with("magnet:");
                let is_torrent = motrix_torrent_source(&t);
                let is_bt = is_magnet || is_torrent;
                let manual_trackers = if is_bt {
                    motrix_manual_trackers(&t)
                } else {
                    Vec::new()
                };
                if !manual_trackers.is_empty() {
                    extra.insert(
                        "bt-tracker".into(),
                        serde_json::json!(manual_trackers.join(",")),
                    );
                }
                let mut tracker_service: Option<Arc<TaskTrackerService>> = None;
                let mut gid = if is_torrent {
                    let metadata = match load_motrix_torrent_metadata(&t, &settings, &headers).await {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            *t.error.lock().unwrap() = format!("Motrix 种子获取失败：{error}");
                            t.status.store(4, Ordering::Relaxed);
                            eng.save(&t);
                            return;
                        }
                    };
                    let parsed = match engines::gopeed::bt::parse_torrent(&metadata) {
                        Ok(meta) => meta,
                        Err(error) => {
                            *t.error.lock().unwrap() = format!("Motrix 种子解析失败：{error}");
                            t.status.store(4, Ordering::Relaxed);
                            eng.save(&t);
                            return;
                        }
                    };
                    if !parsed.name.trim().is_empty() {
                        t.set_output_name(parsed.name.clone());
                    }
                    t.total.store(parsed.total_length, Ordering::Relaxed);
                    let reserved = motrix_reserve_gid();
                    if let Ok(mut slot) = t.engine_task_id.lock() {
                        *slot = Some(reserved.clone());
                    }
                    let service = Arc::new(TaskTrackerService::with_host_selection(
                        eng.clone(),
                        adapter.clone(),
                    ));
                    let policy_service = service.clone();
                    adapter.configure_bt_tracker_policy(Arc::new(move |input| {
                        policy_service.prepare_creation_sync(input)
                    }));
                    tracker_service = Some(service.clone());
                    let params = AddTorrentParams {
                        legacy_checkpoint_activation: None,
                        durable_metadata: None,
                        metadata,
                        save_dir: t.dir.clone(),
                        gid: Some(reserved.clone()),
                        selected_files: Vec::new(),
                        output_file_paths: Vec::new(),
                        output_root: None,
                        seed_time: Some(settings.seed_time as i64 * 60),
                        seed_ratio: Some(settings.seed_ratio),
                        bt_seed_unverified: false,
                        pause: false,
                        check_integrity: false,
                        preserve_existing_files: false,
                        is_private: parsed.private,
                        prioritize_preview_pieces: false,
                        dl_limit: None,
                        ul_limit: None,
                        extra_engine_options: extra,
                    };
                    match adapter.add_torrent(params).await {
                        Ok(gid) => gid,
                        Err(e) => {
                            *t.error.lock().unwrap() = format!("Motrix addTorrent failed: {e}");
                            t.status.store(4, Ordering::Relaxed);
                            eng.save(&t);
                            return;
                        }
                    }
                } else {
                    let reserved_gid = if is_magnet {
                        let reserved = motrix_reserve_gid();
                        if let Ok(mut slot) = t.engine_task_id.lock() {
                            *slot = Some(reserved.clone());
                        }
                        let service = Arc::new(TaskTrackerService::with_host_selection(
                            eng.clone(),
                            adapter.clone(),
                        ));
                        let policy_service = service.clone();
                        adapter.configure_bt_tracker_policy(Arc::new(move |input| {
                            policy_service.prepare_creation_sync(input)
                        }));
                        tracker_service = Some(service);
                        Some(reserved)
                    } else {
                        None
                    };
                    let filename = if t.name.trim().is_empty() {
                        None
                    } else {
                        Some(t.name.clone())
                    };
                    let retain_request_context = adapter
                        .supports_direct_task_retry()
                        .await
                        .unwrap_or(false);
                    let params = CreateDownloadParams {
                        retain_request_context,
                        legacy_checkpoint_activation: None,
                        uris: vec![t.url.clone()],
                        save_dir: t.dir.clone(),
                        gid: reserved_gid,
                        filename,
                        headers,
                        cookies: None,
                        user_agent: Some(settings.user_agent.clone()),
                        direct_resource_metadata_profile: None,
                        connections: Some(t.conns.max(1) as u32),
                        proxy: None,
                        no_proxy: None,
                        extra_engine_options: extra,
                        priority: None,
                        category: Some(t.category.clone()).filter(|c| !c.is_empty()),
                        dl_limit: None,
                        ul_limit: None,
                        pause: false,
                        resume_policy: ResumePolicy::None,
                        performance_profile: Some(settings.performance_profile.clone()),
                        total_size_bytes: if t.total.load(Ordering::Relaxed) > 0 {
                            Some(t.total.load(Ordering::Relaxed))
                        } else {
                            None
                        },
                        protocol: None,
                        is_multi_file: None,
                        file_allocation: Some(settings.file_allocation.clone()),
                        split: Some(settings.split),
                        min_split_size: Some(settings.min_split_size),
                    };
                    match adapter.create_download(params).await {
                        Ok(gid) => gid,
                        Err(e) => {
                            *t.error.lock().unwrap() = format!("Motrix addUri failed: {e}");
                            t.status.store(4, Ordering::Relaxed);
                            eng.save(&t);
                            return;
                        }
                    }
                };
                if let Ok(mut slot) = t.engine_task_id.lock() {
                    *slot = Some(gid.clone());
                }
                if let Some(service) = tracker_service.as_ref() {
                    let _ = service.recover_task(&t.id.to_string()).await;
                }
                let mut metadata_confirmed = false;
                let mut last_confirm_attempt: Option<tokio::time::Instant> = None;
                // 磁力元数据生命周期：解析阶段超时清理、followedBy → 真实 BT GID 接力。
                let mut metadata_started = tokio::time::Instant::now();
                let mut metadata_resolved = !is_magnet;
                loop {
                    if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
                        let _ = adapter.force_remove_task(&gid).await;
                        t.speed.store(0, Ordering::Relaxed);
                        t.status.store(
                            if t.stop.load(Ordering::Relaxed) { 5 } else { 2 },
                            Ordering::Relaxed,
                        );
                        break;
                    }
                    match adapter.get_raw_task_status(&gid).await {
                        Ok(Some(raw)) => {
                            // aria2 磁力元数据完成时在 followedBy 给出真实 BT GID：
                            // 先把任务原地接力到新 GID，再继续轮询真实下载状态。
                            if is_magnet {
                                if let Some(next_gid) = engines::motrix::magnet_follow_reconciler::get_followed_bt_gid_from_raw(&raw) {
                                    if next_gid != gid {
                                        let _ = adapter.remove_download_result(&gid).await;
                                        if let Ok(mut slot) = t.engine_task_id.lock() {
                                            *slot = Some(next_gid.clone());
                                        }
                                        gid = next_gid;
                                        metadata_confirmed = false;
                                        last_confirm_attempt = None;
                                        metadata_resolved = true;
                                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                        continue;
                                    }
                                }
                            }
                            let task = translate_raw_to_task(&Aria2TaskStatus::raw(raw));
                            if is_magnet && task.bt.is_some() {
                                metadata_resolved = true;
                            }
                            if is_magnet
                                && !metadata_resolved
                                && metadata_started.elapsed()
                                    >= std::time::Duration::from_millis(
                                        settings.magnet_resolve_timeout as u64 * 1000,
                                    )
                            {
                                let cleanup_ok = adapter.force_remove_task(&gid).await.is_ok()
                                    && adapter.remove_download_result(&gid).await.is_ok();
                                t.speed.store(0, Ordering::Relaxed);
                                *t.error.lock().unwrap() = if cleanup_ok {
                                    format!(
                                        "Motrix 磁力元数据解析超时（{}s），已清理元数据任务",
                                        settings.magnet_resolve_timeout
                                    )
                                } else {
                                    format!(
                                        "Motrix 磁力元数据解析超时（{}s），aria2 清理暂未确认（quarantined {}）",
                                        settings.magnet_resolve_timeout, gid
                                    )
                                };
                                t.status.store(4, Ordering::Relaxed);
                                eng.save(&t);
                                break;
                            }
                            t.total.store(task.total_bytes, Ordering::Relaxed);
                            t.done.store(task.downloaded_bytes, Ordering::Relaxed);
                            t.speed.store(task.download_speed, Ordering::Relaxed);
                            if !task.filename.is_empty() && t.resolved_name.lock().map(|n| n.is_none()).unwrap_or(false) {
                                t.set_output_name(task.filename.clone());
                            }
                            if is_magnet && !metadata_confirmed {
                                if let (Some(service), Some(bt)) =
                                    (tracker_service.as_ref(), task.bt.as_ref())
                                {
                                    let metadata_ready = !matches!(
                                        &task.status,
                                        TaskStatus::FetchingMetadata
                                    );
                                    let due = last_confirm_attempt
                                        .map(|at| at.elapsed() >= std::time::Duration::from_secs(5))
                                        .unwrap_or(true);
                                    if metadata_ready && due {
                                        last_confirm_attempt = Some(tokio::time::Instant::now());
                                        let announce: Vec<String> = bt
                                            .announce_list
                                            .iter()
                                            .flatten()
                                            .cloned()
                                            .collect();
                                        if service
                                            .confirm_magnet_metadata(
                                                &t.id.to_string(),
                                                &gid,
                                                bt.is_private,
                                                &announce,
                                            )
                                            .await
                                            .is_ok()
                                        {
                                            metadata_confirmed = true;
                                        }
                                    }
                                }
                            }
                            match task.status {
                                TaskStatus::Completed => {
                                    t.speed.store(0, Ordering::Relaxed);
                                    t.status.store(3, Ordering::Relaxed);
                                    break;
                                }
                                TaskStatus::Error => {
                                    if is_magnet && !metadata_resolved {
                                        let _ = adapter.force_remove_task(&gid).await;
                                        let _ = adapter.remove_download_result(&gid).await;
                                    }
                                    t.speed.store(0, Ordering::Relaxed);
                                    *t.error.lock().unwrap() = task
                                        .error_message
                                        .clone()
                                        .unwrap_or_else(|| "aria2 download failed".into());
                                    t.status.store(4, Ordering::Relaxed);
                                    break;
                                }
                                TaskStatus::Paused => {
                                    // 任务 tracker 写入期间会短暂暂停引擎任务；用户请求暂停由循环顶部
                                    // 的 stop/pause 分支处理，这里不能把瞬时暂停当作用户暂停而退出线程。
                                    if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
                                        t.speed.store(0, Ordering::Relaxed);
                                        t.status.store(2, Ordering::Relaxed);
                                        break;
                                    }
                                    t.status.store(1, Ordering::Relaxed);
                                }
                                TaskStatus::Removed => {
                                    t.speed.store(0, Ordering::Relaxed);
                                    t.status.store(5, Ordering::Relaxed);
                                    break;
                                }
                                TaskStatus::Downloading
                                | TaskStatus::FetchingMetadata
                                | TaskStatus::MetadataReady
                                | TaskStatus::Finalizing
                                | TaskStatus::Seeding
                                | TaskStatus::Queued => {
                                    t.status.store(1, Ordering::Relaxed);
                                }
                            }
                            eng.save(&t);
                        }
                        Ok(None) => {
                            *t.error.lock().unwrap() = "aria2 task not found".into();
                            t.status.store(4, Ordering::Relaxed);
                            break;
                        }
                        Err(e) => {
                            *t.error.lock().unwrap() = format!("Motrix RPC error: {e}");
                            t.status.store(4, Ordering::Relaxed);
                            break;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                eng.save(&t);
            });
        });
}

fn run_xdm_task(eng: Arc<Engine>, t: Arc<Task>) {
    use engines::xdm::downloader::HttpDownloaderTask;
    use engines::xdm::host::{
        CommitResult, DownloadHost, DownloadType, FinalInfo, HttpDownloadTaskInfo, InitInfo,
        PauseEvent, ProgressInfo,
    };
    use engines::xdm::retry::DownloadError;
    use engines::xdm::speed::CoreConfig;
    use engines::xdm::ReqwestXdmClient;

    /// 把上游 `DownloadHost` 接到 QW 的任务状态与引擎存储。
    struct XdmTaskHost {
        eng: Arc<Engine>,
        t: Arc<Task>,
        limit_kbps: u64,
    }

    impl XdmTaskHost {
        /// 上游 `DownloadManager.publishInFolder`：在目标目录内改成最终名，冲突时按 `uniqueFileName` 避让。
        fn publish_file(
            &self,
            part: &std::path::Path,
            download_type: DownloadType,
            container: Option<&str>,
        ) -> CommitResult {
            // 上游在改名/移动/删除下载文件前先结束预览：切断尚未发完的回复，旧链接不再读到被移走的文件。
            engines::xdm::previews::close_preview(self.t.id);
            let base = self.t.output_name();
            let candidate = match download_type {
                DownloadType::Hls | DownloadType::Dash => container
                    .map(|value| engines::xdm::MuxContainer::with_extension(&base, value))
                    .unwrap_or(base),
                _ => base,
            };
            let folder = std::path::PathBuf::from(&self.t.dir);
            if std::fs::create_dir_all(&folder).is_err() {
                return CommitResult::Failed(DownloadError::OutputWriteError);
            }
            let final_name = xdm_unique_name(&candidate, &|name| folder.join(name).exists());
            let target = folder.join(&final_name);
            match xdm_move_tree(part, &target) {
                Ok(()) => {
                    self.t.set_output_name(final_name.clone());
                    self.eng.save(&self.t);
                    CommitResult::Success {
                        file_name: final_name,
                        output_dir: self.t.dir.clone(),
                    }
                }
                Err(_) => CommitResult::Failed(DownloadError::OutputWriteError),
            }
        }
    }

    impl DownloadHost for XdmTaskHost {
        fn app_dir(&self) -> &str {
            &self.eng.dir
        }
        fn apply_speed_limit(&self) -> bool {
            self.limit_kbps > 0
        }
        fn speed_limit(&self) -> i64 {
            self.limit_kbps as i64
        }
        fn on_download_activated(&self, _id: i64) {
            self.t.status.store(1, Ordering::Relaxed);
        }
        fn on_download_init(&self, data: &InitInfo, _t: DownloadType) {
            if let Some(size) = data.file_size {
                if size > 0 {
                    self.t.total.store(size as u64, Ordering::Relaxed);
                }
            }
        }
        fn on_download_progress(&self, event: &ProgressInfo) {
            if event.downloaded > 0 {
                self.t
                    .done
                    .store(event.downloaded as u64, Ordering::Relaxed);
            }
            if let Some(total) = event.total_size {
                if total > 0 {
                    self.t.total.store(total as u64, Ordering::Relaxed);
                }
            }
            self.t
                .speed
                .store(event.speed.max(0.0) as u64, Ordering::Relaxed);
        }
        fn on_download_success(&self, event: &FinalInfo) {
            if !event.final_file_name.is_empty() {
                self.t.set_output_name(event.final_file_name.clone());
            }
            self.t
                .total
                .store(event.file_size.max(0) as u64, Ordering::Relaxed);
            self.t
                .done
                .store(event.file_size.max(0) as u64, Ordering::Relaxed);
            self.t.speed.store(0, Ordering::Relaxed);
            self.t.status.store(3, Ordering::Relaxed);
        }
        fn on_download_failed(&self, _id: i64, error: DownloadError) {
            self.t.status.store(4, Ordering::Relaxed);
            *self.t.error.lock().unwrap() = format!("{error}");
            self.t.speed.store(0, Ordering::Relaxed);
        }
        fn on_download_paused(&self, _id: i64, _event: PauseEvent) {
            self.t.speed.store(0, Ordering::Relaxed);
            self.t.status.store(2, Ordering::Relaxed);
        }
        fn prepare_for_writing(&self, folder: &std::path::Path) -> bool {
            if std::fs::create_dir_all(folder).is_err() {
                return false;
            }
            let probe = folder.join(".qwget-xdm-probe");
            match std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&probe)
            {
                Ok(_) => {
                    let _ = std::fs::remove_file(probe);
                    true
                }
                Err(_) => false,
            }
        }
        fn fills_gaps(&self, folder: &std::path::Path) -> bool {
            engines::xdm::host::fills_gaps_for(folder)
        }
        fn commit_output_file(
            &self,
            _id: i64,
            part: &std::path::Path,
            download_type: DownloadType,
        ) -> CommitResult {
            self.publish_file(part, download_type, None)
        }

        fn commit_output_file_with_container(
            &self,
            _id: i64,
            part: &std::path::Path,
            download_type: DownloadType,
            container: Option<&str>,
        ) -> CommitResult {
            self.publish_file(part, download_type, container)
        }

        fn commit_output_folder(
            &self,
            _id: i64,
            folder: &std::path::Path,
            entry: &str,
            _download_type: DownloadType,
        ) -> CommitResult {
            engines::xdm::previews::close_preview(self.t.id);
            let target_dir = std::path::PathBuf::from(&self.t.dir);
            let base = xdm_name_without_extension(&self.t.output_name());
            let base = if base.trim().is_empty() {
                "video".to_string()
            } else {
                base
            };
            let name = xdm_unique_name(&base, &|candidate| target_dir.join(candidate).exists());
            let destination = target_dir.join(&name);
            if let Err(err) = std::fs::create_dir_all(&target_dir) {
                let _ = err;
                return CommitResult::Failed(DownloadError::OutputWriteError);
            }
            let playlist = format!("{name}.m3u8");
            let result = (|| -> std::io::Result<()> {
                xdm_move_tree(folder, &destination)?;
                let entry_path = destination.join(entry);
                if entry_path != destination.join(&playlist) {
                    std::fs::rename(entry_path, destination.join(&playlist))?;
                }
                Ok(())
            })();
            match result {
                Ok(()) => {
                    let relative = format!("{name}/{playlist}");
                    self.t.set_output_name(relative.clone());
                    self.eng.save(&self.t);
                    CommitResult::Success {
                        file_name: relative,
                        output_dir: self.t.dir.clone(),
                    }
                }
                Err(err) => CommitResult::Failed(if xdm_is_out_of_space(&err.to_string()) {
                    DownloadError::DiskSpaceError
                } else {
                    DownloadError::OutputWriteError
                }),
            }
        }

        fn commit_sidecar(
            &self,
            _id: i64,
            file: &std::path::Path,
            output_dir: &str,
            main_file_name: &str,
            suffix: &str,
        ) -> Option<String> {
            let dir = std::path::PathBuf::from(output_dir);
            let ext = xdm_name_extension(&file.to_string_lossy());
            let stem = xdm_name_without_extension(main_file_name);
            let candidate = format!("{stem}.{suffix}{ext}");
            let name = xdm_unique_name(&candidate, &|item| dir.join(item).exists());
            xdm_move_tree(file, &dir.join(&name)).ok()?;
            Some(name)
        }

        fn output_file(
            &self,
            id: i64,
            download_type: DownloadType,
            ext: &str,
        ) -> Option<std::path::PathBuf> {
            match download_type {
                DownloadType::Hls | DownloadType::Dash => {
                    Some(std::path::PathBuf::from(&self.t.dir).join(format!(
                        "{}{}",
                        xdm_part_file_name(id),
                        ext
                    )))
                }
                _ => None,
            }
        }

        fn on_assemble_start(&self, _id: i64) {
            self.t.speed.store(0, Ordering::Relaxed);
        }

        fn on_assemble_progress(&self, _id: i64, _progress: i32) {
            self.t.speed.store(0, Ordering::Relaxed);
        }

        fn set_last_modified(&self, output_dir: &str, file_name: &str, millis: i64) -> bool {
            engines::xdm::host::set_file_mtime_millis(
                &std::path::Path::new(output_dir).join(file_name),
                millis,
            )
        }
    }

    let profile = engines::profile_for(&t.engine);
    let conns = t.conns.max(1) as i32;
    let limit = eng.limit_kbps.load(Ordering::Relaxed);
    // 任务选项 `xdm.getServerTime` 对应上游 `CoreConfig.getServerTime`（默认关）。
    let get_server_time = t
        .options
        .lock()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("xdm")
                .and_then(|xdm| xdm.get("getServerTime"))
                .and_then(|flag| flag.as_bool())
        })
        .unwrap_or(false);
    let config = CoreConfig {
        speed_limiter_enabled: limit > 0,
        speed_limit: limit as i64,
        max_segments: conns,
        get_server_time,
    };
    let host = Arc::new(XdmTaskHost {
        eng: eng.clone(),
        t: t.clone(),
        limit_kbps: limit,
    });
    let client = Arc::new(ReqwestXdmClient::new(profile.user_agent));
    let config_dir = PathBuf::from(&t.dir).join(".qwget-xdm");
    let request_options = task_request_options(&t);
    let xdm_options = t
        .options
        .lock()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.get("xdm").cloned())
        .unwrap_or(Value::Null);

    // 批量下载：`xdm.batch = { items, cookies?, maxPiece?, tempDir?, origin? }`，逐行对应的
    // `BatchDownloaderTask` 在 `<dir>/<name>/` 内并发出每个条目并把分片改名发布。
    if let Some(batch_value) = xdm_options.get("batch").filter(|value| value.is_object()) {
        let mut items: Vec<engines::xdm::BatchItem> = Vec::new();
        let mut parse_error: Option<String> = None;
        match batch_value.get("items").and_then(Value::as_array) {
            None => parse_error = Some("batch.items 必须是数组".to_string()),
            Some(array) => {
                for (index, item) in array.iter().enumerate() {
                    let Some(url) = item
                        .get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        parse_error = Some(format!("batch.items[{index}].url 缺失"));
                        break;
                    };
                    let file_name = item
                        .get("fileName")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| engines::xdm::get_file_name_auto(url, None, None));
                    let cookie_group = item
                        .get("cookieGroup")
                        .and_then(Value::as_i64)
                        .unwrap_or(-1);
                    if !(-1..=i32::MAX as i64).contains(&cookie_group) {
                        parse_error = Some(format!("batch.items[{index}].cookieGroup 非法"));
                        break;
                    }
                    items.push(engines::xdm::BatchItem {
                        url: url.to_string(),
                        file_name,
                        cookie_group: cookie_group as i32,
                        known_size: item.get("knownSize").and_then(Value::as_i64),
                        name_from_page: item
                            .get("nameFromPage")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        audio_url: item
                            .get("audioUrl")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string),
                    });
                }
            }
        }
        if let Some(error) = parse_error {
            fail_task(&eng, &t, format!("XDM batch: {error}"));
            return;
        }
        let mut cookies: Vec<String> = batch_value
            .get("cookies")
            .and_then(Value::as_array)
            .map(|array| {
                array
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if cookies.is_empty() {
            if let Some(cookie) = request_options.cookie.clone() {
                cookies.push(cookie);
            }
        }
        let max_piece = batch_value
            .get("maxPiece")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let temp_dir = batch_value
            .get("tempDir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| config_dir.to_string_lossy().into_owned());
        let info = engines::xdm::BatchDownloadTaskInfo {
            id: t.id,
            name: t.name.clone(),
            folder: t.dir.clone(),
            headers: request_options.headers.clone(),
            origin: batch_value
                .get("origin")
                .and_then(Value::as_str)
                .map(str::to_string),
            max_piece,
            cookies,
            items,
            temp_dir: Some(temp_dir),
        };
        let work_dir_str = config_dir
            .join(t.id.to_string())
            .to_string_lossy()
            .into_owned();
        let ffmpeg_path = xdm_stream_ffmpeg_path(&xdm_options);
        let muxer_factory: engines::xdm::MuxerFactory = Arc::new(move || {
            let work_dir = work_dir_str.clone();
            if let Some(path) = ffmpeg_path.clone() {
                Arc::new(engines::xdm::FFmpegMuxer::new(&work_dir).with_ffmpeg_path(path))
                    as Arc<dyn engines::xdm::Muxer>
            } else {
                Arc::new(engines::xdm::TransmuxingMuxer::new(&work_dir, None))
                    as Arc<dyn engines::xdm::Muxer>
            }
        });
        let batch_host: Arc<dyn DownloadHost> = host.clone();
        let batch_client: Arc<dyn engines::xdm::XdmHttpClient> = client.clone();
        let batch_task = Arc::new(engines::xdm::BatchDownloaderTask::new(
            info,
            batch_client,
            batch_host,
            config_dir.to_string_lossy().into_owned(),
            engines::xdm::BatchTaskConfig {
                max_segments: conns,
                max_retries: 5,
                speed: config,
            },
            Some(muxer_factory),
        ));
        t.status.store(1, Ordering::Relaxed);
        batch_task.start();
        loop {
            if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
                batch_task.stop();
                for _ in 0..250 {
                    if t.status.load(Ordering::Relaxed) != 1 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                break;
            }
            if t.status.load(Ordering::Relaxed) >= 3 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if t.stop.load(Ordering::Relaxed) {
            t.status.store(5, Ordering::Relaxed);
            t.speed.store(0, Ordering::Relaxed);
            batch_task.delete_temp();
        }
        eng.save(&t);
        return;
    }

    let stream_kind = engines::xdm::detect_stream_type(&t.url);
    if stream_kind != engines::xdm::StreamKind::Http {
        use engines::xdm::dash_task::DashTaskSpec;
        use engines::xdm::hls_task::HlsTaskSpec;
        use engines::xdm::{
            make_dash_context, make_hls_context, select_dash, select_hls, Muxer, RetryTimings,
            StreamingDownloaderTask, TransmuxingMuxer,
        };
        let work_dir = config_dir.join(t.id.to_string());
        let work_dir_str = work_dir.to_string_lossy().into_owned();
        if t.stop.load(Ordering::Relaxed) {
            t.status.store(5, Ordering::Relaxed);
            t.speed.store(0, Ordering::Relaxed);
            eng.save(&t);
            return;
        }
        let streaming: Result<Arc<StreamingDownloaderTask>, String> = match stream_kind {
            engines::xdm::StreamKind::Hls => match xdm_options
                .get("hlsUrl")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(|url| engines::xdm::HlsSelection {
                    url: url.to_string(),
                    audio_url: xdm_options
                        .get("audioUrl")
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .map(str::to_string),
                    audio_only: xdm_options
                        .get("audioOnly")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    independent: xdm_options
                        .get("independent")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                })
                .map(Ok)
                .unwrap_or_else(|| {
                    select_hls(
                        client.as_ref(),
                        &t.url,
                        request_options.headers.as_ref(),
                        request_options.cookie.as_deref(),
                        &t.stop,
                    )
                }) {
                Ok(selection) => {
                    let spec = HlsTaskSpec {
                        id: t.id,
                        temp_dir: work_dir_str.clone(),
                        url: selection.url,
                        audio_url: selection.audio_url,
                        audio_only: selection.audio_only,
                        independent: selection.independent,
                        headers: request_options.headers.clone(),
                        cookie: request_options.cookie.clone(),
                        subtitle_playlist_url: None,
                    };
                    let context = make_hls_context(&spec, &work_dir_str);
                    let muxer: Box<dyn Muxer> = match xdm_stream_ffmpeg_path(&xdm_options) {
                        Some(path) => Box::new(
                            engines::xdm::FFmpegMuxer::new(&work_dir_str).with_ffmpeg_path(path),
                        ),
                        None => Box::new(TransmuxingMuxer::new(&work_dir_str, None)),
                    };
                    Ok(StreamingDownloaderTask::new_hls(
                        context,
                        work_dir_str.clone(),
                        client.clone(),
                        muxer,
                        host.clone(),
                        config,
                        5,
                        RetryTimings::default(),
                        0,
                        None,
                        false,
                        None,
                    ))
                }
                Err(message) => Err(message),
            },
            engines::xdm::StreamKind::Dash => match {
                let preference = engines::xdm::DashPreference {
                    video_height: xdm_options
                        .get("dashVideoHeight")
                        .and_then(Value::as_i64)
                        .map(|value| value as i32),
                    video_bandwidth: xdm_options
                        .get("dashVideoBandwidth")
                        .and_then(Value::as_i64),
                    audio_bandwidth: xdm_options
                        .get("dashAudioBandwidth")
                        .and_then(Value::as_i64),
                };
                if preference.video_height.is_none()
                    && preference.video_bandwidth.is_none()
                    && preference.audio_bandwidth.is_none()
                {
                    select_dash(
                        client.as_ref(),
                        &t.url,
                        request_options.headers.as_ref(),
                        request_options.cookie.as_deref(),
                        &t.stop,
                    )
                } else {
                    engines::xdm::select_dash_with(
                        client.as_ref(),
                        &t.url,
                        request_options.headers.as_ref(),
                        request_options.cookie.as_deref(),
                        &t.stop,
                        Some(&preference),
                    )
                }
            } {
                Ok(selection) => {
                    let audio_mime = selection
                        .audio
                        .as_ref()
                        .map(|rep| rep.mime_type.clone())
                        .unwrap_or_default();
                    let video_mime = selection
                        .video
                        .as_ref()
                        .map(|rep| rep.mime_type.clone())
                        .unwrap_or_default();
                    let spec = DashTaskSpec {
                        id: t.id,
                        temp_dir: work_dir_str.clone(),
                        url: t.url.clone(),
                        audio_mime,
                        video_mime,
                        headers: request_options.headers.clone(),
                        cookie: request_options.cookie.clone(),
                        audio_segments: selection
                            .audio
                            .as_ref()
                            .map(|rep| rep.segments.clone())
                            .unwrap_or_default(),
                        video_segments: selection
                            .video
                            .as_ref()
                            .map(|rep| rep.segments.clone())
                            .unwrap_or_default(),
                        subtitles: selection.subtitles,
                    };
                    let context = make_dash_context(&spec, &work_dir_str);
                    let muxer: Box<dyn Muxer> = match xdm_stream_ffmpeg_path(&xdm_options) {
                        Some(path) => Box::new(
                            engines::xdm::FFmpegMuxer::new(&work_dir_str).with_ffmpeg_path(path),
                        ),
                        None => Box::new(TransmuxingMuxer::new(&work_dir_str, None)),
                    };
                    Ok(StreamingDownloaderTask::new_dash(
                        context,
                        work_dir_str.clone(),
                        client.clone(),
                        muxer,
                        host.clone(),
                        config,
                        5,
                        RetryTimings::default(),
                        0,
                        None,
                    ))
                }
                Err(message) => Err(message),
            },
            engines::xdm::StreamKind::Http => unreachable!(),
        };
        match streaming {
            Ok(task) => {
                t.status.store(1, Ordering::Relaxed);
                task.start();
                monitor_xdm_stream_task(eng, t, task);
            }
            Err(message) => {
                if t.stop.load(Ordering::Relaxed) {
                    t.status.store(5, Ordering::Relaxed);
                    t.speed.store(0, Ordering::Relaxed);
                    eng.save(&t);
                } else {
                    fail_task(&eng, &t, format!("XDM: {message}"));
                }
            }
        }
        return;
    }
    let info = xdm_task_info_from_task(&t, conns);
    let downloader = HttpDownloaderTask::new(
        &info,
        host,
        client,
        config_dir.to_string_lossy().into_owned(),
        config,
    );
    t.status.store(1, Ordering::Relaxed);
    downloader.start();
    {
        let preview_downloader = downloader.clone();
        engines::xdm::previews::register_preview_source(t.id, move || preview_downloader.preview());
    }

    let done = Arc::new(AtomicBool::new(false));
    let monitor_dl = downloader.clone();
    let monitor_task = t.clone();
    let monitor_done = done.clone();
    let monitor = thread::spawn(move || {
        loop {
            if monitor_done.load(Ordering::Relaxed) {
                return;
            }
            if monitor_task.stop.load(Ordering::Relaxed)
                || monitor_task.pause.load(Ordering::Relaxed)
            {
                // 暂停与停止都由 `stop()` 保存状态并关闭分片文件；宿主会报暂停。
                monitor_dl.stop();
                monitor_done.store(true, Ordering::Relaxed);
                return;
            }
            if monitor_dl.context.completed.load(Ordering::Relaxed)
                || monitor_task.status.load(Ordering::Relaxed) >= 4
            {
                monitor_done.store(true, Ordering::Relaxed);
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    });
    let _ = monitor.join();

    if t.stop.load(Ordering::Relaxed) {
        t.status.store(5, Ordering::Relaxed);
        t.speed.store(0, Ordering::Relaxed);
        downloader.delete_temp();
    }
    // 暂停保留预览令牌（恢复后同一链接继续可用）；完成/失败/停止/取消结束预览。
    if t.status.load(Ordering::Relaxed) == 2 {
        engines::xdm::previews::unregister_preview_source(t.id);
    } else {
        engines::xdm::previews::close_preview(t.id);
    }
    eng.save(&t);
}

/// Risuko 执行层接入：调用 1:1 移植的 `run_http_download_multi` 跑完整 HTTP 任务。
/// 暂停/停止通过取消令牌打断（保留 `.part`/`.resume`/`.chunk-meta` 供恢复），
/// 进度、速度、总长由引擎内部原子量镜像回任务。

/// Risuko BT 任务入口：magnet 走 DHT/Tracker 元数据解析 + 会话下载，
/// `.torrent` URL/本地文件走种子解析 + 会话下载（1:1 移植自上游 `engine/torrent.rs`）。
fn run_bt_download_task(eng: Arc<Engine>, t: Arc<Task>) {
    use engines::risuko::mirror::CancelToken;
    use engines::risuko::p2p::{
        run_magnet_blocking, run_torrent_blocking, BtProgress, BtRunOptions,
    };

    let dir_path = std::path::PathBuf::from(&t.dir);
    if let Err(e) = std::fs::create_dir_all(&dir_path) {
        fail_task(&eng, &t, format!("创建下载目录失败: {e}"));
        return;
    }
    let url = t.url.trim().to_string();
    let lower = url.to_ascii_lowercase();

    t.status.store(1, Ordering::Relaxed);
    let cancel = CancelToken::new();
    let done_flag = Arc::new(AtomicBool::new(false));
    let monitor_cancel = cancel.clone();
    let monitor_t = t.clone();
    let monitor_done = done_flag.clone();
    let monitor = thread::spawn(move || loop {
        if monitor_done.load(Ordering::Relaxed) {
            return;
        }
        if monitor_t.stop.load(Ordering::Relaxed) || monitor_t.pause.load(Ordering::Relaxed) {
            monitor_cancel.cancel();
            return;
        }
        thread::sleep(Duration::from_millis(50));
    });

    let mut last_time = Instant::now();
    let mut last_bytes = 0u64;
    let progress_t = t.clone();
    let finish_eng = eng.clone();
    let mut marked_done = false;
    let mut on_progress = move |p: &BtProgress| {
        progress_t.total.store(p.total_bytes, Ordering::Relaxed);
        progress_t.done.store(p.progress_bytes, Ordering::Relaxed);
        let elapsed = last_time.elapsed().as_secs_f64();
        if elapsed >= 0.2 {
            let delta = p.progress_bytes.saturating_sub(last_bytes);
            progress_t
                .speed
                .store((delta as f64 / elapsed) as u64, Ordering::Relaxed);
            last_time = Instant::now();
            last_bytes = p.progress_bytes;
        }
        // 上游 Gopeed 在下载完成时立即标记任务完成，后续做种在后台继续；
        // 这里在首次观察到 finished 时落库完成状态，做种线程继续由会话驱动。
        if p.finished && !marked_done {
            marked_done = true;
            progress_t
                .total
                .store(p.total_bytes.max(p.progress_bytes), Ordering::Relaxed);
            progress_t.done.store(p.progress_bytes, Ordering::Relaxed);
            progress_t.status.store(3, Ordering::Relaxed);
            finish_eng.save(&progress_t);
        }
    };

    let mut opts = BtRunOptions {
        output_dir: dir_path,
        create_subfolder: true,
        ..Default::default()
    };
    let options_text = t.options.lock().map(|v| v.clone()).unwrap_or_default();
    let options_value: serde_json::Value =
        serde_json::from_str(&options_text).unwrap_or(serde_json::Value::Null);
    let options_map = options_value.as_object();
    // Gopeed 默认做种策略与上游 `bt/config.go` 一致（seedKeep=false、1.0、120 分钟），
    // 同时读取 `gopeed-bt.json` 中缓存的订阅 Tracker 状态。
    if t.engine == "gopeed" {
        use engines::gopeed::bt_trackers::{
            effective_trackers, load_config, save_config, update_trackers_blocking,
        };
        let root = std::env::var_os("QW_CONFIG_DIR")
            .map(std::path::PathBuf::from)
            .or_else(dirs::config_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let state_path = root.join("QWDownloadManager").join("gopeed-bt.json");
        let mut config = load_config(&state_path);
        if let Some(map) = options_map {
            if let Some(list) = map.get("trackerSubscribeUrls").and_then(|v| v.as_array()) {
                let urls: Vec<String> = list
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if !urls.is_empty() {
                    config.tracker_subscribe_urls = urls;
                }
            }
            if let Some(flag) = map.get("autoUpdateTrackers").and_then(|v| v.as_bool()) {
                config.auto_update_trackers = flag;
            }
            if let Some(list) = map.get("customTrackers").and_then(|v| v.as_array()) {
                let custom: Vec<String> = list
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                config.custom_trackers.extend(custom);
            }
        }
        let explicit = options_map
            .map(|m| {
                m.contains_key("trackerSubscribeUrls")
                    || m.contains_key("customTrackers")
                    || m.get("autoUpdateTrackers")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
            })
            .unwrap_or(false)
            || std::env::var("QW_ENABLE_BT_TRACKER_UPDATE").ok().as_deref() == Some("1");
        if explicit && !config.tracker_subscribe_urls.is_empty() {
            if let Err(error) = update_trackers_blocking(&mut config, false) {
                eprintln!("gopeed tracker update failed: {error}");
            }
            let _ = save_config(&state_path, &config);
        }
        opts.seed_keep = config.seed_keep;
        opts.seed_ratio = config.seed_ratio;
        opts.seed_time_secs = config.seed_time.max(0) as u64;
        opts.disable_dht = config.disable_dht;
        if config.listen_port > 0 && config.listen_port <= u16::MAX as i32 {
            opts.listen_port = Some(config.listen_port as u16);
        }
        opts.trackers.extend(effective_trackers(&config));
    }
    if let Some(map) = options_map {
        if let Some(list) = map.get("onlyFiles").or_else(|| map.get("selectFiles")) {
            if let Some(arr) = list.as_array() {
                let files: Vec<usize> = arr
                    .iter()
                    .filter_map(|v| v.as_u64().map(|n| n as usize))
                    .collect();
                if !files.is_empty() {
                    opts.only_files = Some(files);
                }
            }
        }
        let trackers_raw = map
            .get("bt-tracker")
            .and_then(|v| v.as_str())
            .or_else(|| map.get("trackers").and_then(|v| v.as_str()))
            .unwrap_or("");
        if !trackers_raw.trim().is_empty() {
            opts.trackers.extend(
                trackers_raw
                    .split([',', '\n'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            );
        }
        if let Some(port) = map.get("bt-listen-port").and_then(|v| v.as_u64()) {
            opts.listen_port = Some(port as u16);
        }
        if let Some(n) = map.get("bt-max-connections").and_then(|v| v.as_u64()) {
            opts.max_connections = Some(n as usize);
        }
        if let Some(n) = map.get("bt-max-peers-per-torrent").and_then(|v| v.as_u64()) {
            opts.max_peers_per_torrent = Some(n as usize);
        }
        if let Some(flag) = map.get("disableDht").or_else(|| map.get("bt-disable-dht")) {
            if let Some(flag) = flag.as_bool() {
                opts.disable_dht = flag;
            }
        }
        if let Some(flag) = map.get("createSubfolder").and_then(|v| v.as_bool()) {
            opts.create_subfolder = flag;
        }
        if let Some(flag) = map.get("seedKeep").and_then(|v| v.as_bool()) {
            opts.seed_keep = flag;
        }
        if let Some(ratio) = map.get("seedRatio").and_then(|v| v.as_f64()) {
            if ratio >= 0.0 {
                opts.seed_ratio = ratio;
            }
        }
        if let Some(secs) = map.get("seedTime").and_then(|v| v.as_u64()) {
            opts.seed_time_secs = secs;
        }
    }
    if !opts.trackers.is_empty() {
        opts.trackers = engines::gopeed::bt::unique_trackers(&[opts.trackers.as_slice()]);
    }
    let result = if lower.starts_with("magnet:") {
        run_magnet_blocking(&url, opts, 300, cancel, on_progress)
    } else {
        let bytes: Result<Vec<u8>, String> = if lower.starts_with("file://") {
            std::fs::read(&url["file://".len()..]).map_err(|e| e.to_string())
        } else if lower.starts_with("http://") || lower.starts_with("https://") {
            reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(60))
                .user_agent(engines::profile_for(&t.engine).user_agent)
                .build()
                .and_then(|client| client.get(&url).send())
                .and_then(|resp| resp.error_for_status())
                .and_then(|resp| resp.bytes())
                .map(|b| b.to_vec())
                .map_err(|e| e.to_string())
        } else {
            std::fs::read(&url).map_err(|e| e.to_string())
        };
        match bytes {
            Ok(bytes) => {
                // 上游 Gopeed BT `ValidatePath` / `Start`：在创建任何种子内
                // 目录或文件前，按目标卷的文件名长度限制校验全部（或与已选
                // 文件共享 piece 边界）的路径；超长路径直接失败且不写入磁盘。
                let validation = if t.engine == "gopeed" || t.engine == "builtin" {
                    engines::gopeed::bt::parse_torrent(&bytes).and_then(|meta| {
                        engines::gopeed::bt_path_limit::validate_torrent_paths(
                            &meta,
                            &opts.output_dir,
                            opts.only_files.as_deref().unwrap_or(&[]),
                        )
                    })
                } else {
                    Ok(())
                };
                match validation {
                    Ok(()) => run_torrent_blocking(bytes, opts, cancel, on_progress),
                    Err(e) => Err(format!("BT 下载路径校验失败: {e}")),
                }
            }
            Err(e) => Err(format!("读取种子失败: {e}")),
        }
    };

    done_flag.store(true, Ordering::Relaxed);
    let _ = monitor.join();
    t.speed.store(0, Ordering::Relaxed);
    match result {
        Ok(run) => {
            t.total.store(
                run.stats.total_bytes.max(run.stats.progress_bytes),
                Ordering::Relaxed,
            );
            t.done.store(run.stats.progress_bytes, Ordering::Relaxed);
            if let Ok(mut name) = t.resolved_name.lock() {
                *name = Some(run.name);
            }
            t.status.store(3, Ordering::Relaxed);
            eng.save(&t);
        }
        Err(e) => {
            // 下载已完成进入做种阶段后停止/暂停只结束做种，任务保持完成态。
            if t.status.load(Ordering::Relaxed) == 3 {
                eng.save(&t);
            } else if t.stop.load(Ordering::Relaxed) {
                t.status.store(5, Ordering::Relaxed);
                eng.save(&t);
            } else if t.pause.load(Ordering::Relaxed) || e.to_ascii_lowercase().contains("cancel") {
                t.status.store(2, Ordering::Relaxed);
                eng.save(&t);
            } else {
                fail_task(&eng, &t, e);
            }
        }
    }
}

/// Risuko eD2k 任务入口（上游 `risuko-ed2k` 阻塞桥接）。
fn run_risuko_ed2k_task(eng: Arc<Engine>, t: Arc<Task>) {
    use engines::risuko::mirror::CancelToken;
    use engines::risuko::p2p::{run_ed2k_blocking_with_progress, Ed2kProgress, Ed2kRunOptions};

    let dir_path = std::path::PathBuf::from(&t.dir);
    if let Err(e) = std::fs::create_dir_all(&dir_path) {
        fail_task(&eng, &t, format!("创建下载目录失败: {e}"));
        return;
    }
    t.status.store(1, Ordering::Relaxed);
    let cancel = CancelToken::new();
    let done_flag = Arc::new(AtomicBool::new(false));
    let monitor_cancel = cancel.clone();
    let monitor_t = t.clone();
    let monitor_done = done_flag.clone();
    let monitor = thread::spawn(move || loop {
        if monitor_done.load(Ordering::Relaxed) {
            return;
        }
        if monitor_t.stop.load(Ordering::Relaxed) || monitor_t.pause.load(Ordering::Relaxed) {
            monitor_cancel.cancel();
            return;
        }
        thread::sleep(Duration::from_millis(50));
    });

    let progress = Arc::new(Ed2kProgress::default());
    let mirror_progress = progress.clone();
    let mirror_t = t.clone();
    let mirror_done = done_flag.clone();
    let mirror = thread::spawn(move || loop {
        mirror_t.total.store(
            mirror_progress.total.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        mirror_t.done.store(
            mirror_progress.completed.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        mirror_t.speed.store(
            mirror_progress.speed.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        if mirror_done.load(Ordering::Relaxed) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    });

    let mut servers = Vec::new();
    let mut client_port = 0u16;
    let mut auto_rename = true;
    let options_text = t.options.lock().map(|v| v.clone()).unwrap_or_default();
    if let Ok(serde_json::Value::Object(map)) =
        serde_json::from_str::<serde_json::Value>(&options_text)
    {
        if let Some(value) = map.get("ed2kServers") {
            if let Some(list) = value.as_array() {
                servers.extend(
                    list.iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty()),
                );
            } else if let Some(text) = value.as_str() {
                servers.extend(
                    text.split([';', ',', '\n'])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                );
            }
        }
        if let Some(port) = map.get("ed2kClientPort").and_then(|v| v.as_u64()) {
            if port <= u16::MAX as u64 {
                client_port = port as u16;
            }
        }
        if let Some(flag) = map.get("autoRename").and_then(|v| v.as_bool()) {
            auto_rename = flag;
        }
    }
    let opts = Ed2kRunOptions {
        output_dir: dir_path,
        auto_rename,
        servers,
        client_port,
        cancel: cancel.clone(),
        proxy: None,
    };
    let result = run_ed2k_blocking_with_progress(&t.url, opts, Some(progress));

    done_flag.store(true, Ordering::Relaxed);
    let _ = monitor.join();
    let _ = mirror.join();
    t.speed.store(0, Ordering::Relaxed);
    match result {
        Ok(path) => {
            if let Ok(mut name) = t.resolved_name.lock() {
                *name = path.file_name().map(|n| n.to_string_lossy().into_owned());
            }
            let done = t.total.load(Ordering::Relaxed);
            t.done.store(done, Ordering::Relaxed);
            t.status.store(3, Ordering::Relaxed);
            eng.save(&t);
        }
        Err(e) => {
            if t.stop.load(Ordering::Relaxed) {
                t.status.store(5, Ordering::Relaxed);
                eng.save(&t);
            } else if t.pause.load(Ordering::Relaxed) || e.to_ascii_lowercase().contains("cancel") {
                t.status.store(2, Ordering::Relaxed);
                eng.save(&t);
            } else {
                fail_task(&eng, &t, e);
            }
        }
    }
}

fn run_risuko_task(eng: Arc<Engine>, t: Arc<Task>) {
    use engines::risuko::http::run_http_download_multi;
    use engines::risuko::limits::RateLimiter;
    let lower_entry = t.url.trim().to_ascii_lowercase();
    if lower_entry.starts_with("magnet:") {
        run_bt_download_task(eng, t);
        return;
    }
    if lower_entry.starts_with("ed2k:") {
        run_risuko_ed2k_task(eng, t);
        return;
    }
    let path_entry = lower_entry.split(['?', '#']).next().unwrap_or(&lower_entry);
    if lower_entry.starts_with("http://")
        || lower_entry.starts_with("https://")
        || lower_entry.starts_with("file://")
    {
        if path_entry.ends_with(".torrent") {
            run_bt_download_task(eng, t);
            return;
        }
    }
    use engines::risuko::mirror::{CancelToken, Mutex as RisukoMutex};

    let profile = engines::profile_for(&t.engine);
    let conns = t.conns.max(1) as usize;
    let limit = eng.limit_kbps.load(Ordering::Relaxed);

    let mut options = serde_json::Map::new();
    options.insert("split".into(), serde_json::json!(conns));
    options.insert("max-connection-per-server".into(), serde_json::json!(conns));
    if !profile.user_agent.is_empty() {
        options.insert("user-agent".into(), serde_json::json!(profile.user_agent));
    }

    let uris = vec![t.url.clone()];
    let dir_path = std::path::PathBuf::from(&t.dir);
    if let Err(e) = std::fs::create_dir_all(&dir_path) {
        fail_task(&eng, &t, format!("创建下载目录失败: {e}"));
        return;
    }
    let dir = t.dir.clone();
    let out = t.name.clone();

    let total = Arc::new(AtomicU64::new(t.total.load(Ordering::Relaxed)));
    let completed = Arc::new(AtomicU64::new(0));
    let speed = Arc::new(AtomicU64::new(0));
    let connections = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let cancel = CancelToken::new();
    let chunk_completed: Vec<Arc<AtomicU64>> =
        (0..conns).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let adopted = Arc::new(RisukoMutex::new(None));
    let global_limiter = Arc::new(RateLimiter::new(if limit > 0 {
        limit.saturating_mul(1024)
    } else {
        0
    }));
    let task_limiter = Arc::new(RateLimiter::new(0));

    t.status.store(1, Ordering::Relaxed);

    let done_flag = Arc::new(AtomicBool::new(false));
    let monitor_cancel = cancel.clone();
    let monitor_t = t.clone();
    let monitor_done = done_flag.clone();
    let monitor = thread::spawn(move || loop {
        if monitor_done.load(Ordering::Relaxed) {
            return;
        }
        if monitor_t.stop.load(Ordering::Relaxed) || monitor_t.pause.load(Ordering::Relaxed) {
            monitor_cancel.cancel();
            return;
        }
        thread::sleep(Duration::from_millis(50));
    });

    let mirror_total = total.clone();
    let mirror_completed = completed.clone();
    let mirror_speed = speed.clone();
    let mirror_t = t.clone();
    let mirror_done = done_flag.clone();
    let mirror = thread::spawn(move || loop {
        mirror_t
            .total
            .store(mirror_total.load(Ordering::Relaxed), Ordering::Relaxed);
        mirror_t
            .done
            .store(mirror_completed.load(Ordering::Relaxed), Ordering::Relaxed);
        mirror_t
            .speed
            .store(mirror_speed.load(Ordering::Relaxed), Ordering::Relaxed);
        if mirror_done.load(Ordering::Relaxed) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    });

    let url_path = t
        .url
        .split(['?', '#'])
        .next()
        .unwrap_or(&t.url)
        .to_ascii_lowercase();
    let is_m3u8 = url_path.ends_with(".m3u8") || url_path.ends_with(".m3u");
    let lower_url = t.url.trim().to_ascii_lowercase();
    let is_ftp = lower_url.starts_with("ftp://")
        || lower_url.starts_with("ftps://")
        || lower_url.starts_with("sftp://");
    let result = if is_ftp {
        engines::risuko::ftp::run_ftp_download(
            &t.url,
            &dir,
            &out,
            &options,
            total.clone(),
            completed.clone(),
            speed.clone(),
            connections,
            cancel.clone(),
            global_limiter,
            task_limiter,
            adopted,
        )
    } else if is_m3u8 {
        engines::risuko::m3u8::download::run_m3u8_download_with_resume(
            "risuko-task",
            &t.url,
            &dir,
            &out,
            &options,
            total.clone(),
            completed.clone(),
            speed.clone(),
            connections,
            cancel.clone(),
            global_limiter,
            task_limiter,
            None,
        )
    } else {
        run_http_download_multi(
            &uris,
            &dir,
            &out,
            &options,
            total.clone(),
            completed.clone(),
            speed.clone(),
            connections,
            cancel.clone(),
            global_limiter,
            task_limiter,
            chunk_completed,
            adopted,
        )
    };

    done_flag.store(true, Ordering::Relaxed);
    let _ = monitor.join();
    let _ = mirror.join();

    t.speed.store(0, Ordering::Relaxed);
    match result {
        Ok(path) => {
            t.total
                .store(completed.load(Ordering::Relaxed), Ordering::Relaxed);
            t.done
                .store(completed.load(Ordering::Relaxed), Ordering::Relaxed);
            t.status.store(3, Ordering::Relaxed);
            let _ = path;
            eng.save(&t);
        }
        Err(e) => {
            if t.stop.load(Ordering::Relaxed) {
                t.status.store(5, Ordering::Relaxed);
            } else if t.pause.load(Ordering::Relaxed) {
                t.status.store(2, Ordering::Relaxed);
            } else {
                let low = e.to_ascii_lowercase();
                if low.contains("cancel") {
                    t.status.store(2, Ordering::Relaxed);
                } else {
                    fail_task(&eng, &t, e);
                    return;
                }
            }
            eng.save(&t);
        }
    }
}

/// Risuko 媒体任务入口：视频类任务走 1:1 移植的 `media.rs`（yt-dlp/ffmpeg）。
fn run_risuko_media_task(eng: Arc<Engine>, t: Arc<Task>) {
    use engines::risuko::media::run_media_download;
    use engines::risuko::mirror::{watch, CancelToken};

    let limit = eng.limit_kbps.load(Ordering::Relaxed);
    let rate_limit = if limit > 0 {
        limit.saturating_mul(1024)
    } else {
        0
    };
    let options = serde_json::Map::new();
    let total = Arc::new(AtomicU64::new(t.total.load(Ordering::Relaxed)));
    let completed = Arc::new(AtomicU64::new(0));
    let speed = Arc::new(AtomicU64::new(0));
    let connections = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let cancel = CancelToken::new();
    let dest_tx = watch::Sender::new(String::new());

    t.status.store(1, Ordering::Relaxed);

    let done_flag = Arc::new(AtomicBool::new(false));
    let monitor_cancel = cancel.clone();
    let monitor_t = t.clone();
    let monitor_done = done_flag.clone();
    let monitor = thread::spawn(move || loop {
        if monitor_done.load(Ordering::Relaxed) {
            return;
        }
        if monitor_t.stop.load(Ordering::Relaxed) || monitor_t.pause.load(Ordering::Relaxed) {
            monitor_cancel.cancel();
            return;
        }
        thread::sleep(Duration::from_millis(50));
    });

    let mirror_total = total.clone();
    let mirror_completed = completed.clone();
    let mirror_speed = speed.clone();
    let mirror_t = t.clone();
    let mirror_done = done_flag.clone();
    let mirror = thread::spawn(move || loop {
        mirror_t
            .total
            .store(mirror_total.load(Ordering::Relaxed), Ordering::Relaxed);
        mirror_t
            .done
            .store(mirror_completed.load(Ordering::Relaxed), Ordering::Relaxed);
        mirror_t
            .speed
            .store(mirror_speed.load(Ordering::Relaxed), Ordering::Relaxed);
        if mirror_done.load(Ordering::Relaxed) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    });

    let result = run_media_download(
        &t.url,
        &t.dir,
        &t.name,
        &options,
        rate_limit,
        total,
        completed,
        speed,
        connections,
        cancel,
        dest_tx,
    );

    done_flag.store(true, Ordering::Relaxed);
    let _ = monitor.join();
    let _ = mirror.join();

    t.speed.store(0, Ordering::Relaxed);
    match result {
        Ok(_) => {
            t.status.store(3, Ordering::Relaxed);
            eng.save(&t);
        }
        Err(e) => {
            if t.stop.load(Ordering::Relaxed) {
                t.status.store(5, Ordering::Relaxed);
                eng.save(&t);
            } else if t.pause.load(Ordering::Relaxed) || e == "cancelled" {
                t.status.store(2, Ordering::Relaxed);
                eng.save(&t);
            } else {
                fail_task(&eng, &t, e);
            }
        }
    }
}

struct JDownloaderTaskObserver<'a> {
    task: &'a Task,
    started: Instant,
    controller: Option<Arc<engines::jdownloader::SingleDownloadController>>,
    last_reported_bytes: std::sync::atomic::AtomicI64,
}

impl engines::jdownloader::DownloadObserver for JDownloaderTaskObserver<'_> {
    fn on_progress(&self, current: i64, total: i64) {
        if total > 0 {
            self.task.total.store(total as u64, Ordering::Relaxed);
        }
        let current = current.max(0) as u64;
        self.task.done.store(current, Ordering::Relaxed);
        let elapsed = self.started.elapsed().as_secs_f64();
        let speed = if elapsed > 0.05 {
            (current as f64 / elapsed) as u64
        } else {
            0
        };
        self.task.speed.store(speed, Ordering::Relaxed);
        if let Some(controller) = &self.controller {
            let current_i64 = current as i64;
            let previous = self
                .last_reported_bytes
                .swap(current_i64, Ordering::Relaxed);
            controller.add_traffic(current_i64.saturating_sub(previous));
            controller.set_current_speed(speed as i64);
        }
    }

    fn is_cancelled(&self) -> bool {
        self.task.stop.load(Ordering::Relaxed) || self.task.pause.load(Ordering::Relaxed)
    }
}

/// 解析任务 options 的 `"proxies"` 数组或单个 `"proxy"` 对象。
fn parse_jdownloader_proxy_datas(
    value: &Value,
) -> Result<Vec<engines::jdownloader::ProxyData>, String> {
    use engines::jdownloader::ProxyData;
    if let Some(items) = value.as_array() {
        if items.is_empty() {
            return Err("proxies 不能为空数组".to_string());
        }
        let mut datas = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let data = ProxyData::from_task_json(item)
                .map_err(|error| format!("proxies[{index}]: {error}"))?;
            datas.push(data);
        }
        Ok(datas)
    } else {
        Ok(vec![ProxyData::from_task_json(value)?])
    }
}

/// 对应 `ProxyController.getProxiesWithNoneFallBack` 的任务层候选推进：
/// 先取未封禁的启用代理，全部尝试/封禁后回退 NoProxy（并避免重复尝试同一代理）。
fn next_jdownloader_proxy_candidate(
    controller: &engines::jdownloader::ProxyController,
    url: &str,
    tried: &[(u64, engines::jdownloader::HttpProxy)],
) -> Option<engines::jdownloader::SelectedProxy> {
    let is_tried = |candidate: &engines::jdownloader::SelectedProxy| {
        tried
            .iter()
            .any(|(id, proxy)| *id == candidate.selector_id && *proxy == candidate.proxy)
    };
    if let Some(selected) = controller
        .get_proxies_with_none_fallback(url, true)
        .into_iter()
        .find(|candidate| !is_tried(candidate))
    {
        return Some(selected);
    }
    let none = controller.get_none_proxy();
    (!is_tried(&none)).then_some(none)
}

/// JDownloader 2 执行层接入：`DirectHttp::probe_request_file_information` +
/// `handle_free_with_observer` 跑完整探测、断点续传与 `.part` → 成品 rename。
fn run_jdownloader_task(eng: Arc<Engine>, t: Arc<Task>) {
    use engines::jdownloader::{
        register_link_crawler_rules_from_json, DirectHttp, DownloadLink, PropertyValue,
        ReqwestDownloadTransport, ReqwestProbeTransport, PROPERTY_COOKIES, PROPERTY_HEADERS,
        PROPERTY_LCR_ID, PROPERTY_REQUEST_TYPE,
    };

    let profile = engines::profile_for(&t.engine);
    let host = url::Url::parse(&t.url)
        .ok()
        .and_then(|url| url.host_str().map(ToString::to_string))
        .unwrap_or_default();
    let mut link = DownloadLink::new(&t.name, &t.url, host);
    let request_options = task_request_options(&t);
    let mut headers: Vec<(String, String)> = request_options
        .headers
        .clone()
        .map(|map| map.into_iter().collect())
        .unwrap_or_default();
    if request_options.username.is_some() || request_options.password.is_some() {
        let raw = format!(
            "{}:{}",
            request_options.username.clone().unwrap_or_default(),
            request_options.password.clone().unwrap_or_default()
        );
        let token =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, raw.as_bytes());
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
        headers.push(("Authorization".to_string(), format!("Basic {token}")));
    }
    if !headers.is_empty() {
        link.set_pairs_property(PROPERTY_HEADERS, headers);
    }
    if let Some(cookie) = &request_options.cookie {
        link.set_property(PROPERTY_COOKIES, PropertyValue::Str(cookie.clone()));
    }
    let raw_options = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let proxy_controller = engines::jdownloader::ProxyController::new();
    let mut use_original_last_modified = false;
    let mut last_modified_timestamp: Option<i64> = None;
    if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&raw_options) {
        if let Some(proxy_value) = object.get("proxies").or_else(|| object.get("proxy")) {
            match parse_jdownloader_proxy_datas(proxy_value) {
                Ok(proxy_datas) => {
                    for proxy_data in proxy_datas {
                        use engines::jdownloader::{ProxyType, SingleBasicProxySelector};
                        match proxy_data.proxy.proxy_type {
                            ProxyType::None => {}
                            ProxyType::Pac => {
                                fail_task(&eng, &t, "JDownloader 代理配置无效: 暂不支持 PAC 代理");
                                return;
                            }
                            _ => {
                                if let Err(error) = proxy_data.proxy.local_ip() {
                                    fail_task(
                                        &eng,
                                        &t,
                                        format!("JDownloader 代理配置无效: {error}"),
                                    );
                                    return;
                                }
                                let selector = std::sync::Arc::new(
                                    SingleBasicProxySelector::from_proxy_data(&proxy_data),
                                );
                                proxy_controller.set_proxy(selector);
                            }
                        }
                    }
                }
                Err(error) => {
                    fail_task(&eng, &t, format!("JDownloader 代理配置无效: {error}"));
                    return;
                }
            }
        }
        if let Some(rules) = object.get("linkCrawlerRules") {
            register_link_crawler_rules_from_json(rules);
        }
        if let Some(rule) = object.get("linkCrawlerRule") {
            let ids = register_link_crawler_rules_from_json(rule);
            if link.get_property(PROPERTY_LCR_ID).is_none() {
                if let Some(id) = ids.first() {
                    link.set_property(PROPERTY_LCR_ID, PropertyValue::Int(*id));
                }
            }
        }
        if let Some(lcr_id) = object.get("lcrID") {
            let parsed = lcr_id.as_i64().or_else(|| {
                lcr_id
                    .as_str()
                    .and_then(|text| text.trim().parse::<i64>().ok())
            });
            if let Some(id) = parsed {
                link.set_property(PROPERTY_LCR_ID, PropertyValue::Int(id));
            }
        }
        if let Some(post) = object.get("post").and_then(|value| value.as_str()) {
            link.set_property("post", PropertyValue::Str(post.to_string()));
        }
        if let Some(request_type) = object.get("requestType").and_then(|value| value.as_str()) {
            let request_type = request_type.trim().to_ascii_uppercase();
            if matches!(request_type.as_str(), "GET" | "HEAD" | "POST") {
                link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str(request_type));
            }
        }
        if let Some(value) = object
            .get("useOriginalLastModified")
            .and_then(|value| value.as_bool())
        {
            use_original_last_modified = value;
        }
        if let Some(value) = object.get("lastModifiedTimestamp") {
            let parsed = value.as_i64().or_else(|| {
                value
                    .as_str()
                    .and_then(|text| text.trim().parse::<i64>().ok())
            });
            if let Some(timestamp) = parsed {
                last_modified_timestamp = Some(timestamp);
            }
        }
    }
    if let Some(timestamp) = last_modified_timestamp {
        link.set_last_modified_timestamp(timestamp);
    }

    let output_path = PathBuf::from(&t.dir).join(&t.name);
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let max_connections = t.conns.min(profile.max_conns).max(1) as i32;
    // 将真实任务下载纳入 JDownloader `DownloadWatchDog`/`SingleDownloadController` 生命周期：
    // 状态机 -> 候选附着 -> 进度/流量上报共享 DownloadSpeedManager -> 返回状态 -> 最终链接状态落盘。
    let watchdog_session = Arc::new(engines::jdownloader::DownloadSession::new());
    let watchdog = Arc::new(engines::jdownloader::DownloadWatchDog::new(
        watchdog_session,
    ));
    let download_directory = if t.dir.is_empty() {
        "."
    } else {
        t.dir.as_str()
    };
    let registered_link_id =
        watchdog.add_link_with_directory(link.clone(), Some(download_directory));
    watchdog.start_downloads();
    watchdog.process_jobs();
    let watchdog_controller = watchdog.get_controller_for_link(registered_link_id);
    // FilePathChecker + FileAccessManager + DiskSpaceManager 预检接入下载控制器。
    let mut local_check_failure: Option<String> = None;
    if let Some(controller) = watchdog_controller.as_ref() {
        if let Some(mut stored_link) = watchdog.get_link(registered_link_id) {
            if let Err(error) = watchdog.local_file_check(controller, &mut stored_link, 0) {
                let throwable = error.clone().into_throwable();
                local_check_failure = Some(format!("JDownloader 本地文件检查失败: {error:?}"));
                let state =
                    controller
                        .download_with(&stored_link, Some(link.get_host()), |_, _| Err(throwable));
                let _ = watchdog.detach(state);
            }
        }
    }
    if let Some(message) = local_check_failure {
        t.speed.store(0, Ordering::Relaxed);
        fail_task(&eng, &t, message);
        return;
    }
    let observer = JDownloaderTaskObserver {
        task: &t,
        started: Instant::now(),
        controller: watchdog_controller.clone(),
        last_reported_bytes: std::sync::atomic::AtomicI64::new(0),
    };
    let mut tried: Vec<(u64, engines::jdownloader::HttpProxy)> = Vec::new();
    let mut last_error: Option<engines::jdownloader::PluginException> = None;
    let result = loop {
        let Some(selected) = next_jdownloader_proxy_candidate(&proxy_controller, &t.url, &tried)
        else {
            break Err(last_error.unwrap_or_else(|| {
                engines::jdownloader::PluginException::with_message(
                    engines::jdownloader::link_status::ERROR_RETRY,
                    "no proxy candidate",
                )
            }));
        };
        tried.push((selected.selector_id, selected.proxy.clone()));
        let probe_transport = match ReqwestProbeTransport::with_proxy(Some(&selected.proxy)) {
            Ok(transport) => transport,
            Err(error) => {
                fail_task(&eng, &t, format!("JDownloader 传输初始化失败: {error}"));
                return;
            }
        };
        let download_transport = match ReqwestDownloadTransport::with_proxy(Some(&selected.proxy)) {
            Ok(transport) => transport,
            Err(error) => {
                fail_task(&eng, &t, format!("JDownloader 下载传输初始化失败: {error}"));
                return;
            }
        };
        let mut plugin = DirectHttp::default();
        plugin.set_use_original_last_modified(use_original_last_modified);
        let attempt = plugin.handle_free_multi_with_observer(
            &mut link,
            &probe_transport,
            &download_transport,
            &output_path,
            max_connections,
            &observer,
        );
        let proxy_failure = probe_transport
            .take_proxy_failure()
            .or_else(|| download_transport.take_proxy_failure());
        match attempt {
            Ok(outcome) => break Ok(outcome),
            Err(error) => {
                let Some(failure) = proxy_failure else {
                    break Err(error);
                };
                if t.stop.load(Ordering::Relaxed)
                    || t.pause.load(Ordering::Relaxed)
                    || error.link_status.error_message.as_deref() == Some("cancelled")
                {
                    break Err(error);
                }
                proxy_controller.report_http_proxy_exception(&selected, &t.url, failure);
                last_error = Some(error);
            }
        }
    };
    t.speed.store(0, Ordering::Relaxed);
    if let Some(controller) = watchdog_controller.as_ref() {
        let paused_or_stopped = t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed);
        let reported_bytes = match &result {
            Ok(outcome) => outcome.total_bytes,
            Err(_) => link.get_download_current(),
        };
        watchdog.update_link(registered_link_id, |stored| {
            stored.set_download_size(link.get_download_size());
            stored.set_download_current(reported_bytes);
        });
        if paused_or_stopped {
            controller.abort();
        }
        let runner_outcome: Result<i64, engines::jdownloader::DownloadThrowable> = match &result {
            Ok(outcome) => Ok(outcome.total_bytes),
            Err(error) => {
                if paused_or_stopped
                    || error.link_status.error_message.as_deref() == Some("cancelled")
                {
                    Err(engines::jdownloader::DownloadThrowable::Interrupted)
                } else {
                    Err(engines::jdownloader::DownloadThrowable::Plugin(
                        error.clone(),
                    ))
                }
            }
        };
        if let Some(stored) = watchdog.get_link(registered_link_id) {
            let return_state =
                controller.download_with(&stored, Some(link.get_host()), |_, _| runner_outcome);
            let _ = watchdog.detach(return_state);
        }
    }
    match result {
        Ok(outcome) => {
            t.total.store(outcome.total_bytes as u64, Ordering::Relaxed);
            t.done.store(outcome.total_bytes as u64, Ordering::Relaxed);
            t.status.store(3, Ordering::Relaxed);
            eng.save(&t);
        }
        Err(error) => {
            if t.stop.load(Ordering::Relaxed) {
                t.status.store(5, Ordering::Relaxed);
                eng.save(&t);
            } else if t.pause.load(Ordering::Relaxed)
                || error.link_status.error_message.as_deref() == Some("cancelled")
            {
                t.status.store(2, Ordering::Relaxed);
                eng.save(&t);
            } else {
                fail_task(&eng, &t, error.to_string());
            }
        }
    }
}

fn run_task(eng: Arc<Engine>, t: Arc<Task>) {
    if t.engine == "jdownloader" && t.kind != "video" {
        run_jdownloader_task(eng, t);
        return;
    }
    if t.engine == "gopeed" && t.kind != "video" {
        run_gopeed_task(eng, t);
        return;
    }
    if t.engine == "ghost" && t.kind != "video" {
        run_ghost_task(eng, t);
        return;
    }
    if t.engine == "ab" && t.kind != "video" {
        run_ab_task(eng, t);
        return;
    }
    if t.engine == "xdm" && t.kind != "video" {
        run_xdm_task(eng, t);
        return;
    }
    if t.engine == "risuko" && t.kind != "video" {
        run_risuko_task(eng, t);
        return;
    }
    if t.engine == "motrix" && t.kind != "video" {
        run_motrix_task(eng, t);
        return;
    }
    if t.engine == "dlman" && t.kind != "video" {
        engines::dlman::runner::run_dlman_task(eng, t);
        return;
    }
    if t.engine == "fluxdown" && t.kind != "video" {
        engines::fluxdown::runner::run_fluxdown_task(eng, t);
        return;
    }
    if t.engine == "mdm" && t.kind != "video" {
        let opts = task_request_options(&t);
        let mut headers: Vec<(String, String)> =
            opts.headers.unwrap_or_default().into_iter().collect();
        if let Some(cookie) = opts.cookie {
            headers.push(("Cookie".to_string(), cookie));
        }
        engines::mdm::runner::run_mdm_task(
            eng,
            t.clone(),
            engines::mdm::runner::MdmRunConfig {
                max_connections: t.conns.max(1) as u32,
                user_agent: None,
                headers,
            },
        );
        return;
    }
    if t.engine == "risuko" && t.kind == "video" {
        run_risuko_media_task(eng, t);
        return;
    }
    if t.engine == "idm" && t.kind != "video" {
        engines::idm::executor::run_idm_task(eng, t);
        return;
    }
    if t.engine == "builtin" && t.kind != "video" {
        engines::builtin::run_builtin_task(eng, t);
        return;
    }
    if t.kind == "video" {
        run_video(eng, t);
        return;
    }
    let profile = engines::profile_for(&t.engine);
    let client = build_client(profile);
    let conns = t.conns.min(profile.max_conns).max(1);
    let (total, ranges) = if t.total.load(Ordering::Relaxed) == 0 {
        match probe(&client, &t.url) {
            Ok(x) => x,
            Err(e) => {
                *t.error.lock().unwrap() = e;
                t.status.store(4, Ordering::Relaxed);
                eng.save(&t);
                return;
            }
        }
    } else {
        (t.total.load(Ordering::Relaxed), true)
    };

    if total == 0 {
        *t.error.lock().unwrap() = "服务器未返回文件大小".into();
        t.status.store(4, Ordering::Relaxed);
        eng.save(&t);
        return;
    }
    if !ranges {
        run_stream(eng, t, total);
        return;
    }
    if t.segs.lock().unwrap().is_empty() {
        let segs = init_segments(&t, total, conns);
        t.total.store(total, Ordering::Relaxed);
        *t.segs.lock().unwrap() = segs;
    }
    let path = PathBuf::from(&t.dir).join(&t.name);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)
    {
        *t.error.lock().unwrap() = format!("无法创建文件: {e}");
        t.status.store(4, Ordering::Relaxed);
        eng.save(&t);
        return;
    }
    let total_conns = if ranges { conns as usize } else { 1 };
    let mut handles = Vec::new();
    for w in 0..total_conns {
        let eng2 = eng.clone();
        let t2 = t.clone();
        let client = client.clone();
        let handle = thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut file = match OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .open(PathBuf::from(&t2.dir).join(&t2.name))
                {
                    Ok(f) => f,
                    Err(_) => return,
                };
                let wid = (w + 1) as u16;
                loop {
                    if t2.stop.load(Ordering::Relaxed) || t2.pause.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = match claim(&t2.segs, wid) {
                        Some(i) => i,
                        None => break,
                    };
                    loop {
                        if t2.stop.load(Ordering::Relaxed) || t2.pause.load(Ordering::Relaxed) {
                            break;
                        }
                        let (pos, end) = {
                            let v = t2.segs.lock().unwrap();
                            match v.get(idx) {
                                Some(s) if !s.done => (s.start + s.written, s.end),
                                _ => break,
                            }
                        };
                        if pos >= end {
                            finish_seg(&t2.segs, idx);
                            break;
                        }
                        let want = (end - pos).min(CHUNK);
                        let req = client
                            .get(&t2.url)
                            .header("Range", format!("bytes={}-{}", pos, pos + want - 1));
                        if let Ok(mut resp) = req.send() {
                            if !resp.status().is_success() {
                                *t2.error.lock().unwrap() = format!("HTTP {}", resp.status());
                                t2.stop.store(true, Ordering::Relaxed);
                                break;
                            }
                            let mut buf = Vec::new();
                            if resp.read_to_end(&mut buf).is_err() {
                                break;
                            }
                            if buf.is_empty() {
                                finish_seg(&t2.segs, idx);
                                break;
                            }
                            // 窃取发生时本段 end 会被中途缩短，只写回仍属于本段的字节，
                            // 否则会把窃取走的那一段重复计数，进度超过 100%。
                            let cur_end = {
                                t2.segs
                                    .lock()
                                    .unwrap()
                                    .get(idx)
                                    .map(|s| s.end)
                                    .unwrap_or(end)
                            };
                            let allow = ((cur_end.saturating_sub(pos)) as usize).min(buf.len());
                            if allow == 0 {
                                finish_seg(&t2.segs, idx);
                                break;
                            }
                            if file.seek(SeekFrom::Start(pos)).is_ok()
                                && file.write_all(&buf[..allow]).is_ok()
                            {
                                let n = allow as u64;
                                let mut v = t2.segs.lock().unwrap();
                                if let Some(s) = v.get_mut(idx) {
                                    s.written = (s.written + n).min(s.end - s.start);
                                }
                                drop(v);
                                t2.done.fetch_add(n, Ordering::Relaxed);
                                let limit = eng2.limit_kbps.load(Ordering::Relaxed);
                                if limit > 0 {
                                    let per = (limit as f64 * 1024.0) / total_conns as f64;
                                    let secs = n as f64 / per.max(1.0);
                                    if secs > 0.002 {
                                        thread::sleep(Duration::from_secs_f64(secs));
                                    }
                                }
                            }
                        } else {
                            break;
                        }
                    }
                }
            });
        match handle {
            Ok(h) => handles.push(h),
            Err(_) => break,
        }
    }
    let mut last = Instant::now();
    let mut last_done = t.done.load(Ordering::Relaxed);
    loop {
        if handles.iter().all(|h| h.is_finished()) {
            break;
        }
        thread::sleep(Duration::from_millis(400));
        let done = t.done.load(Ordering::Relaxed);
        let dt = last.elapsed().as_secs_f64().max(0.001);
        let sp = ((done.saturating_sub(last_done)) as f64 / dt) as u64;
        t.speed.store(sp, Ordering::Relaxed);
        last = Instant::now();
        last_done = done;
        eng.save(&t);
    }
    for h in handles {
        let _ = h.join();
    }
    t.speed.store(0, Ordering::Relaxed);
    let done = t.done.load(Ordering::Relaxed);
    if t.pause.load(Ordering::Relaxed) {
        t.status.store(2, Ordering::Relaxed);
    } else if !t.error.lock().unwrap().is_empty() {
        t.status.store(4, Ordering::Relaxed);
    } else if done >= total {
        t.status.store(3, Ordering::Relaxed);
        t.total.store(total, Ordering::Relaxed);
        t.done.store(total, Ordering::Relaxed);
    } else {
        t.status.store(4, Ordering::Relaxed);
        if t.error.lock().unwrap().is_empty() {
            *t.error.lock().unwrap() = "下载中断".into();
        }
    }
    eng.save(&t);
}

fn run_video(eng: Arc<Engine>, t: Arc<Task>) {
    let out = PathBuf::from(&t.dir);
    let _ = std::fs::create_dir_all(&out);
    let tmpl = out
        .join(format!("{}.%(ext)s", t.name))
        .to_string_lossy()
        .to_string();
    let mut cmd = std::process::Command::new("yt-dlp");
    cmd.arg("-o")
        .arg(&tmpl)
        .arg("--newline")
        .arg("--no-playlist")
        .arg(&t.url)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => {
            *t.error.lock().unwrap() = "未找到 yt-dlp，请安装后重试".into();
            t.status.store(4, Ordering::Relaxed);
            eng.save(&t);
            return;
        }
    };
    let mut last = Instant::now();
    if let Some(stdout) = child.stdout.take() {
        use std::io::{BufRead, BufReader};
        let r = BufReader::new(stdout);
        let mut done_prev = 0u64;
        for line in r.lines().flatten() {
            if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
                break;
            }
            if let Some(p) = line.find("[download]") {
                let rest = &line[p + 10..];
                if let Some(pc) = rest.find('%') {
                    let num = rest[..pc]
                        .trim()
                        .trim_start_matches(|c: char| !c.is_ascii_digit() && c != '.')
                        .trim();
                    if let Ok(v) = num.parse::<f64>() {
                        let pct = v.clamp(0.0, 100.0) as u64;
                        t.total.store(100, Ordering::Relaxed);
                        t.done.store(pct, Ordering::Relaxed);
                        let dt = last.elapsed().as_secs_f64().max(0.001);
                        let d = pct.saturating_sub(done_prev);
                        t.speed.store((d as f64 / dt) as u64, Ordering::Relaxed);
                        last = Instant::now();
                        done_prev = pct;
                        eng.save(&t);
                    }
                }
            }
        }
    }
    let st = child.wait();
    if t.stop.load(Ordering::Relaxed) {
        t.status.store(5, Ordering::Relaxed);
    } else if st.map(|s| s.success()).unwrap_or(false) {
        t.status.store(3, Ordering::Relaxed);
        t.total.store(100, Ordering::Relaxed);
        t.done.store(100, Ordering::Relaxed);
    } else {
        t.status.store(4, Ordering::Relaxed);
        if t.error.lock().unwrap().is_empty() {
            *t.error.lock().unwrap() = "yt-dlp 退出异常".into();
        }
    }
    t.speed.store(0, Ordering::Relaxed);
    eng.save(&t);
}

// ---------------- FFI ----------------

fn to_c(s: String) -> *mut c_char {
    CString::new(s)
        .map(|c| c.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p).to_string_lossy().to_string() }
}

#[no_mangle]
pub extern "C" fn qw_init(db_path: *const c_char, download_dir: *const c_char) -> c_int {
    if ENGINE.get().is_some() {
        return 0;
    }
    let db = cstr(db_path);
    let dir = cstr(download_dir);
    match Engine::open(&db, &dir) {
        Ok(e) => {
            let config_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_m3u8_config.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_m3u8_config.json"));
            engines::ghost::set_config_store_path(config_path);
            let ffmpeg_config_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_ffmpeg_config.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_ffmpeg_config.json"));
            engines::ghost::set_ffmpeg_config_store_path(ffmpeg_config_path);
            let chain_config_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_parser_chain_config.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_parser_chain_config.json"));
            engines::ghost::set_parser_chain_store_path(chain_config_path);
            let identity_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_identity_presets.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_identity_presets.json"));
            engines::ghost::set_identity_presets_store_path(identity_path);
            let headers_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_headers_presets.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_headers_presets.json"));
            engines::ghost::set_headers_presets_store_path(headers_path);
            let general_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_general_config.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_general_config.json"));
            engines::ghost::set_general_config_store_path(general_path);
            let category_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_category_config.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_category_config.json"));
            engines::ghost::set_category_config_store_path(category_path);
            let bili_config_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_bili_config.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_bili_config.json"));
            engines::ghost::set_bili_config_store_path(bili_config_path);
            let bt_config_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_bittorrent_config.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_bittorrent_config.json"));
            engines::ghost::set_bittorrent_config_store_path(bt_config_path);
            let ed2k_config_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_ed2k_config.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_ed2k_config.json"));
            engines::ghost::set_ed2k_config_store_path(ed2k_config_path);
            let yt_dlp_config_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("ghost_yt_dlp_config.json"))
                .unwrap_or_else(|| PathBuf::from("ghost_yt_dlp_config.json"));
            engines::ghost::set_yt_dlp_config_store_path(yt_dlp_config_path);
            let idm_config_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("idm_config.json"))
                .unwrap_or_else(|| PathBuf::from("idm_config.json"));
            engines::idm::set_idm_config_store_path(idm_config_path);
            let jd_ffmpeg_setup_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("jdownloader_ffmpeg_setup.json"))
                .unwrap_or_else(|| PathBuf::from("jdownloader_ffmpeg_setup.json"));
            jdownloader_ffmpeg_setup_set_store_path(jd_ffmpeg_setup_path);
            let motrix_settings_path = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("motrix_settings.json"))
                .unwrap_or_else(|| PathBuf::from("motrix_settings.json"));
            engines::motrix::settings_store::set_motrix_settings_store_path(motrix_settings_path);
            let motrix_dir = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.to_path_buf())
                .unwrap_or_default();
            engines::motrix::tracker_host::set_motrix_tracker_store_paths(
                motrix_dir.join("motrix_tracker_settings.json"),
                motrix_dir.join("motrix_tracker_state.json"),
            );
            engines::xdm::previews::global_previews().clean_up();
            let yunx_dir = std::path::Path::new(&db)
                .parent()
                .map(|parent| parent.join("yunx"))
                .unwrap_or_else(|| PathBuf::from("yunx"));
            yunx::set_store_dir(yunx_dir);
            let _ = ENGINE.set(e.clone());
            start_api(e);
            0
        }
        Err(_) => 1,
    }
}

#[no_mangle]
pub extern "C" fn qw_engines() -> *mut c_char {
    CString::new(engines::catalog_json())
        .unwrap_or_default()
        .into_raw()
}

#[no_mangle]
pub extern "C" fn qw_version() -> *mut c_char {
    to_c(VERSION.to_string())
}

#[no_mangle]
pub extern "C" fn qw_free_string(p: *mut c_char) {
    if !p.is_null() {
        unsafe {
            drop(CString::from_raw(p));
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_add_task(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    conns: c_int,
    kind: *const c_char,
    engine_id: *const c_char,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok":false,"error":"未初始化"}).to_string()),
    };
    let u = cstr(url);
    let d = cstr(dir);
    let mut n = cstr(name);
    if n.trim().is_empty() {
        n = sanitize_name(&u);
    }
    let k = {
        let k = cstr(kind);
        if k.is_empty() {
            "http".into()
        } else {
            k
        }
    };
    let engine = engines::profile_for(&cstr(engine_id)).id.to_string();
    let id = e.add(&u, &d, &n, conns.max(1).min(1024) as u16, &k, &engine);
    e.start(id);
    to_c(json!({"ok":true,"id":id,"engine":engine}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_add_task_queued(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    conns: c_int,
    kind: *const c_char,
    engine_id: *const c_char,
    queue_id: i64,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok":false,"error":"未初始化"}).to_string()),
    };
    let u = cstr(url);
    let d = cstr(dir);
    let mut n = cstr(name);
    if n.trim().is_empty() {
        n = sanitize_name(&u);
    }
    let k = {
        let k = cstr(kind);
        if k.is_empty() {
            "http".into()
        } else {
            k
        }
    };
    let engine = engines::profile_for(&cstr(engine_id)).id.to_string();
    match e.add_queued(
        &u,
        &d,
        &n,
        conns.max(1).min(1024) as u16,
        &k,
        &engine,
        queue_id,
    ) {
        Ok(id) => to_c(json!({"ok":true,"id":id,"engine":engine,"queueId":queue_id}).to_string()),
        Err(error) => to_c(json!({"ok":false,"error":error}).to_string()),
    }
}

// ---------------- XDM 流式任务（画质解析 / 带选项创建） FFI ----------------

#[derive(Clone)]
struct XdmInspectState {
    id: u64,
    running: bool,
    result: Option<Value>,
}

static XDM_INSPECT_STATE: OnceLock<Mutex<XdmInspectState>> = OnceLock::new();

fn xdm_inspect_slot() -> &'static Mutex<XdmInspectState> {
    XDM_INSPECT_STATE.get_or_init(|| {
        Mutex::new(XdmInspectState {
            id: 0,
            running: false,
            result: None,
        })
    })
}

#[derive(Clone)]
struct GhostYtDlpInspectState {
    id: u64,
    running: bool,
    result: Option<Value>,
}

static GHOST_YTDLP_INSPECT_STATE: OnceLock<Mutex<GhostYtDlpInspectState>> = OnceLock::new();

fn ghost_ytdlp_inspect_slot() -> &'static Mutex<GhostYtDlpInspectState> {
    GHOST_YTDLP_INSPECT_STATE.get_or_init(|| {
        Mutex::new(GhostYtDlpInspectState {
            id: 0,
            running: false,
            result: None,
        })
    })
}

/// 后台调用 yt-dlp 提取 YouTube 格式/字幕/音轨选项（对应上游 `YouTubeRuntime.probeFormats`）。
#[no_mangle]
pub extern "C" fn qw_ghost_ytdlp_inspect_start(url: *const c_char) -> *mut c_char {
    let url = cstr(url);
    if url.trim().is_empty() {
        return to_c(json!({"success": false, "message": "链接为空"}).to_string());
    }
    let id = {
        let mut state = match ghost_ytdlp_inspect_slot().lock() {
            Ok(state) => state,
            Err(_) => {
                return to_c(json!({"success": false, "message": "解析状态不可用"}).to_string())
            }
        };
        state.id = state.id.wrapping_add(1).max(1);
        state.running = true;
        state.result = None;
        state.id
    };
    thread::spawn(move || {
        let runtime = engines::ghost::default_yt_dlp_runtime();
        let config = engines::ghost::current_yt_dlp_config();
        let result = match runtime.probe_formats(&url, &config) {
            Ok(info) => json!({
                "success": true,
                "inspection": engines::ghost::build_yt_dlp_inspection(&info, &config),
            }),
            Err(error) => json!({"success": false, "message": error.to_string()}),
        };
        if let Ok(mut state) = ghost_ytdlp_inspect_slot().lock() {
            if state.id == id {
                state.running = false;
                state.result = Some(result);
            }
        }
    });
    to_c(json!({"success": true, "id": id}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_ytdlp_inspect_poll() -> *mut c_char {
    let snapshot = match ghost_ytdlp_inspect_slot().lock() {
        Ok(state) => state.clone(),
        Err(_) => {
            return to_c(json!({"success": false, "message": "解析状态不可用"}).to_string());
        }
    };
    to_c(
        json!({
            "success": true,
            "id": snapshot.id,
            "running": snapshot.running,
            "result": snapshot.result,
        })
        .to_string(),
    )
}

/// 后台抓取 XDM 的 HLS/DASH 清单并返回可选画质（避免阻塞 Flutter UI）。
#[no_mangle]
pub extern "C" fn qw_xdm_stream_inspect_start(url: *const c_char) -> *mut c_char {
    let url = cstr(url);
    if url.trim().is_empty() {
        return to_c(json!({"success": false, "message": "链接为空"}).to_string());
    }
    let id = {
        let mut state = match xdm_inspect_slot().lock() {
            Ok(state) => state,
            Err(_) => {
                return to_c(json!({"success": false, "message": "解析状态不可用"}).to_string())
            }
        };
        state.id = state.id.wrapping_add(1).max(1);
        state.running = true;
        state.result = None;
        state.id
    };
    thread::spawn(move || {
        let profile = engines::profile_for("xdm");
        let client = engines::xdm::ReqwestXdmClient::new(profile.user_agent);
        let stop = AtomicBool::new(false);
        let result = match engines::xdm::inspect_stream(&client, &url, None, None, &stop) {
            Ok(inspection) => json!({"success": true, "inspection": inspection}),
            Err(message) => json!({"success": false, "message": message}),
        };
        if let Ok(mut state) = xdm_inspect_slot().lock() {
            if state.id == id {
                state.running = false;
                state.result = Some(result);
            }
        }
    });
    to_c(json!({"success": true, "id": id}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_xdm_stream_inspect_poll() -> *mut c_char {
    let snapshot = match xdm_inspect_slot().lock() {
        Ok(state) => state.clone(),
        Err(_) => {
            return to_c(json!({"success": false, "message": "解析状态不可用"}).to_string());
        }
    };
    to_c(
        json!({
            "success": true,
            "id": snapshot.id,
            "running": snapshot.running,
            "result": snapshot.result,
        })
        .to_string(),
    )
}

/// 上游 `DesktopPlatformHooks.muxerFor`：`useFfmpegMuxer` 且有 `ffmpegPath` 时改用外部
/// ffmpeg 合并，否则使用内置 `TransmuxingMuxer`。
fn xdm_stream_ffmpeg_path(options: &Value) -> Option<String> {
    if !options
        .get("useFfmpegMuxer")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    options
        .get("ffmpegPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_string)
}

fn xdm_task_options_json(options_json: &str) -> Option<String> {
    if options_json.trim().is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(options_json).ok()?;
    let object = value.as_object()?;
    if object.is_empty() {
        return None;
    }
    Some(json!({"xdm": value}).to_string())
}

/// 创建 XDM 任务并保存画质选择（`options_json` 为 `xdm` 子对象：hlsUrl/audioUrl/audioOnly/
/// independent 或 dashVideoHeight/dashVideoBandwidth/dashAudioBandwidth）。
#[no_mangle]
pub extern "C" fn qw_add_xdm_task(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    conns: c_int,
    kind: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok":false,"error":"未初始化"}).to_string()),
    };
    let u = cstr(url);
    let d = cstr(dir);
    let mut n = cstr(name);
    if n.trim().is_empty() {
        n = sanitize_name(&u);
    }
    let k = {
        let k = cstr(kind);
        if k.is_empty() {
            "http".into()
        } else {
            k
        }
    };
    let options = xdm_task_options_json(&cstr(options_json));
    let id = e.add(&u, &d, &n, conns.max(1).min(1024) as u16, &k, "xdm");
    if let Some(text) = options {
        e.set_task_options(id, &text);
    }
    e.start(id);
    to_c(json!({"ok":true,"id":id,"engine":"xdm"}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_add_xdm_task_queued(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    conns: c_int,
    kind: *const c_char,
    options_json: *const c_char,
    queue_id: i64,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok":false,"error":"未初始化"}).to_string()),
    };
    let u = cstr(url);
    let d = cstr(dir);
    let mut n = cstr(name);
    if n.trim().is_empty() {
        n = sanitize_name(&u);
    }
    let k = {
        let k = cstr(kind);
        if k.is_empty() {
            "http".into()
        } else {
            k
        }
    };
    let options = xdm_task_options_json(&cstr(options_json));
    match e.add_queued(
        &u,
        &d,
        &n,
        conns.max(1).min(1024) as u16,
        &k,
        "xdm",
        queue_id,
    ) {
        Ok(id) => {
            if let Some(text) = options {
                e.set_task_options(id, &text);
            }
            to_c(json!({"ok":true,"id":id,"engine":"xdm","queueId":queue_id}).to_string())
        }
        Err(error) => to_c(json!({"ok":false,"error":error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_list_tasks() -> *mut c_char {
    match engine() {
        Some(e) => to_c(e.list().to_string()),
        None => to_c("[]".into()),
    }
}

/// XDM 边下边看入口：返回 `{"ok":true,"url":"http://127.0.0.1:<port>/play/<token>/...","playlist":"..."}`
/// 或 `{"ok":false,"error":"..."}`。仅运行中的 XDM 媒体任务（HLS/DASH 或音视频扩展名）提供。
#[no_mangle]
pub extern "C" fn qw_xdm_preview_link(task_id: i64) -> *mut c_char {
    use engines::xdm::previews::Previews;
    let result = (|| -> Result<Value, String> {
        let Some(e) = engine() else {
            return Err("未初始化".into());
        };
        let task = {
            let tasks = match e.tasks.lock() {
                Ok(tasks) => tasks,
                Err(poisoned) => poisoned.into_inner(),
            };
            tasks.get(&task_id).cloned()
        };
        let Some(t) = task else {
            return Err("任务不存在".into());
        };
        if t.engine != "xdm" {
            return Err("仅 XDM 任务支持边下边看".into());
        }
        let download_type = match engines::xdm::detect_stream_type(&t.url) {
            engines::xdm::StreamKind::Hls => engines::xdm::host::DownloadType::Hls,
            engines::xdm::StreamKind::Dash => engines::xdm::host::DownloadType::Dash,
            engines::xdm::StreamKind::Http => engines::xdm::host::DownloadType::Http,
        };
        let downloading = t.status.load(Ordering::Relaxed) == 1;
        let file_name = t.output_name();
        if !Previews::offered_for(downloading, download_type, &file_name) {
            return Err("当前任务不在下载中，或不是可边下边看的媒体".into());
        }
        let (url, playlist) = engines::xdm::preview_server::open_preview_link(task_id, &file_name)?;
        Ok(json!({
            "ok": true,
            "url": url,
            "playlist": playlist.to_string_lossy(),
        }))
    })();
    match result {
        Ok(value) => to_c(value.to_string()),
        Err(error) => to_c(json!({"ok": false, "error": error}).to_string()),
    }
}

/// 关闭 XDM 任务的预览：切断正在发送的回复，旧链接立即 404（任务完成/停止/取消时自动调用）。
#[no_mangle]
pub extern "C" fn qw_xdm_preview_close(task_id: i64) {
    engines::xdm::previews::close_preview(task_id);
}

/// 启动（仅一次）回环预览服务并返回端口；失败返回 -1。
#[no_mangle]
pub extern "C" fn qw_xdm_preview_server_port() -> i32 {
    engines::xdm::preview_server::ensure_preview_server()
        .map(i32::from)
        .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn qw_start_task(id: i64) {
    if let Some(e) = engine() {
        e.start(id);
    }
}

#[no_mangle]
pub extern "C" fn qw_pause_task(id: i64) {
    if let Some(e) = engine() {
        e.pause(id);
    }
}

#[no_mangle]
pub extern "C" fn qw_resume_task(id: i64) {
    if let Some(e) = engine() {
        e.resume(id);
    }
}

#[no_mangle]
pub extern "C" fn qw_cancel_task(id: i64, delete_file: c_int) {
    if let Some(e) = engine() {
        e.cancel(id, delete_file != 0);
    }
}

#[no_mangle]
pub extern "C" fn qw_relink_task(id: i64, new_url: *const c_char) -> *mut c_char {
    let Some(e) = engine() else {
        return to_c(json!({"success": false, "message": "未初始化"}).to_string());
    };
    match e.relink(id, &cstr(new_url)) {
        Ok(()) => to_c(json!({"success": true}).to_string()),
        Err(message) => to_c(json!({"success": false, "message": message}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_remove_task(id: i64) {
    if let Some(e) = engine() {
        e.remove(id);
    }
}

fn queue_json_result(result: Result<Value, String>) -> *mut c_char {
    match result {
        Ok(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.insert("success".into(), Value::Bool(true));
            }
            to_c(value.to_string())
        }
        Err(error) => to_c(json!({"success": false, "error": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_queue_list() -> *mut c_char {
    let Some(e) = engine() else {
        return queue_json_result(Err("未初始化".to_string()));
    };
    queue_json_result(Ok(json!({"queues": e.queues_json()})))
}

#[no_mangle]
pub extern "C" fn qw_queue_take_events() -> *mut c_char {
    let Some(e) = engine() else {
        return queue_json_result(Err("未初始化".to_string()));
    };
    let events: Vec<Value> = e.take_queue_events().iter().map(queue_event_json).collect();
    queue_json_result(Ok(json!({"events": events})))
}

#[no_mangle]
pub extern "C" fn qw_queue_add(name: *const c_char) -> *mut c_char {
    let Some(e) = engine() else {
        return queue_json_result(Err("未初始化".to_string()));
    };
    let name = cstr(name);
    let name = name.trim();
    let name = if name.is_empty() { "New Queue" } else { name };
    queue_json_result(e.add_queue(name).map(|id| json!({"id": id})))
}

#[no_mangle]
pub extern "C" fn qw_queue_delete(queue_id: i64) -> *mut c_char {
    let Some(e) = engine() else {
        return queue_json_result(Err("未初始化".to_string()));
    };
    let result = e.delete_queue(queue_id).map(|_| json!({}));
    queue_json_result(result)
}

#[no_mangle]
pub extern "C" fn qw_queue_start(queue_id: i64) -> *mut c_char {
    let Some(e) = engine() else {
        return queue_json_result(Err("未初始化".to_string()));
    };
    queue_json_result(e.queue_start(queue_id).map(|shake| {
        json!({
            "started": shake.started,
            "stopped": shake.stopped,
            "becameEmpty": shake.became_empty,
            "queueStopped": shake.queue_stopped,
        })
    }))
}

#[no_mangle]
pub extern "C" fn qw_queue_stop(queue_id: i64) -> *mut c_char {
    let Some(e) = engine() else {
        return queue_json_result(Err("未初始化".to_string()));
    };
    queue_json_result(
        e.queue_stop(queue_id)
            .map(|stopped| json!({"stopped": stopped})),
    )
}

#[no_mangle]
pub extern "C" fn qw_queue_update(queue_id: i64, patch: *const c_char) -> *mut c_char {
    let Some(e) = engine() else {
        return queue_json_result(Err("未初始化".to_string()));
    };
    let patch = cstr(patch);
    queue_json_result(e.queue_update(queue_id, &patch).map(|_| json!({})))
}

#[no_mangle]
pub extern "C" fn qw_set_speed_limit(kbps: u64) {
    if let Some(e) = engine() {
        e.limit_kbps.store(kbps, Ordering::Relaxed);
    }
}

#[no_mangle]
pub extern "C" fn qw_set_max_concurrent_downloads(value: i64) {
    if let Some(e) = engine() {
        let _ = e.set_max_concurrent_downloads(value);
    }
}

#[no_mangle]
pub extern "C" fn qw_manual_queue_status() -> *mut c_char {
    match engine() {
        Some(e) => to_c(e.manual_queue_status_json().to_string()),
        None => to_c("{}".into()),
    }
}

#[no_mangle]
pub extern "C" fn qw_clipboard_text() -> *mut c_char {
    match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
        Ok(s) => to_c(s),
        Err(_) => to_c(String::new()),
    }
}

#[no_mangle]
pub extern "C" fn qw_stats() -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c("{}".into()),
    };
    let list = e.list();
    let mut speed = 0u64;
    let mut running = 0;
    let mut done = 0;
    if let Value::Array(a) = &list {
        for t in a {
            speed += t["speed"].as_u64().unwrap_or(0);
            if t["status"] == "running" {
                running += 1;
            }
            if t["status"] == "done" {
                done += 1;
            }
        }
    }
    to_c(json!({"speed":speed,"running":running,"done":done,"tasks":list}).to_string())
}

// ---------------- 本地 REST API ----------------

// ---------------- Ghost m3u8_pack 设置与运行时安装 FFI ----------------

#[derive(Clone)]
struct M3U8InstallState {
    running: bool,
    progress: f64,
    finished: bool,
    ok: Option<bool>,
    message: String,
}

impl Default for M3U8InstallState {
    fn default() -> Self {
        Self {
            running: false,
            progress: 0.0,
            finished: false,
            ok: None,
            message: String::new(),
        }
    }
}

static M3U8_INSTALL_STATE: OnceLock<Mutex<M3U8InstallState>> = OnceLock::new();

fn m3u8_install_slot() -> &'static Mutex<M3U8InstallState> {
    M3U8_INSTALL_STATE.get_or_init(|| Mutex::new(M3U8InstallState::default()))
}

fn m3u8_runtime_payload() -> Value {
    let config = engines::ghost::current_m3u8_config();
    let runtime = engines::ghost::M3U8Runtime::new(config.install_folder.clone());
    let path = runtime.path();
    json!({
        "installed": !path.trim().is_empty(),
        "path": path,
        "install_folder": runtime.install_folder.to_string_lossy().to_string(),
    })
}

#[derive(Clone)]
struct M3U8InspectState {
    id: u64,
    running: bool,
    result: Option<Value>,
}

static M3U8_INSPECT_STATE: OnceLock<Mutex<M3U8InspectState>> = OnceLock::new();

fn m3u8_inspect_slot() -> &'static Mutex<M3U8InspectState> {
    M3U8_INSPECT_STATE.get_or_init(|| {
        Mutex::new(M3U8InspectState {
            id: 0,
            running: false,
            result: None,
        })
    })
}

fn inspect_ghost_m3u8_with(
    url: &str,
    dir: &str,
    name: &str,
    conns: u16,
    headers: HashMap<String, String>,
    existing_options: Option<&str>,
    task_id: Option<i64>,
) -> Value {
    let profile = engines::profile_for("ghost");
    let mut options = engines::ghost::TaskOptions {
        url: url.to_string(),
        output_folder: PathBuf::from(dir),
        headers,
        client_profile: "auto".to_string(),
        user_agent: profile.user_agent.to_string(),
        source_user_agent: String::new(),
        subworker_count: conns.clamp(1, profile.max_conns),
        file: None,
    };
    if !engines::ghost::match_m3u8_options(&options, false) {
        match engines::ghost::probe_manifest_file(&options) {
            Some(file) => options.file = Some(file),
            None => return json!({"success": true, "matched": false}),
        }
    }
    let config = engines::ghost::current_m3u8_config();
    let runtime = engines::ghost::M3U8Runtime::new(config.install_folder.clone());
    let name_override = if name.trim().is_empty() {
        None
    } else {
        Some(name)
    };
    match engines::ghost::parse_m3u8_options(&options, &config, &runtime, name_override) {
        Ok(mut task) => {
            if let Some(raw) = existing_options {
                if !raw.trim().is_empty() {
                    if let Ok(value) = serde_json::from_str::<Value>(raw) {
                        engines::ghost::apply_m3u8_options(&mut task, &value);
                    }
                }
            }
            let mut payload = json!({
                "success": true,
                "matched": true,
                "name": task.name,
                "isLive": task.is_live,
                "duration": task.duration,
                "fileSize": task.file_size,
                "draft": engines::ghost::m3u8_draft_fields(&task),
                "edit": engines::ghost::m3u8_edit_fields(&task),
            });
            if let Some(task_id) = task_id {
                payload["taskId"] = json!(task_id);
            }
            payload
        }
        Err(error) => json!({
            "success": false,
            "matched": true,
            "message": error.to_string(),
        }),
    }
}

fn inspect_ghost_m3u8(url: &str, dir: &str, name: &str) -> Value {
    inspect_ghost_m3u8_with(url, dir, name, 8, HashMap::new(), None, None)
}

fn begin_m3u8_inspect<F>(job: F) -> Value
where
    F: FnOnce() -> Value + Send + 'static,
{
    let id = {
        let mut state = match m3u8_inspect_slot().lock() {
            Ok(state) => state,
            Err(_) => return json!({"success": false, "message": "解析状态不可用"}),
        };
        state.id = state.id.wrapping_add(1).max(1);
        state.running = true;
        state.result = None;
        state.id
    };
    thread::spawn(move || {
        let result = job();
        if let Ok(mut state) = m3u8_inspect_slot().lock() {
            if state.id == id {
                state.running = false;
                state.result = Some(result);
            }
        }
    });
    json!({"success": true, "id": id})
}

/// 解析 M3U8/DASH/Vimeo 链接并返回草稿选项（后台线程执行，避免阻塞 UI）。
#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_inspect_start(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
) -> *mut c_char {
    let url = cstr(url);
    let dir = cstr(dir);
    let name = cstr(name);
    let outcome = begin_m3u8_inspect(move || inspect_ghost_m3u8(&url, &dir, &name));
    to_c(outcome.to_string())
}

/// 对已有任务按其链接与已保存选项重新解析草稿（编辑已暂停任务的 M3U8 选项）。
#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_task_inspect_start(task_id: i64) -> *mut c_char {
    let eng = match engine() {
        Some(eng) => eng,
        None => return to_c(json!({"success": false, "message": "未初始化"}).to_string()),
    };
    let t = match eng.tasks.lock().unwrap().get(&task_id).cloned() {
        Some(t) => t,
        None => return to_c(json!({"success": false, "message": "任务不存在"}).to_string()),
    };
    if t.engine != "ghost" {
        return to_c(
            json!({"success": false, "message": "仅 Ghost 引擎任务支持 M3U8 选项"}).to_string(),
        );
    }
    let saved = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let headers: HashMap<String, String> = serde_json::from_str::<Value>(&saved)
        .ok()
        .and_then(|value| value.get("headers").and_then(|v| v.as_object()).cloned())
        .map(|map| {
            map.into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let url = t.url.clone();
    let dir = t.dir.clone();
    let name = t.name.clone();
    let conns = t.conns;
    let outcome = begin_m3u8_inspect(move || {
        inspect_ghost_m3u8_with(
            &url,
            &dir,
            &name,
            conns,
            headers,
            Some(saved.as_str()),
            Some(task_id),
        )
    });
    to_c(outcome.to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_task_options_get(task_id: i64) -> *mut c_char {
    let eng = match engine() {
        Some(eng) => eng,
        None => return to_c(json!({"success": false, "message": "未初始化"}).to_string()),
    };
    let t = match eng.tasks.lock().unwrap().get(&task_id).cloned() {
        Some(t) => t,
        None => return to_c(json!({"success": false, "message": "任务不存在"}).to_string()),
    };
    let raw = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let options = serde_json::from_str::<Value>(&raw)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}));
    to_c(json!({"success": true, "engine": t.engine, "options": options}).to_string())
}

/// 仅保存暂停/等待/失败任务的 M3U8 草稿选项，下一次继续下载时生效。
#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_task_options_set(
    task_id: i64,
    options_json: *const c_char,
) -> *mut c_char {
    let eng = match engine() {
        Some(eng) => eng,
        None => return to_c(json!({"success": false, "message": "未初始化"}).to_string()),
    };
    let t = match eng.tasks.lock().unwrap().get(&task_id).cloned() {
        Some(t) => t,
        None => return to_c(json!({"success": false, "message": "任务不存在"}).to_string()),
    };
    if t.engine != "ghost" {
        return to_c(
            json!({"success": false, "message": "仅 Ghost 引擎任务支持 M3U8 选项"}).to_string(),
        );
    }
    let status = t.status.load(Ordering::Relaxed);
    if status == 1 {
        return to_c(
            json!({"success": false, "message": "任务正在下载，请先暂停再编辑选项"}).to_string(),
        );
    }
    if status == 3 {
        return to_c(json!({"success": false, "message": "任务已完成，无需编辑选项"}).to_string());
    }
    if status != 0 && status != 2 && status != 4 {
        return to_c(
            json!({"success": false, "message": "当前任务状态不支持编辑选项"}).to_string(),
        );
    }
    let raw = cstr(options_json);
    let parsed: Value = match serde_json::from_str::<Value>(&raw) {
        Ok(value) if value.is_object() => value,
        _ => return to_c(json!({"success": false, "message": "选项格式错误"}).to_string()),
    };
    let allowed = [
        "headers",
        "selectVideo",
        "selectAudio",
        "recordLimit",
        "decryptionKeys",
        "decryptionKeyFile",
        "muxImports",
        "subtitleLanguages",
        "startTime",
        "endTime",
    ];
    let mut sanitized = serde_json::Map::new();
    if let Some(object) = parsed.as_object() {
        for key in allowed {
            if let Some(value) = object.get(key) {
                sanitized.insert(key.to_string(), value.clone());
            }
        }
    }
    let normalized = Value::Object(sanitized);
    let text = normalized.to_string();
    eng.set_task_options(task_id, &text);
    to_c(json!({"success": true, "options": normalized}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_inspect_poll() -> *mut c_char {
    let snapshot = match m3u8_inspect_slot().lock() {
        Ok(state) => state.clone(),
        Err(_) => {
            return to_c(json!({"success": false, "message": "解析状态不可用"}).to_string());
        }
    };
    to_c(
        json!({
            "success": true,
            "id": snapshot.id,
            "running": snapshot.running,
            "result": snapshot.result,
        })
        .to_string(),
    )
}

// ---------------- Ghost bili_pack 草稿解析与任务选项 FFI ----------------

#[derive(Clone)]
struct BiliInspectState {
    id: u64,
    running: bool,
    result: Option<Value>,
}

static BILI_INSPECT_STATE: OnceLock<Mutex<BiliInspectState>> = OnceLock::new();

fn bili_inspect_slot() -> &'static Mutex<BiliInspectState> {
    BILI_INSPECT_STATE.get_or_init(|| {
        Mutex::new(BiliInspectState {
            id: 0,
            running: false,
            result: None,
        })
    })
}

fn sanitize_bili_options(parsed: &Value) -> Value {
    let Some(object) = parsed.as_object() else {
        return json!({});
    };
    let root = object
        .get("bili")
        .and_then(Value::as_object)
        .unwrap_or(object);
    let scalar_keys = [
        "videoEnabled",
        "audioEnabled",
        "coverEnabled",
        "subtitleLanguages",
        "danmakuFormat",
        "videoQuality",
        "videoCodecid",
        "audioQuality",
        "baseName",
        "acceptQualities",
        "qualityLabels",
    ];
    let mut sanitized = serde_json::Map::new();
    for key in scalar_keys {
        if let Some(value) = root.get(key) {
            sanitized.insert(key.to_string(), value.clone());
        }
    }
    if let Some(pages) = root.get("pages").and_then(Value::as_array) {
        let cleaned: Vec<Value> = pages
            .iter()
            .filter_map(|entry| {
                let object = entry.as_object()?;
                let mut page = serde_json::Map::new();
                for key in [
                    "index",
                    "selected",
                    "episodeTitle",
                    "pagePart",
                    "startTime",
                    "endTime",
                ] {
                    if let Some(value) = object.get(key) {
                        page.insert(key.to_string(), value.clone());
                    }
                }
                Some(Value::Object(page))
            })
            .collect();
        sanitized.insert("pages".to_string(), Value::Array(cleaned));
    }
    Value::Object(sanitized)
}

fn inspect_ghost_bili_with(
    url: &str,
    dir: &str,
    name: &str,
    conns: u16,
    headers: HashMap<String, String>,
    existing_options: Option<&Value>,
    task_id: Option<i64>,
) -> Value {
    let profile = engines::profile_for("ghost");
    let options = engines::ghost::TaskOptions {
        url: url.to_string(),
        output_folder: PathBuf::from(dir),
        headers,
        client_profile: "auto".to_string(),
        user_agent: profile.user_agent.to_string(),
        source_user_agent: String::new(),
        subworker_count: conns.clamp(1, profile.max_conns),
        file: None,
    };
    let parser = engines::ghost::BilibiliParser::new();
    if !parser.match_options(&options) {
        return json!({"success": true, "matched": false});
    }
    match parser.parse_options(&options) {
        Ok(mut task) => {
            let mut has_saved_base_name = false;
            if let Some(existing) = existing_options {
                let bili = existing.get("bili").unwrap_or(existing);
                has_saved_base_name = bili
                    .get("baseName")
                    .and_then(Value::as_str)
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false);
                task.apply_options_json(bili);
            }
            if !has_saved_base_name && !name.trim().is_empty() {
                task.set_name(name);
            }
            let mut payload = json!({
                "success": true,
                "matched": true,
                "name": task.name,
                "fileSize": task.file_size,
                "draft": task.to_draft_json(),
                "edit": task.to_options_json(),
            });
            if let Some(task_id) = task_id {
                payload["taskId"] = json!(task_id);
            }
            payload
        }
        Err(error) => json!({
            "success": false,
            "matched": true,
            "message": error.to_string(),
        }),
    }
}

fn inspect_ghost_bili(url: &str, dir: &str, name: &str) -> Value {
    inspect_ghost_bili_with(url, dir, name, 8, HashMap::new(), None, None)
}

fn begin_bili_inspect<F>(job: F) -> Value
where
    F: FnOnce() -> Value + Send + 'static,
{
    let id = {
        let mut state = match bili_inspect_slot().lock() {
            Ok(state) => state,
            Err(_) => return json!({"success": false, "message": "解析状态不可用"}),
        };
        state.id = state.id.wrapping_add(1).max(1);
        state.running = true;
        state.result = None;
        state.id
    };
    thread::spawn(move || {
        let result = job();
        if let Ok(mut state) = bili_inspect_slot().lock() {
            if state.id == id {
                state.running = false;
                state.result = Some(result);
            }
        }
    });
    json!({"success": true, "id": id})
}

/// 解析 Bilibili 链接并返回草稿视图与可编辑选项（后台线程执行）。
#[no_mangle]
pub extern "C" fn qw_ghost_bili_inspect_start(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
) -> *mut c_char {
    let url = cstr(url);
    let dir = cstr(dir);
    let name = cstr(name);
    let outcome = begin_bili_inspect(move || inspect_ghost_bili(&url, &dir, &name));
    to_c(outcome.to_string())
}

/// 对已有 Bilibili 任务按已保存选项重新解析草稿。
#[no_mangle]
pub extern "C" fn qw_ghost_bili_task_inspect_start(task_id: i64) -> *mut c_char {
    let eng = match engine() {
        Some(eng) => eng,
        None => return to_c(json!({"success": false, "message": "未初始化"}).to_string()),
    };
    let t = match eng.tasks.lock().unwrap().get(&task_id).cloned() {
        Some(t) => t,
        None => return to_c(json!({"success": false, "message": "任务不存在"}).to_string()),
    };
    if t.engine != "ghost" {
        return to_c(
            json!({"success": false, "message": "仅 Ghost 引擎任务支持 Bilibili 选项"}).to_string(),
        );
    }
    let saved = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let saved_value = serde_json::from_str::<Value>(&saved).ok();
    let headers: HashMap<String, String> = saved_value
        .as_ref()
        .and_then(|value| value.get("headers"))
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let url = t.url.clone();
    let dir = t.dir.clone();
    let name = t.name.clone();
    let conns = t.conns;
    let outcome = begin_bili_inspect(move || {
        inspect_ghost_bili_with(
            &url,
            &dir,
            &name,
            conns,
            headers,
            saved_value.as_ref(),
            Some(task_id),
        )
    });
    to_c(outcome.to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_bili_task_options_get(task_id: i64) -> *mut c_char {
    let eng = match engine() {
        Some(eng) => eng,
        None => return to_c(json!({"success": false, "message": "未初始化"}).to_string()),
    };
    let t = match eng.tasks.lock().unwrap().get(&task_id).cloned() {
        Some(t) => t,
        None => return to_c(json!({"success": false, "message": "任务不存在"}).to_string()),
    };
    let raw = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let options = serde_json::from_str::<Value>(&raw)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}));
    let bili = options.get("bili").cloned().unwrap_or_else(|| json!({}));
    to_c(json!({"success": true, "engine": t.engine, "options": options, "bili": bili}).to_string())
}

/// 仅保存等待/暂停/失败/已停止任务的 Bilibili 草稿选项，下一次继续下载时生效。
#[no_mangle]
pub extern "C" fn qw_ghost_bili_task_options_set(
    task_id: i64,
    options_json: *const c_char,
) -> *mut c_char {
    let eng = match engine() {
        Some(eng) => eng,
        None => return to_c(json!({"success": false, "message": "未初始化"}).to_string()),
    };
    let t = match eng.tasks.lock().unwrap().get(&task_id).cloned() {
        Some(t) => t,
        None => return to_c(json!({"success": false, "message": "任务不存在"}).to_string()),
    };
    if t.engine != "ghost" {
        return to_c(
            json!({"success": false, "message": "仅 Ghost 引擎任务支持 Bilibili 选项"}).to_string(),
        );
    }
    let status = t.status.load(Ordering::Relaxed);
    if status == 1 {
        return to_c(
            json!({"success": false, "message": "任务正在下载，请先暂停再编辑选项"}).to_string(),
        );
    }
    if status == 3 {
        return to_c(json!({"success": false, "message": "任务已完成，无需编辑选项"}).to_string());
    }
    if status != 0 && status != 2 && status != 4 && status != 5 {
        return to_c(
            json!({"success": false, "message": "当前任务状态不支持编辑选项"}).to_string(),
        );
    }
    let raw = cstr(options_json);
    let parsed: Value = match serde_json::from_str::<Value>(&raw) {
        Ok(value) if value.is_object() => value,
        _ => return to_c(json!({"success": false, "message": "选项格式错误"}).to_string()),
    };
    let normalized = sanitize_bili_options(&parsed);
    let mut merged = t
        .options
        .lock()
        .ok()
        .and_then(|value| serde_json::from_str::<Value>(&value).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    merged.insert("bili".to_string(), normalized.clone());
    let merged_value = Value::Object(merged);
    eng.set_task_options(task_id, &merged_value.to_string());
    to_c(json!({"success": true, "options": normalized, "bili": normalized}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_bili_inspect_poll() -> *mut c_char {
    let snapshot = match bili_inspect_slot().lock() {
        Ok(state) => state.clone(),
        Err(_) => {
            return to_c(json!({"success": false, "message": "解析状态不可用"}).to_string());
        }
    };
    to_c(
        json!({
            "success": true,
            "id": snapshot.id,
            "running": snapshot.running,
            "result": snapshot.result,
        })
        .to_string(),
    )
}

/// 带 m3u8 草稿选项创建 Ghost 任务并立即启动。
#[no_mangle]
pub extern "C" fn qw_add_ghost_m3u8_task(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    conns: c_int,
    options_json: *const c_char,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let u = cstr(url);
    let d = cstr(dir);
    let mut n = cstr(name);
    if n.trim().is_empty() {
        n = sanitize_name(&u);
    }
    let options = cstr(options_json);
    let id = e.add(&u, &d, &n, conns.max(1).min(1024) as u16, "http", "ghost");
    if !options.trim().is_empty() {
        e.set_task_options(id, &options);
    }
    e.start(id);
    to_c(json!({"ok": true, "id": id, "engine": "ghost"}).to_string())
}

/// 对应 `qw_add_ghost_m3u8_task` + `Engine::add_queued`：M3U8 任务也遵守队列启动与并发。
#[no_mangle]
pub extern "C" fn qw_add_ghost_m3u8_task_queued(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    conns: c_int,
    options_json: *const c_char,
    queue_id: i64,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let u = cstr(url);
    let d = cstr(dir);
    let mut n = cstr(name);
    if n.trim().is_empty() {
        n = sanitize_name(&u);
    }
    let options = cstr(options_json);
    match e.add_queued(
        &u,
        &d,
        &n,
        conns.max(1).min(1024) as u16,
        "http",
        "ghost",
        queue_id,
    ) {
        Ok(id) => {
            if !options.trim().is_empty() {
                e.set_task_options(id, &options);
            }
            to_c(json!({"ok": true, "id": id, "engine": "ghost", "queueId": queue_id}).to_string())
        }
        Err(error) => to_c(json!({"ok": false, "error": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_bittorrent_config_get() -> *mut c_char {
    let config = engines::ghost::current_bittorrent_config();
    to_c(json!({"success": true, "config": config}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_bittorrent_config_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_bittorrent_config_json(&text) {
        Ok(config) => match engines::ghost::update_bittorrent_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_ed2k_config_get() -> *mut c_char {
    let config = engines::ghost::current_ed2k_config();
    to_c(json!({"success": true, "config": config}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_ed2k_config_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_ed2k_config_json(&text) {
        Ok(config) => match engines::ghost::update_ed2k_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_yt_dlp_config_get() -> *mut c_char {
    let config = engines::ghost::current_yt_dlp_config();
    to_c(json!({"success": true, "config": config}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_yt_dlp_config_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_yt_dlp_config_json(&text) {
        Ok(config) => match engines::ghost::update_yt_dlp_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_config_get() -> *mut c_char {
    let config = engines::ghost::current_m3u8_config();
    to_c(json!({"success": true, "config": config}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_config_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_config_json(&text) {
        Ok(config) => match engines::ghost::update_m3u8_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_parser_chain_config_get() -> *mut c_char {
    let config = engines::ghost::current_parser_chain_config();
    to_c(json!({"success": true, "config": config}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_parser_chain_config_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_parser_chain_config_json(&text) {
        Ok(config) => match engines::ghost::update_parser_chain_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_identity_presets_get() -> *mut c_char {
    let presets = engines::ghost::current_identity_presets();
    to_c(json!({"success": true, "presets": presets}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_identity_presets_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_identity_presets_json(&text) {
        Ok(presets) => match engines::ghost::update_identity_presets(presets) {
            Ok(saved) => to_c(json!({"success": true, "presets": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_headers_presets_get() -> *mut c_char {
    let config = engines::ghost::current_headers_presets_config();
    to_c(
        json!({
            "success": true,
            "presets": config.presets,
            "currentIndex": config.current_index,
        })
        .to_string(),
    )
}

#[no_mangle]
pub extern "C" fn qw_ghost_headers_presets_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_headers_presets_json(&text) {
        Ok(config) => match engines::ghost::update_headers_presets_config(config) {
            Ok(saved) => to_c(
                json!({
                    "success": true,
                    "presets": saved.presets,
                    "currentIndex": saved.current_index,
                })
                .to_string(),
            ),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_task_checksum_start(id: i64, algorithm: *const c_char) -> *mut c_char {
    let algorithm = cstr(algorithm);
    let Some(eng) = engine() else {
        return to_c(json!({"success": false, "message": "引擎尚未初始化"}).to_string());
    };
    match eng.start_checksum(id, &algorithm) {
        Ok(()) => to_c(json!({"success": true}).to_string()),
        Err(message) => to_c(json!({"success": false, "message": message}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_task_checksum_cancel(id: i64) -> *mut c_char {
    if let Some(eng) = engine() {
        eng.cancel_checksum(id);
    }
    to_c(json!({"success": true}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_task_checksum_status(id: i64) -> *mut c_char {
    let Some(eng) = engine() else {
        return to_c(json!({"success": false, "message": "引擎尚未初始化"}).to_string());
    };
    to_c(eng.checksum_status(id).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_general_config_get() -> *mut c_char {
    let config = engines::ghost::current_general_config();
    to_c(json!({"success": true, "config": config}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_general_config_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_general_config_json(&text) {
        Ok(config) => match engines::ghost::update_general_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_category_config_get() -> *mut c_char {
    let config = engines::ghost::current_category_config();
    to_c(json!({"success": true, "config": config}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_category_config_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_category_config_json(&text) {
        Ok(config) => match engines::ghost::update_category_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_bili_config_get() -> *mut c_char {
    let config = engines::ghost::current_bili_config();
    to_c(json!({"success": true, "config": config}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_bili_config_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::ghost::parse_bili_config_json(&text) {
        Ok(config) => match engines::ghost::update_bili_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_runtime_status() -> *mut c_char {
    let mut payload = m3u8_runtime_payload();
    if let Some(object) = payload.as_object_mut() {
        object.insert("success".into(), Value::Bool(true));
    }
    to_c(payload.to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_install() -> *mut c_char {
    {
        let mut state = match m3u8_install_slot().lock() {
            Ok(state) => state,
            Err(_) => {
                return to_c(json!({"success": false, "message": "安装状态不可用"}).to_string())
            }
        };
        if state.running {
            return to_c(
                json!({"success": false, "message": "N_m3u8DL-RE 正在安装中"}).to_string(),
            );
        }
        *state = M3U8InstallState {
            running: true,
            progress: 0.0,
            finished: false,
            ok: None,
            message: "正在获取最新版本...".to_string(),
        };
    }
    thread::spawn(|| {
        let config = engines::ghost::current_m3u8_config();
        let runtime = engines::ghost::M3U8Runtime::new(config.install_folder);
        let mut on_progress = |progress: f64| {
            if let Ok(mut state) = m3u8_install_slot().lock() {
                state.progress = progress.clamp(0.0, 100.0);
                state.message = format!("正在下载安装包 {:.0}%", state.progress);
            }
        };
        let result = runtime.install("", &mut on_progress);
        if let Ok(mut state) = m3u8_install_slot().lock() {
            state.running = false;
            state.finished = true;
            match result {
                Ok(()) => {
                    state.progress = 100.0;
                    state.ok = Some(true);
                    state.message = "N_m3u8DL-RE 安装完成".to_string();
                }
                Err(error) => {
                    state.ok = Some(false);
                    state.message = format!("安装失败：{error}");
                }
            }
        }
    });
    to_c(json!({"success": true, "running": true}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_m3u8_install_status() -> *mut c_char {
    let snapshot = m3u8_install_slot()
        .lock()
        .map(|state| state.clone())
        .unwrap_or_default();
    let runtime = m3u8_runtime_payload();
    to_c(
        json!({
            "success": true,
            "running": snapshot.running,
            "progress": snapshot.progress,
            "finished": snapshot.finished,
            "ok": snapshot.ok,
            "message": snapshot.message,
            "installed": runtime.get("installed").cloned().unwrap_or(Value::Bool(false)),
            "path": runtime.get("path").cloned().unwrap_or(Value::String(String::new())),
        })
        .to_string(),
    )
}

// ---------------- JDownloader FFmpegSetup JsonConfig FFI ----------------

static JD_FFMPEG_SETUP_PATH: OnceLock<PathBuf> = OnceLock::new();
static JD_FFMPEG_SETUP_STORE: OnceLock<Mutex<Option<Arc<engines::jdownloader::FfmpegSetupStore>>>> =
    OnceLock::new();

fn jdownloader_ffmpeg_setup_set_store_path(path: PathBuf) {
    let _ = JD_FFMPEG_SETUP_PATH.set(path);
}

fn jdownloader_ffmpeg_setup_store() -> Result<Arc<engines::jdownloader::FfmpegSetupStore>, String> {
    let slot = JD_FFMPEG_SETUP_STORE.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(store) = guard.as_ref() {
        return Ok(store.clone());
    }
    let path = JD_FFMPEG_SETUP_PATH
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("jdownloader_ffmpeg_setup.json"));
    let store = engines::jdownloader::FfmpegSetupStore::open(path)?;
    *guard = Some(store.clone());
    Ok(store)
}

fn jdownloader_ffmpeg_setup_payload(store: &engines::jdownloader::FfmpegSetupStore) -> Value {
    let config = store.get_config();
    let binary_path = config.binary_path.clone();
    let binary_path_probe = config.binary_path_probe.clone();
    let resolved_ffmpeg = config
        .get_binary_path()
        .and_then(|path| engines::jdownloader::resolve_binary_full_path(&path, None));
    let resolved_ffprobe = config
        .get_binary_path_probe()
        .and_then(|path| engines::jdownloader::resolve_binary_full_path(&path, None));
    json!({
        "success": true,
        "config": config,
        "binaryPath": binary_path,
        "binaryPathProbe": binary_path_probe,
        "resolvedFfmpeg": resolved_ffmpeg,
        "resolvedFfprobe": resolved_ffprobe,
        "configPath": store.config_path().to_string_lossy().to_string(),
    })
}

#[no_mangle]
pub extern "C" fn qw_jdownloader_ffmpeg_setup_get() -> *mut c_char {
    match jdownloader_ffmpeg_setup_store() {
        Ok(store) => to_c(jdownloader_ffmpeg_setup_payload(&store).to_string()),
        Err(error) => to_c(json!({"success": false, "message": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_jdownloader_ffmpeg_setup_set(raw: *const c_char) -> *mut c_char {
    let text = cstr(raw);
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return to_c(json!({"success": false, "message": "配置格式错误"}).to_string());
    };
    let store = match jdownloader_ffmpeg_setup_store() {
        Ok(store) => store,
        Err(error) => return to_c(json!({"success": false, "message": error}).to_string()),
    };
    if let Some(value) = value.get("binaryPath") {
        let path = value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if let Err(error) = store.set_binary_path(path) {
            return to_c(
                json!({
                    "success": false,
                    "message": format!("ffmpeg 路径无效：{error}"),
                })
                .to_string(),
            );
        }
    }
    if let Some(value) = value.get("binaryPathProbe") {
        let path = value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if let Err(error) = store.set_binary_path_probe(path) {
            return to_c(
                json!({
                    "success": false,
                    "message": format!("ffprobe 路径无效：{error}"),
                })
                .to_string(),
            );
        }
    }
    to_c(jdownloader_ffmpeg_setup_payload(&store).to_string())
}

#[no_mangle]
pub extern "C" fn qw_motrix_settings_get() -> *mut c_char {
    let settings = engines::motrix::settings_store::load_motrix_settings();
    to_c(json!({"success": true, "settings": settings}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_motrix_settings_set(raw: *const c_char) -> *mut c_char {
    let text = cstr(raw);
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return to_c(json!({"success": false, "message": "Motrix 设置格式错误"}).to_string());
    };
    match engines::motrix::settings_store::apply_motrix_settings_patch(&value).and_then(
        |settings| {
            engines::motrix::settings_store::save_motrix_settings(&settings)?;
            Ok(settings)
        },
    ) {
        Ok(settings) => to_c(json!({"success": true, "settings": settings}).to_string()),
        Err(error) => to_c(json!({"success": false, "message": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_motrix_tracker_settings_get() -> *mut c_char {
    let settings = engines::motrix::tracker_host::load_tracker_settings();
    to_c(json!({"success": true, "settings": settings}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_motrix_tracker_settings_set(raw: *const c_char) -> *mut c_char {
    let text = cstr(raw);
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return to_c(json!({"success": false, "message": "Motrix tracker 设置格式错误"}).to_string());
    };
    match engines::motrix::tracker_host::apply_tracker_settings_patch(&value) {
        Ok(settings) => {
            if let Some(e) = engine() {
                engines::motrix::tracker_host::ensure_started(e);
            }
            to_c(json!({"success": true, "settings": settings}).to_string())
        }
        Err(error) => to_c(json!({"success": false, "message": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_motrix_tracker_state_get() -> *mut c_char {
    if let Some(e) = engine() {
        engines::motrix::tracker_host::ensure_started(e);
    }
    to_c(engines::motrix::tracker_host::tracker_status_json().to_string())
}

#[no_mangle]
pub extern "C" fn qw_motrix_tracker_sync_now() -> *mut c_char {
    if let Some(e) = engine() {
        engines::motrix::tracker_host::ensure_started(e);
    }
    engines::motrix::tracker_host::request_sync_now();
    to_c(json!({"success": true, "queued": true}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_motrix_tracker_recover() -> *mut c_char {
    if let Some(e) = engine() {
        engines::motrix::tracker_host::ensure_started(e);
    }
    engines::motrix::tracker_host::request_recovery();
    to_c(json!({"success": true, "queued": true}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_motrix_task_tracker_state_get(task_id: i64) -> *mut c_char {
    let Some(e) = engine() else {
        return to_c(json!({"success": false, "message": "未初始化"}).to_string());
    };
    let result = (|| -> Result<Value, String> {
        let db = e.db.lock().map_err(|_| "任务数据库不可用".to_string())?;
        let repository = engines::motrix::task_tracker::TaskTrackerRepository::new(&db);
        repository.ensure_schema()?;
        let state = repository.get(&task_id.to_string())?;
        Ok(json!({"success": true, "state": state}))
    })();
    match result {
        Ok(value) => to_c(value.to_string()),
        Err(error) => to_c(json!({"success": false, "message": error}).to_string()),
    }
}

fn motrix_task_tracker_runtime(
    operation: impl FnOnce(
        Arc<Engine>,
        Arc<engines::motrix::aria2_adapter::Aria2Adapter>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>>>>,
) -> Result<Value, String> {
    let Some(e) = engine() else {
        return Err("未初始化".into());
    };
    let settings = engines::motrix::settings_store::load_motrix_settings();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async move {
        let adapter = engines::motrix::aria2_adapter::connect_motrix_adapter(
            settings.rpc_port,
            &settings.rpc_secret,
        )
        .await?;
        let result = operation(e.clone(), adapter.clone()).await;
        let _ = adapter.dispose();
        result
    })
}

#[no_mangle]
pub extern "C" fn qw_motrix_task_tracker_plan(task_id: i64, gid: *const c_char) -> *mut c_char {
    let gid = cstr(gid);
    if gid.trim().is_empty() {
        return to_c(json!({"success": false, "message": "缺少 aria2 GID"}).to_string());
    }
    use engines::motrix::task_tracker_service::TaskTrackerService;
    let result = motrix_task_tracker_runtime(|engine, adapter| {
        let gid = gid.clone();
        Box::pin(async move {
            let service = TaskTrackerService::with_host_selection(engine, adapter);
            service
                .plan(&task_id.to_string(), &gid)
                .await
                .map(|plan| json!({"plan": plan}))
        })
    });
    match result {
        Ok(value) => {
            let mut payload = json!({"success": true});
            if let (Some(obj), Some(extra)) = (payload.as_object_mut(), value.as_object()) {
                for (k, v) in extra {
                    obj.insert(k.clone(), v.clone());
                }
            }
            to_c(payload.to_string())
        }
        Err(error) => to_c(json!({"success": false, "message": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_motrix_task_tracker_apply(
    task_id: i64,
    gid: *const c_char,
    fingerprint: *const c_char,
) -> *mut c_char {
    let gid = cstr(gid);
    let fingerprint = cstr(fingerprint);
    use engines::motrix::task_tracker_service::TaskTrackerService;
    let result = motrix_task_tracker_runtime(|engine, adapter| {
        let gid = gid.clone();
        let fingerprint = fingerprint.clone();
        Box::pin(async move {
            let service = TaskTrackerService::with_host_selection(engine, adapter);
            service
                .apply(&task_id.to_string(), &gid, &fingerprint)
                .await
                .map(|_| json!({}))
        })
    });
    match result {
        Ok(_) => to_c(json!({"success": true}).to_string()),
        Err(error) => to_c(json!({"success": false, "message": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_motrix_task_tracker_edit(
    task_id: i64,
    gid: *const c_char,
    urls_json: *const c_char,
) -> *mut c_char {
    let gid = cstr(gid);
    let urls_text = cstr(urls_json);
    let Ok(urls) = serde_json::from_str::<Vec<String>>(&urls_text) else {
        return to_c(json!({"success": false, "message": "tracker 列表格式错误"}).to_string());
    };
    use engines::motrix::task_tracker_service::TaskTrackerService;
    let result = motrix_task_tracker_runtime(|engine, adapter| {
        let gid = gid.clone();
        let urls = urls.clone();
        Box::pin(async move {
            let service = TaskTrackerService::with_host_selection(engine, adapter);
            service
                .edit(&task_id.to_string(), &gid, &urls)
                .await
                .map(|_| json!({}))
        })
    });
    match result {
        Ok(_) => to_c(json!({"success": true}).to_string()),
        Err(error) => to_c(json!({"success": false, "message": error}).to_string()),
    }
}

// ---------------- Ghost ffmpeg_pack 运行时安装 FFI ----------------

type FFmpegInstallState = M3U8InstallState;
static FFMPEG_INSTALL_STATE: OnceLock<Mutex<FFmpegInstallState>> = OnceLock::new();

fn ffmpeg_install_slot() -> &'static Mutex<FFmpegInstallState> {
    FFMPEG_INSTALL_STATE.get_or_init(|| Mutex::new(FFmpegInstallState::default()))
}

#[no_mangle]
pub extern "C" fn qw_ghost_ffmpeg_config_get() -> *mut c_char {
    let payload = json!({
        "success": true,
        "config": engines::ghost::current_ffmpeg_config(),
    });
    to_c(payload.to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_ffmpeg_config_set(raw: *const c_char) -> *mut c_char {
    let text = cstr(raw);
    match serde_json::from_str::<engines::ghost::FFmpegConfig>(&text) {
        Ok(config) => match engines::ghost::update_ffmpeg_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

fn ffmpeg_runtime_payload() -> Value {
    let runtime = engines::ghost::FFmpegRuntime::default();
    let path = runtime.path();
    json!({
        "installed": !path.trim().is_empty(),
        "path": path,
        "ffprobe_path": runtime.ffprobe_path(),
        "version": if path.trim().is_empty() { String::new() } else { runtime.probe_version() },
        "install_folder": runtime.install_folder.to_string_lossy().to_string(),
    })
}

#[no_mangle]
pub extern "C" fn qw_ghost_ffmpeg_runtime_status() -> *mut c_char {
    let mut payload = ffmpeg_runtime_payload();
    if let Some(object) = payload.as_object_mut() {
        object.insert("success".into(), Value::Bool(true));
    }
    to_c(payload.to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_ffmpeg_install() -> *mut c_char {
    {
        let mut state = match ffmpeg_install_slot().lock() {
            Ok(state) => state,
            Err(_) => {
                return to_c(json!({"success": false, "message": "安装状态不可用"}).to_string())
            }
        };
        if state.running {
            return to_c(json!({"success": false, "message": "FFmpeg 正在安装中"}).to_string());
        }
        *state = M3U8InstallState {
            running: true,
            progress: 0.0,
            finished: false,
            ok: None,
            message: "正在获取最新版本...".to_string(),
        };
    }
    thread::spawn(|| {
        let runtime = engines::ghost::FFmpegRuntime::default();
        let mut on_progress = |progress: f64| {
            if let Ok(mut state) = ffmpeg_install_slot().lock() {
                state.progress = progress.clamp(0.0, 100.0);
                state.message = format!("正在下载安装包 {:.0}%", state.progress);
            }
        };
        let result = runtime.install("", &mut on_progress);
        if let Ok(mut state) = ffmpeg_install_slot().lock() {
            state.running = false;
            state.finished = true;
            match result {
                Ok(()) => {
                    state.progress = 100.0;
                    state.ok = Some(true);
                    state.message = "FFmpeg 安装完成".to_string();
                }
                Err(error) => {
                    state.ok = Some(false);
                    state.message = format!("安装失败：{error}");
                }
            }
        }
    });
    to_c(json!({"success": true, "running": true}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_ghost_ffmpeg_install_status() -> *mut c_char {
    let snapshot = ffmpeg_install_slot()
        .lock()
        .map(|state| state.clone())
        .unwrap_or_default();
    let runtime = ffmpeg_runtime_payload();
    to_c(
        json!({
            "success": true,
            "running": snapshot.running,
            "progress": snapshot.progress,
            "finished": snapshot.finished,
            "ok": snapshot.ok,
            "message": snapshot.message,
            "installed": runtime.get("installed").cloned().unwrap_or(Value::Bool(false)),
            "path": runtime.get("path").cloned().unwrap_or(Value::String(String::new())),
            "version": runtime.get("version").cloned().unwrap_or(Value::String(String::new())),
        })
        .to_string(),
    )
}

fn start_api(e: Arc<Engine>) {
    thread::spawn(move || {
        let server = match tiny_http::Server::http("127.0.0.1:18765") {
            Ok(s) => s,
            Err(_) => return,
        };
        for req in server.incoming_requests() {
            let url = req.url().to_string();
            let method = req.method().as_str().to_string();
            let resp = if url.starts_with("/api/tasks") && method == "GET" {
                e.list().to_string()
            } else if url.starts_with("/api/add") {
                let q = url.split('?').nth(1).unwrap_or("");
                let mut u = String::new();
                let mut d = String::new();
                let mut n = String::new();
                let mut conns = 8i64;
                let mut kind = "http".to_string();
                let mut engine = "builtin".to_string();
                for kv in q.split('&') {
                    let mut it = kv.splitn(2, '=');
                    let k = it.next().unwrap_or("");
                    let v = it.next().unwrap_or("");
                    let v = urldecode(v);
                    match k {
                        "url" => u = v,
                        "dir" => d = v,
                        "name" => n = v,
                        "conns" => conns = v.parse().unwrap_or(8),
                        "kind" => kind = v,
                        "engine" => engine = v,
                        _ => {}
                    }
                }
                let engine = engines::profile_for(&engine).id.to_string();
                let id = e.add(&u, &d, &n, conns.max(1).min(1024) as u16, &kind, &engine);
                e.start(id);
                json!({"ok":true,"id":id,"engine":engine}).to_string()
            } else if url.starts_with("/api/pause") {
                let id = query_id(&url);
                e.pause(id);
                json!({"ok":true}).to_string()
            } else if url.starts_with("/api/resume") {
                let id = query_id(&url);
                e.resume(id);
                json!({"ok":true}).to_string()
            } else if url.starts_with("/api/remove") {
                let id = query_id(&url);
                e.remove(id);
                json!({"ok":true}).to_string()
            } else {
                json!({"ok":false,"error":"not found"}).to_string()
            };
            let _ = req.respond(
                tiny_http::Response::from_string(resp).with_header(
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .unwrap(),
                ),
            );
        }
    });
}

fn query_id(url: &str) -> i64 {
    url.split('?')
        .nth(1)
        .unwrap_or("")
        .split('&')
        .find_map(|kv| kv.strip_prefix("id="))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

fn urldecode(s: &str) -> String {
    // 必须按字节解码后再转 UTF-8：扩展传来的中文文件名是 %E4%B8%AD 这种，
    // 逐字符转 char 会变成乱码（每个字节被当成一个 Latin-1 字符）。
    let mut out: Vec<u8> = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

// ---------------- IDM 兼容层（M）FFI ----------------

static IDM_CLIPBOARD_MONITOR: OnceLock<Mutex<engines::idm::ClipboardMonitor>> = OnceLock::new();

fn idm_clipboard_slot() -> &'static Mutex<engines::idm::ClipboardMonitor> {
    IDM_CLIPBOARD_MONITOR.get_or_init(|| Mutex::new(engines::idm::ClipboardMonitor::new()))
}

fn idm_default_dir(e: &Engine) -> String {
    let config = engines::idm::current_idm_config();
    if config.default_folder.trim().is_empty() {
        e.dir.clone()
    } else {
        config.default_folder.trim().to_string()
    }
}

fn idm_queue_id_by_name(e: &Arc<Engine>, name: &str) -> Option<i64> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let queues = e.queues.lock().unwrap_or_else(|err| err.into_inner());
    queues
        .get_all()
        .iter()
        .find(|runtime| runtime.queue.model.name.eq_ignore_ascii_case(name))
        .map(|runtime| runtime.queue.model.id)
}

fn idm_ensure_queue(e: &Arc<Engine>, name: &str) -> Result<i64, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("队列名称不能为空".into());
    }
    if let Some(id) = idm_queue_id_by_name(e, trimmed) {
        return Ok(id);
    }
    e.add_queue(trimmed)
}

/// 添加一个 IDM 兼容任务（浏览器/CLI/EF2/剪贴板/手动共用）。
fn idm_add_spec(
    e: &Arc<Engine>,
    spec: &engines::idm::IdmTaskSpec,
    default_dir: &str,
    conns: Option<u16>,
    start: bool,
    force_queue: Option<i64>,
) -> Value {
    let config = engines::idm::current_idm_config();
    let mut spec = spec.clone().normalized();
    if !spec.is_valid() {
        return json!({"ok": false, "error": "不支持的下载链接协议"});
    }
    let mut dir = spec.directory.clone();
    if dir.trim().is_empty() {
        dir = default_dir.trim().to_string();
    }
    let mut name = spec.filename.clone();
    if name.trim().is_empty() {
        name = sanitize_name(&spec.url);
    }
    if name.trim().is_empty() {
        name = "download".into();
    }
    // 选项里保存解析后的基准目录与文件名，导出 .ef2 再导入时不会叠分类子目录。
    spec.directory = dir.clone();
    spec.filename = name.clone();
    let effective_conns = conns
        .unwrap_or(config.max_connections)
        .clamp(1, config.max_connections.max(1));
    let options = spec.options_json();
    let queue_id = match force_queue {
        Some(id) => Some(id),
        None if !spec.queue.is_empty() => match idm_ensure_queue(e, &spec.queue) {
            Ok(id) => Some(id),
            Err(error) => return json!({"ok": false, "error": error}),
        },
        None => None,
    };
    let added = match queue_id {
        Some(queue_id) => e.add_queued(
            &spec.url,
            &dir,
            &name,
            effective_conns,
            "http",
            "idm",
            queue_id,
        ),
        None => Ok(e.add(&spec.url, &dir, &name, effective_conns, "http", "idm")),
    };
    let id = match added {
        Ok(id) => id,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    e.set_task_options(id, &options);
    if queue_id.is_none() && start {
        e.start(id);
    }
    if let Some(queue_id) = queue_id {
        if start && config.queue_scheduler_enabled {
            let _ = e.queue_start(queue_id);
        } else if start {
            e.start(id);
        }
    }
    json!({
        "ok": true,
        "id": id,
        "engine": "idm",
        "url": spec.url,
        "name": name,
        "dir": dir,
        "conns": effective_conns,
        "queueId": queue_id,
        "started": start && (queue_id.is_none() || config.queue_scheduler_enabled),
    })
}

fn idm_fetch_html(url: &str) -> Option<String> {
    let config = engines::idm::current_idm_config();
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::limited(6))
        .user_agent(config.user_agent)
        .build()
        .ok()?;
    let response = client
        .get(url)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Encoding", "identity")
        .send()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    response
        .take(4 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).to_string())
}

fn idm_add_specs(
    e: &Arc<Engine>,
    specs: &[engines::idm::IdmTaskSpec],
    default_dir: &str,
    conns: Option<u16>,
    start: bool,
) -> (Vec<Value>, Vec<i64>) {
    let mut results = Vec::new();
    let mut ids = Vec::new();
    for spec in specs {
        let value = idm_add_spec(e, spec, default_dir, conns, start, None);
        if let Some(id) = value.get("id").and_then(Value::as_i64) {
            ids.push(id);
        }
        results.push(value);
    }
    (results, ids)
}

#[no_mangle]
pub extern "C" fn qw_idm_config_get() -> *mut c_char {
    let config = engines::idm::current_idm_config();
    to_c(json!({"success": true, "config": config}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_idm_config_set(payload: *const c_char) -> *mut c_char {
    let text = cstr(payload);
    match engines::idm::parse_idm_config_json(&text) {
        Ok(config) => match engines::idm::update_idm_config(config) {
            Ok(saved) => to_c(json!({"success": true, "config": saved}).to_string()),
            Err(error) => to_c(
                json!({"success": false, "message": format!("保存配置失败：{error}")}).to_string(),
            ),
        },
        Err(error) => {
            to_c(json!({"success": false, "message": format!("配置格式错误：{error}")}).to_string())
        }
    }
}

#[no_mangle]
pub extern "C" fn qw_idm_compat_info() -> *mut c_char {
    let config = engines::idm::current_idm_config();
    to_c(
        json!({
            "success": true,
            "version": engines::idm::IDM_COMPAT_VERSION,
            "nativeHostName": config.native_host_name,
            "capabilities": [
                "ef2", "cli", "browser", "nativeMessaging", "siteGrabber",
                "clipboard", "categories", "queues", "multiConnection", "resume"
            ],
        })
        .to_string(),
    )
}

#[no_mangle]
pub extern "C" fn qw_idm_add_task(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    conns: c_int,
    kind: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let raw_options = cstr(options_json);
    let mut spec = engines::idm::parse_idm_task_options(&raw_options).unwrap_or_default();
    let url_text = cstr(url);
    if !url_text.trim().is_empty() {
        spec.url = url_text;
    }
    let dir_text = cstr(dir);
    if !dir_text.trim().is_empty() {
        spec.directory = dir_text;
    }
    let name_text = cstr(name);
    if !name_text.trim().is_empty() {
        spec.filename = name_text;
    }
    let _kind = cstr(kind);
    let default_dir = idm_default_dir(&e);
    let conns = if conns > 0 { Some(conns as u16) } else { None };
    let result = idm_add_spec(&e, &spec, &default_dir, conns, true, None);
    to_c(result.to_string())
}

#[no_mangle]
pub extern "C" fn qw_idm_add_task_queued(
    url: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    conns: c_int,
    kind: *const c_char,
    options_json: *const c_char,
    queue_id: i64,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let raw_options = cstr(options_json);
    let mut spec = engines::idm::parse_idm_task_options(&raw_options).unwrap_or_default();
    let url_text = cstr(url);
    if !url_text.trim().is_empty() {
        spec.url = url_text;
    }
    let dir_text = cstr(dir);
    if !dir_text.trim().is_empty() {
        spec.directory = dir_text;
    }
    let name_text = cstr(name);
    if !name_text.trim().is_empty() {
        spec.filename = name_text;
    }
    let _kind = cstr(kind);
    let default_dir = idm_default_dir(&e);
    let conns = if conns > 0 { Some(conns as u16) } else { None };
    let result = idm_add_spec(&e, &spec, &default_dir, conns, false, Some(queue_id));
    to_c(result.to_string())
}

#[no_mangle]
pub extern "C" fn qw_idm_cli_preview(command: *const c_char) -> *mut c_char {
    let command = cstr(command);
    match engines::idm::parse_idm_command_line_string(&command) {
        Ok(parsed) => to_c(json!({"ok": true, "command": parsed.to_value()}).to_string()),
        Err(error) => to_c(json!({"ok": false, "error": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_idm_cli(command: *const c_char) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let command = cstr(command);
    let parsed = match engines::idm::parse_idm_command_line_string(&command) {
        Ok(parsed) => parsed,
        Err(error) => return to_c(json!({"ok": false, "error": error}).to_string()),
    };
    let default_dir = idm_default_dir(&e);
    let start = !parsed.add_only;
    let result = idm_add_spec(&e, &parsed.spec, &default_dir, None, start, None);
    let mut response = result;
    if let Some(object) = response.as_object_mut() {
        object.insert("silent".into(), Value::Bool(parsed.silent));
        object.insert("addOnly".into(), Value::Bool(parsed.add_only));
        object.insert("scheduler".into(), Value::Bool(parsed.scheduler));
        object.insert("startQueue".into(), Value::Bool(parsed.start_queue));
        if parsed.start_queue {
            if let Some(queue_name) = object
                .get("queueId")
                .and_then(Value::as_i64)
                .and_then(|queue_id| e.queue_start(queue_id).ok())
                .map(|_| true)
            {
                object.insert("queueStarted".into(), Value::Bool(queue_name));
            }
        }
    }
    to_c(response.to_string())
}

#[no_mangle]
pub extern "C" fn qw_idm_browser_message(raw: *const c_char) -> *mut c_char {
    let raw_text = cstr(raw);
    let config = engines::idm::current_idm_config();
    let e = engine();
    let default_dir = match &e {
        Some(e) => idm_default_dir(e),
        None => config.default_folder.clone(),
    };
    let mut response =
        engines::idm::handle_browser_message(&raw_text, &config, &default_dir, idm_fetch_html);
    if let Some(e) = e {
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            if let Some(tasks_value) = response.get("tasks").cloned() {
                if let Ok(specs) =
                    serde_json::from_value::<Vec<engines::idm::IdmTaskSpec>>(tasks_value)
                {
                    let (added, ids) = idm_add_specs(&e, &specs, &default_dir, None, true);
                    if let Some(object) = response.as_object_mut() {
                        object.insert("added".into(), Value::Array(added));
                        object.insert("taskIds".into(), json!(ids));
                    }
                }
            }
        }
    }
    to_c(response.to_string())
}

#[no_mangle]
pub extern "C" fn qw_idm_browser_parse(raw: *const c_char) -> *mut c_char {
    let raw_text = cstr(raw);
    let config = engines::idm::current_idm_config();
    let default_dir = match engine() {
        Some(e) => idm_default_dir(&e),
        None => config.default_folder.clone(),
    };
    match engines::idm::parse_browser_request(&raw_text) {
        Ok(request) => {
            let outcome = engines::idm::handle_browser_request(&request, &config, &default_dir);
            let value = match outcome {
                engines::idm::BrowserOutcome::Pong(v) | engines::idm::BrowserOutcome::Config(v) => {
                    v
                }
                engines::idm::BrowserOutcome::Tasks(tasks) => {
                    json!({"ok": true, "action": request.normalized_action(), "tasks": tasks})
                }
                engines::idm::BrowserOutcome::PageLinks {
                    title,
                    links,
                    media_only,
                } => {
                    json!({"ok": true, "title": title, "links": links, "mediaOnly": media_only})
                }
                engines::idm::BrowserOutcome::NeedPageFetch { url, media_only } => {
                    json!({"ok": true, "needPageFetch": true, "url": url, "mediaOnly": media_only})
                }
                engines::idm::BrowserOutcome::Ignored { reason } => {
                    json!({"ok": false, "ignored": true, "error": reason})
                }
            };
            to_c(value.to_string())
        }
        Err(error) => to_c(json!({"ok": false, "error": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_idm_page_links(url: *const c_char, media_only: c_int) -> *mut c_char {
    let url_text = cstr(url);
    if url_text.trim().is_empty() || url::Url::parse(url_text.trim()).is_err() {
        return to_c(json!({"ok": false, "error": "页面地址无效"}).to_string());
    }
    let config = engines::idm::current_idm_config();
    let Some(html) = idm_fetch_html(url_text.trim()) else {
        return to_c(json!({"ok": false, "error": "页面抓取失败"}).to_string());
    };
    let request = engines::idm::BrowserRequest {
        action: if media_only != 0 {
            "media".into()
        } else {
            "grabPage".into()
        },
        page_url: url_text.trim().to_string(),
        ..Default::default()
    };
    let mut outcome =
        engines::idm::complete_page_request(&request, &config, &html, media_only != 0);
    if let engines::idm::BrowserOutcome::PageLinks {
        ref mut links,
        media_only: ref mut only,
        ..
    } = outcome
    {
        if config.browser_skip_html {
            *links = engines::idm::browser::filter_page_links(std::mem::take(links), true);
        }
        let _ = only;
    }
    let value = match outcome {
        engines::idm::BrowserOutcome::PageLinks {
            title,
            links,
            media_only,
        } => {
            json!({"ok": true, "url": url_text.trim(), "title": title, "mediaOnly": media_only, "count": links.len(), "links": links})
        }
        engines::idm::BrowserOutcome::Ignored { reason } => {
            json!({"ok": false, "ignored": true, "error": reason})
        }
        _ => json!({"ok": false, "error": "页面处理失败"}),
    };
    to_c(value.to_string())
}

#[no_mangle]
pub extern "C" fn qw_idm_clipboard_scan(text: *const c_char, add_tasks: c_int) -> *mut c_char {
    let text = cstr(text);
    let config = engines::idm::current_idm_config();
    if !config.clipboard_monitor {
        return to_c(
            json!({"success": true, "disabled": true, "links": [], "added": []}).to_string(),
        );
    }
    let links = {
        let mut monitor = idm_clipboard_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        monitor.poll(
            &text,
            config.clipboard_unwrap_links,
            config.clipboard_batch_pattern,
        )
    };
    let should_add = add_tasks != 0 || config.clipboard_auto_add;
    let mut added = Vec::new();
    let mut ids = Vec::new();
    if should_add {
        if let Some(e) = engine() {
            let default_dir = idm_default_dir(&e);
            let mut specs = Vec::new();
            for link in &links {
                let mut spec = engines::idm::IdmTaskSpec::new(link.clone(), sanitize_name(link));
                spec.source = "clipboard".into();
                specs.push(spec);
            }
            let (results, added_ids) = idm_add_specs(&e, &specs, &default_dir, None, true);
            added = results;
            ids = added_ids;
        }
    }
    to_c(
        json!({
            "success": true,
            "links": links,
            "added": added,
            "taskIds": ids,
            "autoAdd": should_add,
        })
        .to_string(),
    )
}

#[no_mangle]
pub extern "C" fn qw_idm_clipboard_reset() -> *mut c_char {
    if let Ok(mut monitor) = idm_clipboard_slot().lock() {
        monitor.reset();
    }
    to_c(json!({"success": true}).to_string())
}

fn idm_import_ef2_package(
    e: &Arc<Engine>,
    package: &engines::idm::Ef2Package,
    dir: &str,
    auto_start: bool,
) -> Value {
    let default_dir = if dir.trim().is_empty() {
        idm_default_dir(e)
    } else {
        dir.trim().to_string()
    };
    let mut specs = Vec::new();
    for item in &package.items {
        let item = item.clone().normalized();
        if !item.is_valid() {
            continue;
        }
        let mut spec = engines::idm::IdmTaskSpec::from_ef2_item(&item, "ef2");
        if spec.directory.is_empty() {
            spec.directory = default_dir.clone();
        }
        specs.push(spec);
    }
    let (results, ids) = idm_add_specs(e, &specs, &default_dir, None, auto_start);
    json!({
        "ok": true,
        "count": ids.len(),
        "skipped": package.items.len().saturating_sub(ids.len()),
        "tasks": results,
        "taskIds": ids,
        "autoStart": auto_start,
    })
}

#[no_mangle]
pub extern "C" fn qw_idm_ef2_parse(data: *const c_char) -> *mut c_char {
    let text = cstr(data);
    match engines::idm::parse_ef2_text(&text) {
        Ok(package) => to_c(json!({"ok": true, "package": package}).to_string()),
        Err(error) => to_c(json!({"ok": false, "error": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_idm_ef2_import(
    data: *const c_char,
    dir: *const c_char,
    auto_start: c_int,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let text = cstr(data);
    let package = match engines::idm::parse_ef2_text(&text) {
        Ok(package) => package,
        Err(error) => return to_c(json!({"ok": false, "error": error}).to_string()),
    };
    let dir_text = cstr(dir);
    let result = idm_import_ef2_package(&e, &package, &dir_text, auto_start != 0);
    to_c(result.to_string())
}

#[no_mangle]
pub extern "C" fn qw_idm_ef2_import_file(
    path: *const c_char,
    dir: *const c_char,
    auto_start: c_int,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let path_text = cstr(path);
    let path = std::path::Path::new(path_text.trim());
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return to_c(
                json!({"ok": false, "error": format!("读取 ef2 文件失败：{error}")}).to_string(),
            )
        }
    };
    let package = match engines::idm::parse_ef2_bytes(&bytes) {
        Ok(package) => package,
        Err(error) => return to_c(json!({"ok": false, "error": error}).to_string()),
    };
    let dir_text = cstr(dir);
    let result = idm_import_ef2_package(&e, &package, &dir_text, auto_start != 0);
    to_c(result.to_string())
}

fn idm_parse_task_ids(e: &Arc<Engine>, ids_json: &str) -> Result<Vec<i64>, String> {
    let trimmed = ids_json.trim();
    if trimmed.is_empty() {
        let tasks = e.tasks.lock().unwrap();
        let mut ids: Vec<i64> = tasks.values().map(|t| t.id).collect();
        ids.sort_unstable();
        return Ok(ids);
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(array) = value.as_array() {
            return Ok(array.iter().filter_map(Value::as_i64).collect());
        }
        if let Some(id) = value.as_i64() {
            return Ok(vec![id]);
        }
    }
    let mut ids = Vec::new();
    for part in trimmed.split(',') {
        if let Ok(id) = part.trim().parse::<i64>() {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        Err("任务 id 列表格式错误".into())
    } else {
        Ok(ids)
    }
}

fn idm_task_to_ef2(t: &Task) -> engines::idm::Ef2Item {
    let options_text = t
        .options
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let spec = engines::idm::parse_idm_task_options(&options_text).unwrap_or_default();
    let status = match t.status.load(Ordering::Relaxed) {
        0 => "Queued",
        1 => "Downloading",
        2 => "Paused",
        3 => "Complete",
        4 => "Error",
        5 => "Stopped",
        _ => "",
    };
    engines::idm::Ef2Item {
        url: t.url.clone(),
        filename: t.output_name(),
        referrer: spec.referrer,
        cookies: spec.cookies,
        headers: spec.headers,
        // 导出原始基准目录，重新导入时由 Engine::add 再次按分类生成子目录，避免 Video/Video 叠层。
        directory: if spec.directory.is_empty() {
            t.dir.clone()
        } else {
            spec.directory.clone()
        },
        category: if spec.category.is_empty() {
            t.category.clone()
        } else {
            spec.category
        },
        queue: spec.queue,
        username: spec.username,
        password: spec.password,
        comment: spec.description.clone(),
        description: spec.description,
        size: t.total.load(Ordering::Relaxed),
        status: status.into(),
        added_at: t.created,
    }
}

fn idm_build_export(e: &Arc<Engine>, ids_json: &str) -> Result<engines::idm::Ef2Package, String> {
    let ids = idm_parse_task_ids(e, ids_json)?;
    let tasks = e.tasks.lock().unwrap();
    let mut items = Vec::new();
    for id in ids {
        if let Some(task) = tasks.get(&id) {
            items.push(idm_task_to_ef2(task));
        }
    }
    drop(tasks);
    Ok(engines::idm::Ef2Package::new(items))
}

#[no_mangle]
pub extern "C" fn qw_idm_ef2_export(ids_json: *const c_char) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let ids_text = cstr(ids_json);
    match idm_build_export(&e, &ids_text) {
        Ok(package) => {
            let text = engines::idm::write_ef2_text(&package);
            to_c(json!({"ok": true, "count": package.items.len(), "text": text}).to_string())
        }
        Err(error) => to_c(json!({"ok": false, "error": error}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_idm_ef2_export_file(
    path: *const c_char,
    ids_json: *const c_char,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let path_text = cstr(path);
    if path_text.trim().is_empty() {
        return to_c(json!({"ok": false, "error": "导出路径不能为空"}).to_string());
    }
    let ids_text = cstr(ids_json);
    match idm_build_export(&e, &ids_text) {
        Ok(package) => {
            let bytes = engines::idm::write_ef2_bytes(&package);
            match std::fs::write(path_text.trim(), bytes) {
                Ok(_) => to_c(
                    json!({"ok": true, "count": package.items.len(), "path": path_text.trim()})
                        .to_string(),
                ),
                Err(error) => to_c(
                    json!({"ok": false, "error": format!("写入 ef2 文件失败：{error}")})
                        .to_string(),
                ),
            }
        }
        Err(error) => to_c(json!({"ok": false, "error": error}).to_string()),
    }
}


// ---------------- 云析（YunX）合入：FFI ----------------
// 来源：YunX-Unified（AGPL-3.0-or-later，Copyright (C) 2026 CYQawa and YunX contributors）。
// 说明见 docs/YUNX_MERGE.md。

#[no_mangle]
pub extern "C" fn qw_yunx_catalog() -> *mut c_char {
    to_c(yunx::catalog_json().to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_detect(text: *const c_char) -> *mut c_char {
    to_c(yunx::detect_input_json(&cstr(text)).to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_parse(text: *const c_char) -> *mut c_char {
    to_c(yunx::parse_input_json(&cstr(text)).to_string())
}

/// 把云析识别结果添加到 QW 下载队列：
/// - 直链 → 当前选中引擎（engine_id 或 builtin）直接建任务；
/// - 哔哩哔哩链接 → 交给 Ghost 解析器链（bili_pack）；
/// - 网盘分享 / 口令 / 其他视频平台 → 返回 ok=false 与原因（Provider/解析器尚未合入）。
#[no_mangle]
pub extern "C" fn qw_yunx_add_download(
    text: *const c_char,
    dir: *const c_char,
    name: *const c_char,
    conns: c_int,
    engine_id: *const c_char,
) -> *mut c_char {
    let e = match engine() {
        Some(e) => e,
        None => return to_c(json!({"ok": false, "error": "未初始化"}).to_string()),
    };
    let raw = cstr(text);
    let parsed = yunx::parse_input_json(&raw);
    let input = parsed.get("input").cloned().unwrap_or(Value::Null);
    let kind = input.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let mut url = String::new();
    let mut engine_choice = engines::profile_for(&cstr(engine_id)).id.to_string();
    match kind {
        "directUrl" => {
            url = input.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
        }
        "video" if input.get("site").and_then(|v| v.as_str()) == Some("bilibili") => {
            url = input.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
            engine_choice = "ghost".to_string();
        }
        _ => {
            let message = parsed
                .get("support")
                .and_then(|s| s.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("该链接暂不支持直接下载");
            return to_c(
                json!({
                    "ok": false,
                    "error": message,
                    "input": input,
                    "support": parsed.get("support").cloned().unwrap_or(Value::Null),
                })
                .to_string(),
            );
        }
    }
    if url.trim().is_empty() {
        return to_c(json!({"ok": false, "error": "未提取到可下载地址", "input": input}).to_string());
    }
    let mut n = cstr(name);
    if n.trim().is_empty() {
        n = input
            .get("fileName")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| sanitize_name(&url));
    }
    let mut d = cstr(dir);
    if d.trim().is_empty() {
        d = e.dir.clone();
    }
    let id = e.add(
        &url,
        &d,
        &n,
        conns.max(1).min(1024) as u16,
        "http",
        &engine_choice,
    );
    e.start(id);
    to_c(
        json!({
            "ok": true,
            "id": id,
            "engine": engine_choice,
            "name": n,
            "url": url,
            "input": input,
        })
        .to_string(),
    )
}

#[no_mangle]
pub extern "C" fn qw_yunx_history_list(
    query: *const c_char,
    source_type: *const c_char,
    platform: *const c_char,
) -> *mut c_char {
    to_c(
        yunx::history_list_json(&cstr(query), &cstr(source_type), &cstr(platform)).to_string(),
    )
}

#[no_mangle]
pub extern "C" fn qw_yunx_history_delete(ids_json: *const c_char) -> *mut c_char {
    let raw = cstr(ids_json);
    let ids: Vec<String> = match serde_json::from_str::<Vec<String>>(&raw) {
        Ok(list) => list,
        Err(_) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
            _ => return to_c(json!({"ok": false, "error": "ids 需要是字符串数组"}).to_string()),
        },
    };
    to_c(yunx::history_delete_json(&ids).to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_history_clear() -> *mut c_char {
    to_c(yunx::history_clear_json().to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_bookmarks_list() -> *mut c_char {
    to_c(yunx::bookmarks_list_json().to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_bookmark_save(bookmark_json: *const c_char) -> *mut c_char {
    let raw = cstr(bookmark_json);
    match serde_json::from_str::<yunx::store::Bookmark>(&raw) {
        Ok(bookmark) => to_c(yunx::bookmark_save_json(bookmark).to_string()),
        Err(error) => to_c(json!({"ok": false, "error": format!("收藏 JSON 格式错误：{error}")}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_yunx_bookmark_toggle_pin(id: i64, label: *const c_char) -> *mut c_char {
    let label_text = cstr(label);
    let label = if label_text.trim().is_empty() {
        None
    } else {
        Some(label_text.as_str())
    };
    to_c(yunx::bookmark_toggle_pin_json(id, label).to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_bookmark_delete(id: i64) -> *mut c_char {
    to_c(yunx::bookmark_delete_json(id).to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_accounts_list(platform: *const c_char) -> *mut c_char {
    let platform_text = cstr(platform);
    let platform = if platform_text.trim().is_empty() {
        None
    } else {
        Some(platform_text.as_str())
    };
    to_c(yunx::accounts_list_json(platform).to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_account_save(account_json: *const c_char) -> *mut c_char {
    let raw = cstr(account_json);
    match serde_json::from_str::<yunx::store::AccountRecord>(&raw) {
        Ok(record) => to_c(yunx::account_save_json(record).to_string()),
        Err(error) => to_c(json!({"ok": false, "error": format!("账号 JSON 格式错误：{error}")}).to_string()),
    }
}

#[no_mangle]
pub extern "C" fn qw_yunx_account_remove(id: *const c_char) -> *mut c_char {
    to_c(yunx::account_remove_json(&cstr(id)).to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_account_set_primary(id: *const c_char) -> *mut c_char {
    to_c(yunx::account_set_primary_json(&cstr(id)).to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_normalize_name(name: *const c_char) -> *mut c_char {
    to_c(yunx::naming::normalize_download_name(&cstr(name)))
}

#[no_mangle]
pub extern "C" fn qw_yunx_sanitize_name(name: *const c_char) -> *mut c_char {
    to_c(yunx::naming::sanitize_name(&cstr(name)))
}

#[no_mangle]
pub extern "C" fn qw_yunx_download_headers(
    platform: *const c_char,
    credential: *const c_char,
    download_url: *const c_char,
    guest_cookie: *const c_char,
) -> *mut c_char {
    let platform_text = cstr(platform);
    let Some(platform) = yunx::detect::CloudPlatform::from_key(&platform_text) else {
        return to_c(json!({"ok": false, "error": format!("未知平台：{platform_text}")}).to_string());
    };
    let headers = yunx::download::download_headers(
        platform,
        &cstr(credential),
        &cstr(download_url),
        &cstr(guest_cookie),
    );
    to_c(json!({"ok": true, "platform": platform.key(), "headers": headers}).to_string())
}

#[no_mangle]
pub extern "C" fn qw_yunx_naming_preview(
    platform: *const c_char,
    title: *const c_char,
    author: *const c_char,
    author_id: *const c_char,
) -> *mut c_char {
    to_c(
        yunx::naming_preview_json(&cstr(platform), &cstr(title), &cstr(author), &cstr(author_id))
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_steal() {
        let mut segs = vec![Seg {
            start: 0,
            end: 1024 * 1024,
            written: 0,
            owner: 0,
            done: false,
        }];
        let m = Mutex::new(segs.clone());
        let i = claim(&m, 1).unwrap();
        assert_eq!(i, 0);
        let j = claim(&m, 2).unwrap();
        assert_ne!(i, j);
        segs = m.into_inner().unwrap();
        assert_eq!(segs.len(), 2);
        assert!(segs[1].start > 0);
    }

    #[test]
    fn name_sanitize() {
        assert_eq!(sanitize_name("https://a.com/b/c.zip?x=1"), "c.zip");
        assert_eq!(sanitize_name("https://a.com/"), "download.bin");
    }

    #[test]
    fn content_range_parse() {
        assert_eq!(parse_total_from_cr("bytes 0-0/12345"), Some(12345));
    }

    #[test]
    fn engine_column_migrates_and_clamps_profile() {
        let dir = std::env::temp_dir().join(format!("qwget-engine-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("old.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE tasks(
                   id INTEGER PRIMARY KEY AUTOINCREMENT, url TEXT NOT NULL, dir TEXT NOT NULL,
                   name TEXT NOT NULL, conns INTEGER NOT NULL, kind TEXT NOT NULL,
                   total INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL,
                   status INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE segments(
                   task INTEGER NOT NULL, idx INTEGER NOT NULL, start INTEGER NOT NULL,
                   end INTEGER NOT NULL, written INTEGER NOT NULL, done INTEGER NOT NULL);
                 INSERT INTO tasks(url,dir,name,conns,kind,total,created,status)
                   VALUES('https://example.com/old','/tmp','old.bin',8,'http',0,1,0);",
            )
            .unwrap();
        }
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let old = eng.list();
        assert_eq!(old[0]["engine"], "builtin");

        let id = eng.add(
            "https://example.com/ghost",
            dir.to_str().unwrap(),
            "ghost.bin",
            64,
            "http",
            "ghost",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        assert_eq!(task.engine, "ghost");
        assert_eq!(task.conns, 32, "Ghost 近似档上限 32，不应原样吃 64");

        let id2 = eng.add(
            "https://example.com/unknown",
            dir.to_str().unwrap(),
            "unknown.bin",
            8,
            "http",
            "no-such-engine",
        );
        let task2 = eng.tasks.lock().unwrap().get(&id2).cloned().unwrap();
        assert_eq!(task2.engine, "builtin");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_ghost_m3u8_returns_draft_and_edit_fields() {
        let dir = std::env::temp_dir().join(format!("qwget-inspect-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("master.m3u8");
        let body = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",CHANNELS=\"2\",DEFAULT=YES,AUTOSELECT=YES,URI=\"https://cdn.example/en.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub\",NAME=\"zh (auto-generated)\",LANGUAGE=\"zh\",URI=\"https://cdn.example/zh.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1987031,RESOLUTION=720x1280,CODECS=\"avc1.64001f\",AUDIO=\"aud\",SUBTITLES=\"sub\"\nhttps://cdn.example/720.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3987031,RESOLUTION=1080x1920,CODECS=\"avc1.64001f\",AUDIO=\"aud\",SUBTITLES=\"sub\"\nhttps://cdn.example/1080.m3u8\n";
        std::fs::write(&path, body).unwrap();
        let result = inspect_ghost_m3u8(
            &format!("file://{}", path.display()),
            dir.to_str().unwrap(),
            "MiXeD.m3u8",
        );
        assert_eq!(result["success"], true);
        assert_eq!(result["matched"], true);
        assert_eq!(result["name"], "MiXeD.mp4");
        let controls = result["draft"]["controls"].as_array().unwrap();
        assert!(controls.iter().any(|c| c["id"] == "video"));
        assert!(controls.iter().any(|c| c["id"] == "audio"));
        assert_eq!(result["draft"]["subtitles"][0]["key"], "zh");
        assert_eq!(result["edit"]["decryptionKeys"], json!([]));
        assert_eq!(result["edit"]["headers"], json!({}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_ghost_m3u8_applies_existing_options_to_draft() {
        let dir = std::env::temp_dir().join(format!("qwget-inspect-existing-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("master.m3u8");
        let body = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",CHANNELS=\"2\",DEFAULT=YES,AUTOSELECT=YES,URI=\"https://cdn.example/en.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub\",NAME=\"zh (auto-generated)\",LANGUAGE=\"zh\",URI=\"https://cdn.example/zh.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1987031,RESOLUTION=720x1280,CODECS=\"avc1.64001f\",AUDIO=\"aud\",SUBTITLES=\"sub\"\nhttps://cdn.example/720.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3987031,RESOLUTION=1080x1920,CODECS=\"avc1.64001f\",AUDIO=\"aud\",SUBTITLES=\"sub\"\nhttps://cdn.example/1080.m3u8\n";
        std::fs::write(&path, body).unwrap();
        let existing = json!({
            "selectVideo": "none",
            "selectAudio": "all",
            "subtitleLanguages": ["zh"],
            "startTime": 5,
            "endTime": 20,
            "decryptionKeys": ["kid:key"],
            "decryptionKeyFile": "/tmp/k.txt",
            "muxImports": ["path=\"a.m4a\":lang=eng"],
            "headers": {"Referer": "https://example.com/x"},
            "unknownKey": 1,
        })
        .to_string();
        let result = inspect_ghost_m3u8_with(
            &format!("file://{}", path.display()),
            dir.to_str().unwrap(),
            "v.m3u8",
            8,
            HashMap::from([("Referer".to_string(), "https://example.com/x".to_string())]),
            Some(existing.as_str()),
            Some(42),
        );
        assert_eq!(result["success"], true);
        assert_eq!(result["taskId"], 42);
        assert_eq!(result["draft"]["startTime"], 5);
        assert_eq!(result["draft"]["endTime"], 20);
        assert_eq!(result["draft"]["subtitleLanguages"], json!(["zh"]));
        let controls = result["draft"]["controls"].as_array().unwrap();
        let video = controls.iter().find(|c| c["id"] == "video").unwrap();
        assert_eq!(video["value"], "");
        assert_eq!(result["edit"]["decryptionKeys"], json!(["kid:key"]));
        assert_eq!(
            result["edit"]["muxImports"],
            json!(["path=\"a.m4a\":lang=eng"])
        );
        assert_eq!(
            result["edit"]["headers"]["Referer"],
            "https://example.com/x"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_ghost_m3u8_rejects_plain_url() {
        let result = inspect_ghost_m3u8("https://example.com/file.zip", "/tmp", "");
        assert_eq!(result["success"], true);
        assert_eq!(result["matched"], false);
    }

    #[test]
    fn inspect_ghost_bili_rejects_plain_url_and_sanitizes_options() {
        let result = inspect_ghost_bili("https://example.com/file.zip", "/tmp", "");
        assert_eq!(result["success"], true);
        assert_eq!(result["matched"], false);

        let sanitized = sanitize_bili_options(&json!({
            "headers": {"x": "y"},
            "bili": {
                "baseName": "标题",
                "videoEnabled": false,
                "videoQuality": 64,
                "videoCodecid": 7,
                "danmakuFormat": "ass",
                "subtitleLanguages": ["zh-CN"],
                "unknown": 1,
                "pages": [
                    {"index": 0, "selected": true, "episodeTitle": "一", "pagePart": "P1", "startTime": 1, "endTime": 9, "size": 100, "extra": "x"},
                    "bad"
                ]
            }
        }));
        assert_eq!(sanitized.get("unknown"), None);
        assert_eq!(sanitized.get("headers"), None);
        assert_eq!(sanitized["baseName"], json!("标题"));
        assert_eq!(sanitized["videoQuality"], json!(64));
        assert_eq!(sanitized["subtitleLanguages"], json!(["zh-CN"]));
        let pages = sanitized["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0]["selected"], json!(true));
        assert_eq!(pages[0].get("size"), None);
        assert_eq!(pages[0].get("extra"), None);
    }

    #[test]
    fn task_json_reports_saved_options_presence() {
        let dir = std::env::temp_dir().join(format!("qwget-taskjson-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            "https://example.com/playlist",
            dir.to_str().unwrap(),
            "clip.mp4",
            8,
            "http",
            "ghost",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        assert_eq!(task_json(&task)["hasOptions"], serde_json::json!(false));
        eng.set_task_options(id, r#"{"selectVideo":"none"}"#);
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        assert_eq!(task_json(&task)["hasOptions"], serde_json::json!(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_options_column_persists_across_reopen() {
        let dir = std::env::temp_dir().join(format!("qwget-options-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let old = dir.join("legacy.db");
        {
            let conn = rusqlite::Connection::open(&old).unwrap();
            conn.execute_batch(
                "CREATE TABLE tasks(
                   id INTEGER PRIMARY KEY AUTOINCREMENT, url TEXT NOT NULL, dir TEXT NOT NULL,
                   name TEXT NOT NULL, conns INTEGER NOT NULL, kind TEXT NOT NULL,
                   engine TEXT NOT NULL DEFAULT 'builtin',
                   total INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL,
                   status INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE segments(
                   task INTEGER NOT NULL, idx INTEGER NOT NULL, start INTEGER NOT NULL,
                   end INTEGER NOT NULL, written INTEGER NOT NULL, done INTEGER NOT NULL);
                 INSERT INTO tasks(url,dir,name,conns,kind,total,created,status)
                   VALUES('https://example.com/old','/tmp','old.bin',8,'http',0,1,0);",
            )
            .unwrap();
        }
        let migrated = Engine::open(old.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let task = migrated.tasks.lock().unwrap().get(&1).cloned().unwrap();
        assert_eq!(task.options.lock().unwrap().as_str(), "");
        drop(migrated);

        let options = r#"{"selectVideo":"none","startTime":3}"#;
        {
            let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
            let id = eng.add(
                "https://example.com/v",
                dir.to_str().unwrap(),
                "v.mp4",
                8,
                "http",
                "ghost",
            );
            eng.set_task_options(id, options);
            assert_eq!(
                eng.tasks
                    .lock()
                    .unwrap()
                    .get(&id)
                    .unwrap()
                    .options
                    .lock()
                    .unwrap()
                    .as_str(),
                options
            );
        }
        let reopened = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let loaded = reopened
            .tasks
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .unwrap();
        assert_eq!(loaded.options.lock().unwrap().as_str(), options);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn end_to_end_range_download() {
        use std::sync::atomic::AtomicBool;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let body2 = body.clone();
        let th = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(150)) {
                    let range = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Range"))
                        .map(|h| h.value.as_str().to_string());
                    let mut start = 0usize;
                    let mut end = body2.len() - 1;
                    let mut partial = false;
                    if let Some(r) = range {
                        if let Some(spec) = r.strip_prefix("bytes=") {
                            let mut it = spec.split('-');
                            start = it.next().unwrap_or("0").parse().unwrap_or(0);
                            end = it
                                .next()
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(body2.len() - 1);
                            end = end.min(body2.len() - 1);
                            partial = true;
                        }
                    }
                    let slice = body2[start..=end].to_vec();
                    let mut resp = tiny_http::Response::from_data(slice);
                    if partial {
                        resp = resp.with_status_code(206).with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Range"[..],
                                format!("bytes {}-{}/{}", start, end, body2.len()).as_bytes(),
                            )
                            .unwrap(),
                        );
                    }
                    let _ = req.respond(resp);
                }
            }
        });
        let dir = std::env::temp_dir().join(format!("qwget-test-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/file.bin"),
            dir.to_str().unwrap(),
            "file.bin",
            4,
            "http",
            "builtin",
        );
        eng.start(id);
        let mut ok = false;
        for _ in 0..80 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            if t.status.load(Ordering::Relaxed) == 3 {
                ok = true;
                break;
            }
            if t.status.load(Ordering::Relaxed) == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert!(ok, "task did not finish: {:?}", eng.list());
        let got = std::fs::read(dir.join("file.bin")).unwrap();
        assert_eq!(got, body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn end_to_end_gopeed_engine_task() {
        use std::sync::atomic::AtomicBool;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let body: Vec<u8> = (0..400_000u32).map(|i| (i % 253) as u8).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let body2 = body.clone();
        let th = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(150)) {
                    let range = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Range"))
                        .map(|h| h.value.as_str().to_string());
                    let mut start = 0usize;
                    let mut end = body2.len() - 1;
                    let mut partial = false;
                    if let Some(r) = range {
                        if let Some(spec) = r.strip_prefix("bytes=") {
                            let mut it = spec.split('-');
                            start = it.next().unwrap_or("0").parse().unwrap_or(0);
                            end = it
                                .next()
                                .filter(|v| !v.is_empty())
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(body2.len() - 1);
                            end = end.min(body2.len() - 1);
                            partial = true;
                        }
                    }
                    if start > end {
                        let _ = req.respond(
                            tiny_http::Response::empty(416).with_header(
                                tiny_http::Header::from_bytes(
                                    &b"Content-Range"[..],
                                    format!("bytes */{}", body2.len()).as_bytes(),
                                )
                                .unwrap(),
                            ),
                        );
                        continue;
                    }
                    let slice = body2[start..=end].to_vec();
                    let mut resp = tiny_http::Response::from_data(slice).with_header(
                        tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..])
                            .unwrap(),
                    );
                    if partial {
                        resp = resp.with_status_code(206).with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Range"[..],
                                format!("bytes {}-{}/{}", start, end, body2.len()).as_bytes(),
                            )
                            .unwrap(),
                        );
                    }
                    let _ = req.respond(resp);
                }
            }
        });

        let root = std::env::temp_dir().join(format!("qwget-gopeed-task-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{addr}/file.bin"),
            download_dir.to_str().unwrap(),
            "file.bin",
            4,
            "http",
            "gopeed",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        run_gopeed_task(eng.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(
            status,
            3,
            "gopeed task failed: {:?}",
            task.error.lock().unwrap()
        );
        assert_eq!(
            task.done.load(Ordering::Relaxed),
            body.len() as u64,
            "done 字节数应与文件一致"
        );
        let got = std::fs::read(download_dir.join("file.bin")).unwrap();
        assert_eq!(got, body);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_gopeed_pause_and_resume_keeps_partial() {
        use std::io::Read as _;
        use std::sync::atomic::AtomicBool;

        struct SlowBody {
            data: Vec<u8>,
            pos: usize,
            chunk: usize,
            delay: Duration,
        }
        impl std::io::Read for SlowBody {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                std::thread::sleep(self.delay);
                let want = buf.len().min(self.chunk).min(self.data.len() - self.pos);
                buf[..want].copy_from_slice(&self.data[self.pos..self.pos + want]);
                self.pos += want;
                Ok(want)
            }
        }

        let body: Vec<u8> = (0..2_000_000u32).map(|i| (i % 249) as u8).collect();
        let etag = "\"gopeed-http-etag\"";
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let body2 = body.clone();
        let seen2 = seen.clone();
        let server_thread = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(100)) else {
                    continue;
                };
                let body = body2.clone();
                let seen = seen2.clone();
                thread::spawn(move || {
                    let range = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Range"))
                        .map(|h| h.value.as_str().to_string());
                    let total = body.len();
                    let (start, end, partial) = match range
                        .as_deref()
                        .and_then(|value| value.strip_prefix("bytes="))
                        .and_then(|spec| {
                            let (a, b) = spec.split_once('-')?;
                            let start: usize = a.parse().ok()?;
                            let end: usize = if b.is_empty() {
                                total - 1
                            } else {
                                b.parse().ok()?
                            };
                            Some((start, end.min(total - 1)))
                        }) {
                        Some((start, end)) => (start, end, true),
                        None => (0, total - 1, false),
                    };
                    if let Some(value) = &range {
                        seen.lock().unwrap().push(value.clone());
                    }
                    let slice = body[start..=end].to_vec();
                    let len = slice.len();
                    let mut headers = vec![
                        tiny_http::Header::from_bytes("ETag", etag.as_bytes()).unwrap(),
                        tiny_http::Header::from_bytes("Accept-Ranges", &b"bytes"[..]).unwrap(),
                    ];
                    if partial {
                        headers.push(
                            tiny_http::Header::from_bytes(
                                "Content-Range",
                                format!("bytes {start}-{end}/{}", body.len()).as_bytes(),
                            )
                            .unwrap(),
                        );
                    }
                    let reader = SlowBody {
                        data: slice,
                        pos: 0,
                        chunk: 8 * 1024,
                        delay: Duration::from_millis(25),
                    };
                    let status = if partial { 206 } else { 200 };
                    let resp = tiny_http::Response::new(
                        tiny_http::StatusCode(status),
                        headers,
                        reader,
                        Some(len),
                        None,
                    )
                    .with_chunked_threshold(usize::MAX);
                    let _ = req.respond(resp);
                });
            }
        });

        let root = std::env::temp_dir().join(format!("qwget-gopeed-pause-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{addr}/file.bin"),
            download_dir.to_str().unwrap(),
            "file.bin",
            2,
            "http",
            "gopeed",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        let target = download_dir.join("file.bin");

        // 第一趟：下到一部分后暂停，等 run_gopeed_task 收尾并留下快照。
        let runner = {
            let eng = eng.clone();
            let task = task.clone();
            thread::spawn(move || run_gopeed_task(eng, task))
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while task.done.load(Ordering::Relaxed) < 150_000 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            task.done.load(Ordering::Relaxed) >= 150_000,
            "下载进度没有推进: {}",
            task.done.load(Ordering::Relaxed)
        );
        thread::sleep(Duration::from_millis(550));
        let snapshot_deadline = Instant::now() + Duration::from_secs(5);
        let mut mid_download_snapshot = engines::gopeed::read_snapshot(&target);
        while mid_download_snapshot.is_none() && Instant::now() < snapshot_deadline {
            thread::sleep(Duration::from_millis(50));
            mid_download_snapshot = engines::gopeed::read_snapshot(&target);
        }
        assert!(
            mid_download_snapshot.is_some(),
            "下载中应写出 .gopeed 续传快照"
        );
        eng.pause(id);
        runner.join().unwrap();
        assert_eq!(
            task.status.load(Ordering::Relaxed),
            2,
            "暂停后状态应为 paused"
        );
        let saved = engines::gopeed::read_snapshot(&target).expect("暂停后应保留快照");
        assert_eq!(saved.size, body.len() as i64);
        assert_eq!(saved.validator, etag);
        assert!(
            saved.downloaded() > 0 && saved.downloaded() < body.len() as i64,
            "快照进度应处于中间态: {}",
            saved.downloaded()
        );

        // 第二趟：从暂停恢复，应只下剩余区间，不再从 0 开始。
        seen.lock().unwrap().clear();
        let resume_deadline = Instant::now() + Duration::from_secs(8);
        eng.resume(id);
        assert!(
            Instant::now() < resume_deadline,
            "eng.resume 不应阻塞调用线程"
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        while task.status.load(Ordering::Relaxed) != 3 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
            if task.status.load(Ordering::Relaxed) == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = server_thread.join();
        assert_eq!(
            task.status.load(Ordering::Relaxed),
            3,
            "恢复失败: {:?}",
            task.error.lock().unwrap()
        );
        assert_eq!(std::fs::read(&target).unwrap(), body);
        assert!(
            engines::gopeed::read_snapshot(&target).is_none(),
            "完成后应删除 .gopeed 快照"
        );
        let ranges = seen.lock().unwrap().clone();
        assert!(!ranges.is_empty(), "恢复后应发出 Range 请求");
        assert!(
            !ranges.iter().any(|range| range == "bytes=0-"),
            "恢复后不应从字节 0 重下: {ranges:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ffi_m3u8_config_roundtrip_and_persistence() {
        let dir = std::env::temp_dir().join(format!("qwget-m3u8-ffi-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ghost_m3u8_config.json");
        engines::ghost::set_config_store_path(path.clone());

        let payload = CString::new(
            r#"{"output_format":"mkv","thread_count":999,"subtitle_languages":"zh,en"}"#,
        )
        .unwrap();
        let set_raw = qw_ghost_m3u8_config_set(payload.as_ptr());
        let set_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(set_raw).to_str().unwrap() }).unwrap();
        qw_free_string(set_raw);
        assert_eq!(set_json["success"], true);
        assert_eq!(set_json["config"]["output_format"], "mkv");
        assert_eq!(set_json["config"]["thread_count"], 64);

        let get_raw = qw_ghost_m3u8_config_get();
        let get_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(get_raw).to_str().unwrap() }).unwrap();
        qw_free_string(get_raw);
        assert_eq!(get_json["config"]["subtitle_languages"], "zh,en");
        assert_eq!(engines::ghost::read_config_file(&path).output_format, "mkv");

        let default_payload = CString::new(engines::ghost::config_to_json(
            &engines::ghost::M3U8Config::default(),
        ))
        .unwrap();
        let reset_raw = qw_ghost_m3u8_config_set(default_payload.as_ptr());
        qw_free_string(reset_raw);
        let status_raw = qw_ghost_m3u8_runtime_status();
        let status_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(status_raw).to_str().unwrap() }).unwrap();
        qw_free_string(status_raw);
        assert_eq!(status_json["success"], true);
        assert!(status_json["install_folder"].is_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffi_parser_chain_config_roundtrip_and_persistence() {
        let dir = std::env::temp_dir().join(format!("qwget-chain-ffi-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ghost_parser_chain_config.json");
        engines::ghost::set_parser_chain_store_path(path.clone());

        let payload = CString::new(
            r#"{"github_enabled":true,"arxiv_enabled":false,"github":{"selected_site":"__custom__","custom_site":"ghproxy.example/"},"huggingface":{"selected_site":"https://hf-mirror.com","custom_site":"bad://","access_token":"  hf_tok  "}}"#,
        )
        .unwrap();
        let set_raw = qw_ghost_parser_chain_config_set(payload.as_ptr());
        let set_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(set_raw).to_str().unwrap() }).unwrap();
        qw_free_string(set_raw);
        assert_eq!(set_json["success"], true);
        assert_eq!(set_json["config"]["github_enabled"], true);
        assert_eq!(set_json["config"]["arxiv_enabled"], false);
        assert_eq!(
            set_json["config"]["github"]["custom_site"],
            "https://ghproxy.example"
        );
        assert_eq!(set_json["config"]["huggingface"]["custom_site"], "");
        assert_eq!(set_json["config"]["huggingface"]["access_token"], "hf_tok");

        let get_raw = qw_ghost_parser_chain_config_get();
        let get_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(get_raw).to_str().unwrap() }).unwrap();
        qw_free_string(get_raw);
        assert_eq!(get_json["config"]["github_enabled"], true);
        assert_eq!(
            engines::ghost::current_parser_chain_config()
                .github
                .custom_site,
            "https://ghproxy.example"
        );

        // 非法站点回落默认。
        let bad = CString::new(r#"{"github":{"selected_site":"nope"},"huggingface":{"selected_site":"__custom__","custom_site":""}}"#).unwrap();
        let bad_raw = qw_ghost_parser_chain_config_set(bad.as_ptr());
        let bad_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(bad_raw).to_str().unwrap() }).unwrap();
        qw_free_string(bad_raw);
        assert_eq!(bad_json["success"], true);
        assert_eq!(bad_json["config"]["github"]["selected_site"], "__auto__");
        assert_eq!(bad_json["config"]["arxiv_enabled"], true);
        assert_eq!(
            bad_json["config"]["huggingface"]["selected_site"],
            "https://hf-mirror.com"
        );

        // 落盘可被重新读回。
        let reloaded = engines::ghost::read_parser_chain_config_file(&path);
        assert_eq!(reloaded, engines::ghost::current_parser_chain_config());
        // 第二次保存未带 github_enabled，回落默认 false。
        assert_eq!(reloaded.github_enabled, false);
        assert_eq!(reloaded.arxiv_enabled, true);

        // 还原默认。
        let default_payload = CString::new(engines::ghost::parser_chain_config_to_json(
            &engines::ghost::ParserChainConfig::default(),
        ))
        .unwrap();
        let reset_raw = qw_ghost_parser_chain_config_set(default_payload.as_ptr());
        qw_free_string(reset_raw);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffi_identity_presets_roundtrip_and_persistence() {
        let dir = std::env::temp_dir().join(format!("qwget-identity-ffi-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ghost_identity_presets.json");
        engines::ghost::set_identity_presets_store_path(path.clone());
        assert_eq!(
            engines::ghost::current_identity_presets(),
            engines::ghost::default_identity_presets()
        );

        let payload = CString::new(
            json!([
                {"name": "Custom", "clientProfile": "chrome", "userAgent": "MyUA",
                 "hosts": ["*.example.com"], "isEnabled": true},
                {"name": "Invalid", "clientProfile": "raw", "userAgent": "x"}
            ])
            .to_string(),
        )
        .unwrap();
        let set_raw = qw_ghost_identity_presets_set(payload.as_ptr());
        let set_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(set_raw).to_str().unwrap() }).unwrap();
        qw_free_string(set_raw);
        assert_eq!(set_json["success"], true);
        assert_eq!(set_json["presets"].as_array().unwrap().len(), 1);
        assert_eq!(set_json["presets"][0]["name"], "Custom");
        assert_eq!(set_json["presets"][0]["clientProfile"], "chrome");
        assert_eq!(set_json["presets"][0]["userAgent"], "MyUA");
        assert_eq!(set_json["presets"][0]["isEnabled"], true);

        let get_raw = qw_ghost_identity_presets_get();
        let get_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(get_raw).to_str().unwrap() }).unwrap();
        qw_free_string(get_raw);
        assert_eq!(get_json["success"], true);
        assert_eq!(get_json["presets"], set_json["presets"]);

        let reloaded = engines::ghost::read_identity_presets_file(&path);
        assert_eq!(reloaded, engines::ghost::current_identity_presets());

        let bad = CString::new("{broken").unwrap();
        let bad_raw = qw_ghost_identity_presets_set(bad.as_ptr());
        let bad_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(bad_raw).to_str().unwrap() }).unwrap();
        qw_free_string(bad_raw);
        assert_eq!(bad_json["success"], false);
        assert_eq!(
            engines::ghost::current_identity_presets(),
            reloaded,
            "非法 JSON 不应覆盖已有配置"
        );

        // 还原默认预设。
        let default_payload = CString::new(engines::ghost::identity_presets_to_json(
            &engines::ghost::default_identity_presets(),
        ))
        .unwrap();
        let reset_raw = qw_ghost_identity_presets_set(default_payload.as_ptr());
        qw_free_string(reset_raw);
        assert_eq!(
            engines::ghost::current_identity_presets(),
            engines::ghost::default_identity_presets()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffi_headers_presets_roundtrip_and_persistence() {
        let dir = std::env::temp_dir().join(format!("qwget-headers-ffi-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ghost_headers_presets.json");
        engines::ghost::set_headers_presets_store_path(path.clone());
        engines::ghost::update_headers_presets_config(Default::default()).unwrap();
        let initial = engines::ghost::current_headers();
        assert_eq!(initial["cookie"], "down_ip=1");

        let payload = CString::new(
            r#"{"currentIndex":1,"presets":[{"name":"默认","headers":{"cookie":"down_ip=1"}},{"name":"api","headers":{"X-Api":"token","Accept-Encoding":"gzip"}},{"name":"bad","headers":{"x":1}}]}"#,
        )
        .unwrap();
        let set_raw = qw_ghost_headers_presets_set(payload.as_ptr());
        let set_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(set_raw).to_str().unwrap() }).unwrap();
        qw_free_string(set_raw);
        assert_eq!(set_json["success"], true);
        assert_eq!(set_json["currentIndex"], 1);
        assert_eq!(set_json["presets"].as_array().unwrap().len(), 2);
        assert_eq!(engines::ghost::current_headers()["X-Api"], "token");
        assert_eq!(engines::ghost::current_headers_preset_index(), 1);

        let get_raw = qw_ghost_headers_presets_get();
        let get_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(get_raw).to_str().unwrap() }).unwrap();
        qw_free_string(get_raw);
        assert_eq!(get_json["currentIndex"], 1);
        assert_eq!(get_json["presets"].as_array().unwrap().len(), 2);

        let reloaded = engines::ghost::read_headers_presets_file(&path);
        assert_eq!(reloaded, engines::ghost::current_headers_presets_config());

        let bad = CString::new("{broken").unwrap();
        let bad_raw = qw_ghost_headers_presets_set(bad.as_ptr());
        let bad_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(bad_raw).to_str().unwrap() }).unwrap();
        qw_free_string(bad_raw);
        assert_eq!(bad_json["success"], false);
        assert_eq!(engines::ghost::current_headers_preset_index(), 1);

        let reset =
            CString::new(engines::ghost::headers_presets_to_json(&Default::default())).unwrap();
        let reset_raw = qw_ghost_headers_presets_set(reset.as_ptr());
        qw_free_string(reset_raw);
        assert_eq!(
            engines::ghost::current_headers(),
            engines::ghost::base_headers()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffi_general_config_roundtrip_and_persistence() {
        let dir = std::env::temp_dir().join(format!("qwget-general-ffi-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ghost_general_config.json");
        engines::ghost::set_general_config_store_path(path.clone());
        engines::ghost::update_general_config(Default::default()).unwrap();
        let payload = CString::new(
            r#"{"maxTaskNum":99,"nameConflict":"overwrite","preBlockNum":4,"autoSpeedUp":false,"preserveLastModified":true,"maxReassignSize":10,"speedLimitation":104857600,"proxyServer":"bad","recentCustomProxy":"http://127.0.0.1:7890","recentFolders":["/a",3,"/b"]}"#,
        )
        .unwrap();
        let set_raw = qw_ghost_general_config_set(payload.as_ptr());
        let set_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(set_raw).to_str().unwrap() }).unwrap();
        qw_free_string(set_raw);
        assert_eq!(set_json["success"], true);
        assert_eq!(set_json["config"]["maxTaskNum"], 10);
        assert_eq!(set_json["config"]["maxReassignSize"], 64);
        assert_eq!(set_json["config"]["nameConflict"], "overwrite");
        assert_eq!(set_json["config"]["autoSpeedUp"], false);
        assert_eq!(set_json["config"]["preserveLastModified"], true);
        assert_eq!(set_json["config"]["proxyServer"], "Auto");
        assert_eq!(
            set_json["config"]["recentCustomProxy"],
            "http://127.0.0.1:7890"
        );
        assert_eq!(set_json["config"]["recentFolders"], json!(["/a", "/b"]));

        let get_raw = qw_ghost_general_config_get();
        let get_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(get_raw).to_str().unwrap() }).unwrap();
        qw_free_string(get_raw);
        assert_eq!(get_json["success"], true);
        assert_eq!(get_json["config"], set_json["config"]);
        assert_eq!(
            engines::ghost::read_general_config_file(&path),
            engines::ghost::current_general_config()
        );

        let bad = CString::new("{broken").unwrap();
        let bad_raw = qw_ghost_general_config_set(bad.as_ptr());
        let bad_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(bad_raw).to_str().unwrap() }).unwrap();
        qw_free_string(bad_raw);
        assert_eq!(bad_json["success"], false);
        assert!(!engines::ghost::current_general_config().auto_speed_up);

        let reset =
            CString::new(engines::ghost::general_config_to_json(&Default::default())).unwrap();
        let reset_raw = qw_ghost_general_config_set(reset.as_ptr());
        qw_free_string(reset_raw);
        assert!(engines::ghost::current_general_config().auto_speed_up);
        assert_eq!(
            engines::ghost::current_general_config().max_reassign_size,
            512
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_checksum_computes_persists_and_reports_errors() {
        let dir = std::env::temp_dir().join(format!("qwget-checksum-engine-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Arc::new(Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap());
        let id = eng.add(
            "http://test/a.bin",
            dir.to_str().unwrap(),
            "a.bin",
            1,
            "http",
            "ghost",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        std::fs::write(dir.join("a.bin"), b"downloaded").unwrap();
        task.total.store(10, Ordering::Relaxed);
        task.done.store(10, Ordering::Relaxed);
        task.status.store(3, Ordering::Relaxed);
        eng.save(&task);

        assert!(eng.start_checksum(id, "not_a_hash").is_err());
        eng.start_checksum(id, "sha256").unwrap();
        let mut finished = false;
        for _ in 0..200 {
            let status = eng.checksum_status(id);
            if status["running"] == false && status["checksums"].get("sha256").is_some() {
                finished = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(finished, "checksum worker did not finish");
        let expected = "b7a8a844a613be796bc1892dc480f9d92c50d32a5713a87758e5c5addc4ec814";
        assert_eq!(
            task.checksums
                .lock()
                .unwrap()
                .get("sha256")
                .map(String::as_str),
            Some(expected)
        );
        let status = eng.checksum_status(id);
        assert_eq!(status["progress"], Value::Null);
        assert_eq!(status["checksums"]["sha256"], expected);
        assert_eq!(task_json(&task)["checksums"]["sha256"], expected);

        // 校验值随任务表持久化，重开后仍保留。
        let reopened = Arc::new(Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap());
        let loaded = reopened.tasks.lock().unwrap().get(&id).cloned().unwrap();
        assert_eq!(
            loaded
                .checksums
                .lock()
                .unwrap()
                .get("sha256")
                .map(String::as_str),
            Some(expected)
        );

        // 缺失文件：后台报「无法读取文件：…」，不写入校验值。
        let missing_id = eng.add(
            "http://test/missing.bin",
            dir.to_str().unwrap(),
            "missing.bin",
            1,
            "http",
            "ghost",
        );
        let missing = eng.tasks.lock().unwrap().get(&missing_id).cloned().unwrap();
        missing.status.store(3, Ordering::Relaxed);
        eng.start_checksum(missing_id, "md5").unwrap();
        let mut reported = false;
        for _ in 0..200 {
            let status = eng.checksum_status(missing_id);
            if status["running"] == false && !status["error"].is_null() {
                assert!(status["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("无法读取文件："));
                reported = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(reported, "missing-file checksum error not reported");
        assert!(missing.checksums.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffi_bili_config_roundtrip_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ghost_bili_config.json");
        engines::ghost::set_bili_config_store_path(path.clone());
        engines::ghost::update_bili_config(Default::default()).unwrap();

        let payload = CString::new(
            r#"{"userCookie":"SESSDATA=x","defaultQuality":120,"defaultAudioQuality":30251,"defaultDanmaku":"xml","alternativeQuality":"min"}"#,
        )
        .unwrap();
        let set_raw = qw_ghost_bili_config_set(payload.as_ptr());
        let set_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(set_raw).to_str().unwrap() }).unwrap();
        qw_free_string(set_raw);
        assert_eq!(set_json["success"], true);
        assert_eq!(set_json["config"]["defaultQuality"], 120);
        assert_eq!(set_json["config"]["defaultAudioQuality"], 30251);
        assert_eq!(set_json["config"]["defaultDanmaku"], "xml");
        assert_eq!(set_json["config"]["alternativeQuality"], "min");

        let get_raw = qw_ghost_bili_config_get();
        let get_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(get_raw).to_str().unwrap() }).unwrap();
        qw_free_string(get_raw);
        assert_eq!(get_json["success"], true);
        assert_eq!(get_json["config"], set_json["config"]);
        assert_eq!(
            engines::ghost::read_bili_config_file(&path),
            engines::ghost::current_bili_config()
        );

        let bad = CString::new(r#"{"defaultQuality":999,"defaultDanmaku":"bad"}"#).unwrap();
        let bad_raw = qw_ghost_bili_config_set(bad.as_ptr());
        let bad_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(bad_raw).to_str().unwrap() }).unwrap();
        qw_free_string(bad_raw);
        assert_eq!(bad_json["success"], true);
        assert_eq!(bad_json["config"]["defaultQuality"], 80);
        assert_eq!(bad_json["config"]["defaultDanmaku"], "none");
    }

    #[test]
    fn ffi_category_config_roundtrip_and_persistence() {
        let dir = std::env::temp_dir().join(format!("qwget-category-ffi-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ghost_category_config.json");
        engines::ghost::set_category_config_store_path(path.clone());
        engines::ghost::update_category_config(Default::default()).unwrap();
        let payload = CString::new(
            r#"{"isCategoryEnabled":false,"categories":[{"categoryId":"cat_custom","name":"电子书","icon":"BOOK","extensions":[".EPUB"," epub "],"folder":"{default}/Books"}]}"#,
        )
        .unwrap();
        let set_raw = qw_ghost_category_config_set(payload.as_ptr());
        let set_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(set_raw).to_str().unwrap() }).unwrap();
        qw_free_string(set_raw);
        assert_eq!(set_json["success"], true);
        assert_eq!(set_json["config"]["isCategoryEnabled"], false);
        assert_eq!(
            set_json["config"]["categories"][0]["categoryId"],
            "cat_custom"
        );
        assert_eq!(
            set_json["config"]["categories"][0]["extensions"],
            json!(["epub"])
        );
        assert_eq!(
            set_json["config"]["categories"][0]["folder"],
            "{default}/Books"
        );

        let get_raw = qw_ghost_category_config_get();
        let get_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(get_raw).to_str().unwrap() }).unwrap();
        qw_free_string(get_raw);
        assert_eq!(get_json["success"], true);
        assert_eq!(get_json["config"], set_json["config"]);
        assert_eq!(
            engines::ghost::read_category_config_file(&path),
            engines::ghost::current_category_config()
        );

        let bad = CString::new("{broken").unwrap();
        let bad_raw = qw_ghost_category_config_set(bad.as_ptr());
        let bad_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(bad_raw).to_str().unwrap() }).unwrap();
        qw_free_string(bad_raw);
        assert_eq!(bad_json["success"], false);
        assert_eq!(
            engines::ghost::current_category_config().categories.len(),
            1
        );

        // 空分类列表按上游回落 8 组默认分类。
        let reset = CString::new(r#"{"isCategoryEnabled":false,"categories":[]}"#).unwrap();
        let reset_raw = qw_ghost_category_config_set(reset.as_ptr());
        let reset_json: Value =
            serde_json::from_str(unsafe { CStr::from_ptr(reset_raw).to_str().unwrap() }).unwrap();
        qw_free_string(reset_raw);
        assert_eq!(
            reset_json["config"]["categories"].as_array().unwrap().len(),
            8
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn end_to_end_ab_engine_task() {
        use std::sync::atomic::AtomicBool;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32)).map(|i| (i % 251) as u8).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let body2 = body.clone();
        let th = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(150)) {
                    let range = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Range"))
                        .map(|h| h.value.as_str().to_string());
                    let mut start = 0usize;
                    let mut end = body2.len() - 1;
                    let mut partial = false;
                    if let Some(r) = range {
                        if let Some(spec) = r.strip_prefix("bytes=") {
                            let mut it = spec.split('-');
                            start = it.next().unwrap_or("0").parse().unwrap_or(0);
                            end = it
                                .next()
                                .filter(|v| !v.is_empty())
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(body2.len() - 1);
                            end = end.min(body2.len() - 1);
                            partial = true;
                        }
                    }
                    if start > end {
                        let _ = req.respond(
                            tiny_http::Response::empty(416).with_header(
                                tiny_http::Header::from_bytes(
                                    &b"Content-Range"[..],
                                    format!("bytes */{}", body2.len()).as_bytes(),
                                )
                                .unwrap(),
                            ),
                        );
                        continue;
                    }
                    let slice = body2[start..=end].to_vec();
                    let mut resp = tiny_http::Response::from_data(slice).with_header(
                        tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..])
                            .unwrap(),
                    );
                    if partial {
                        resp = resp.with_status_code(206).with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Range"[..],
                                format!("bytes {}-{}/{}", start, end, body2.len()).as_bytes(),
                            )
                            .unwrap(),
                        );
                    }
                    let _ = req.respond(resp);
                }
            }
        });

        let root = std::env::temp_dir().join(format!("qwget-ab-task-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{addr}/file.bin"),
            download_dir.to_str().unwrap(),
            "file.bin",
            4,
            "http",
            "ab",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        // 第一次先暂停：执行线程应在启动前退出并保留暂停状态。
        task.pause.store(true, Ordering::Relaxed);
        run_ab_task(eng.clone(), task.clone());
        assert_eq!(task.status.load(Ordering::Relaxed), 2);
        assert_eq!(task.done.load(Ordering::Relaxed), 0);

        task.pause.store(false, Ordering::Relaxed);
        task.stop.store(false, Ordering::Relaxed);
        task.status.store(1, Ordering::Relaxed);
        run_ab_task(eng.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        let error = task.error.lock().unwrap().clone();
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "ab task failed: {error}");
        assert_eq!(task.done.load(Ordering::Relaxed), body.len() as u64);
        assert!(!download_dir.join(".qwget-ab").join("1.json").exists());
        let got = std::fs::read(download_dir.join("file.bin")).unwrap();
        assert_eq!(got, body);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_jdownloader_proxies_accepts_single_and_array() {
        let single = parse_jdownloader_proxy_datas(&serde_json::json!({
            "type": "http", "host": "127.0.0.1", "port": 8080
        }))
        .unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].proxy.port, 8080);
        let list = parse_jdownloader_proxy_datas(&serde_json::json!([
            {"type": "http", "host": "a", "port": 1},
            {"type": "socks5", "host": "b", "port": 2}
        ]))
        .unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[1].proxy.proxy_type,
            engines::jdownloader::ProxyType::Socks5
        );
        assert!(parse_jdownloader_proxy_datas(&serde_json::json!([])).is_err());
        let err = parse_jdownloader_proxy_datas(&serde_json::json!([
            {"type": "http", "host": "a", "port": 1},
            {"type": "http", "host": "missing-port"}
        ]))
        .unwrap_err();
        assert!(err.contains("proxies[1]"), "{err}");
    }

    fn unused_local_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    fn spawn_407_proxy() -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(100)) {
                    let _ = request.respond(tiny_http::Response::empty(407));
                }
            }
        });
        (format!("127.0.0.1:{}", addr.port()), stop, handle)
    }

    #[test]
    fn end_to_end_jdownloader_applies_original_last_modified_mtime() {
        let body: Vec<u8> = (0..(48 * 1024u32)).map(|i| (i % 211) as u8).collect();
        let (origin_url, stop_origin, origin_thread) = spawn_range_test_server(body.clone(), None);
        let root = std::env::temp_dir().join(format!("qwget-jd-mtime-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let header_time = httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap();

        // 1) 仅开启 useOriginalLastModified：写回 Last-Modified 头。
        let id = eng.add(
            &format!("{origin_url}/file.bin"),
            download_dir.to_str().unwrap(),
            "file-header.bin",
            1,
            "http",
            "jdownloader",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        *task.options.lock().unwrap() = serde_json::json!({
            "useOriginalLastModified": true
        })
        .to_string();
        run_jdownloader_task(eng.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        let error = task.error.lock().unwrap().clone();
        assert_eq!(status, 3, "jdownloader mtime task failed: {error}");
        assert_eq!(
            std::fs::read(download_dir.join("file-header.bin")).unwrap(),
            body
        );
        assert_eq!(
            std::fs::metadata(download_dir.join("file-header.bin"))
                .unwrap()
                .modified()
                .unwrap(),
            header_time
        );

        // 2) DownloadLink.lastModifiedTimestamp 优先于响应头。
        let id = eng.add(
            &format!("{origin_url}/file.bin"),
            download_dir.to_str().unwrap(),
            "file-link-ts.bin",
            1,
            "http",
            "jdownloader",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        *task.options.lock().unwrap() = serde_json::json!({
            "useOriginalLastModified": true,
            "lastModifiedTimestamp": 1700000000000i64
        })
        .to_string();
        run_jdownloader_task(eng.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        let error = task.error.lock().unwrap().clone();
        assert_eq!(status, 3, "jdownloader link timestamp task failed: {error}");
        assert_eq!(
            std::fs::metadata(download_dir.join("file-link-ts.bin"))
                .unwrap()
                .modified()
                .unwrap(),
            std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
        );

        // 3) 默认不开启时写当前时间（不使用 2015 头）。
        let id = eng.add(
            &format!("{origin_url}/file.bin"),
            download_dir.to_str().unwrap(),
            "file-current.bin",
            1,
            "http",
            "jdownloader",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        run_jdownloader_task(eng.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        let error = task.error.lock().unwrap().clone();
        assert_eq!(status, 3, "jdownloader default mtime task failed: {error}");
        stop_origin.store(true, Ordering::Relaxed);
        let _ = origin_thread.join();
        let modified = std::fs::metadata(download_dir.join("file-current.bin"))
            .unwrap()
            .modified()
            .unwrap();
        assert!(modified > header_time);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_jdownloader_proxy_rotation_bans_dead_and_407_proxies() {
        let body: Vec<u8> = (0..(128 * 1024u32)).map(|i| (i % 239) as u8).collect();
        let (live_url, stop_live, live_thread) = spawn_range_test_server(body.clone(), None);
        let live_port: i32 = url::Url::parse(&live_url).unwrap().port().unwrap() as i32;
        let dead_port = unused_local_port();
        let (auth_host, stop_auth, auth_thread) = spawn_407_proxy();
        let auth_port: i32 = auth_host.split(':').nth(1).unwrap().parse().unwrap();

        let root = std::env::temp_dir().join(format!("qwget-jd-proxy-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            "http://origin.invalid/file.bin",
            download_dir.to_str().unwrap(),
            "file.bin",
            2,
            "http",
            "jdownloader",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        *task.options.lock().unwrap() = serde_json::json!({
            "proxies": [
                {"type": "http", "host": "127.0.0.1", "port": dead_port},
                {"type": "http", "host": "127.0.0.1", "port": auth_port},
                {"type": "http", "host": "127.0.0.1", "port": live_port}
            ]
        })
        .to_string();
        run_jdownloader_task(eng.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        let error = task.error.lock().unwrap().clone();
        stop_live.store(true, Ordering::Relaxed);
        stop_auth.store(true, Ordering::Relaxed);
        let _ = live_thread.join();
        let _ = auth_thread.join();
        assert_eq!(status, 3, "jdownloader proxy rotation failed: {error}");
        assert_eq!(task.done.load(Ordering::Relaxed), body.len() as u64);
        let got = std::fs::read(download_dir.join("file.bin")).unwrap();
        assert_eq!(got, body);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_jdownloader_proxy_falls_back_direct_when_all_banned() {
        let body: Vec<u8> = (0..(64 * 1024u32)).map(|i| (i % 197) as u8).collect();
        let (origin_url, stop_origin, origin_thread) = spawn_range_test_server(body.clone(), None);
        let dead_port = unused_local_port();
        let root = std::env::temp_dir().join(format!("qwget-jd-proxy-direct-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{origin_url}/file.bin"),
            download_dir.to_str().unwrap(),
            "file.bin",
            1,
            "http",
            "jdownloader",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        *task.options.lock().unwrap() = serde_json::json!({
            "proxy": {"type": "http", "host": "127.0.0.1", "port": dead_port}
        })
        .to_string();
        run_jdownloader_task(eng.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        let error = task.error.lock().unwrap().clone();
        stop_origin.store(true, Ordering::Relaxed);
        let _ = origin_thread.join();
        assert_eq!(status, 3, "jdownloader direct fallback failed: {error}");
        let got = std::fs::read(download_dir.join("file.bin")).unwrap();
        assert_eq!(got, body);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_jdownloader_engine_task() {
        let body: Vec<u8> = (0..(1024 * 1024u32)).map(|i| (i % 241) as u8).collect();
        let (addr, stop, th) = spawn_range_test_server(body.clone(), None);
        let root = std::env::temp_dir().join(format!("qwget-jd-task-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{addr}/file.bin"),
            download_dir.to_str().unwrap(),
            "file.bin",
            4,
            "http",
            "jdownloader",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        run_jdownloader_task(eng.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        let error = task.error.lock().unwrap().clone();
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "jdownloader task failed: {error}");
        assert_eq!(task.done.load(Ordering::Relaxed), body.len() as u64);
        let got = std::fs::read(download_dir.join("file.bin")).unwrap();
        assert_eq!(got, body);
        assert!(!download_dir.join("file.bin.part").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_jdownloader_pause_and_resume_keeps_partial() {
        let body: Vec<u8> = (0..(512 * 1024u32)).map(|i| (i % 233) as u8).collect();
        let (addr, stop, th) =
            spawn_range_test_server(body.clone(), Some((16 * 1024, Duration::from_millis(15))));
        let root = std::env::temp_dir().join(format!("qwget-jd-pause-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{addr}/file.bin"),
            download_dir.to_str().unwrap(),
            "file.bin",
            2,
            "http",
            "jdownloader",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        task.status.store(1, Ordering::Relaxed);
        let eng_thread = eng.clone();
        let task_thread = task.clone();
        let runner = thread::spawn(move || {
            run_jdownloader_task(eng_thread, task_thread);
        });
        let mut observed_progress = 0u64;
        for _ in 0..200 {
            thread::sleep(Duration::from_millis(20));
            observed_progress = task.done.load(Ordering::Relaxed);
            if observed_progress > 0 {
                break;
            }
        }
        assert!(observed_progress > 0, "download did not make progress");
        task.pause.store(true, Ordering::Relaxed);
        let _ = runner.join();
        assert_eq!(task.status.load(Ordering::Relaxed), 2);
        let part = download_dir.join("file.bin.part");
        assert!(part.exists(), "paused download should keep .part");
        let partial_len = std::fs::metadata(&part).unwrap().len();
        assert!(partial_len > 0 && partial_len < body.len() as u64);

        // 恢复：同一任务从 .part 发 Range 继续，完成后 rename 并删除 .part。
        task.pause.store(false, Ordering::Relaxed);
        task.stop.store(false, Ordering::Relaxed);
        task.status.store(1, Ordering::Relaxed);
        run_jdownloader_task(eng.clone(), task.clone());
        let status = task.status.load(Ordering::Relaxed);
        let error = task.error.lock().unwrap().clone();
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "resumed jdownloader task failed: {error}");
        assert_eq!(task.done.load(Ordering::Relaxed), body.len() as u64);
        assert_eq!(std::fs::read(download_dir.join("file.bin")).unwrap(), body);
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 本地 Range 测试源：探测（bytes=1-1）与分片下载共用。
    fn serve_ghost_range_body(
        body: Vec<u8>,
    ) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        serve_ghost_range_body_capturing(body, None)
    }

    fn serve_ghost_range_body_capturing(
        body: Vec<u8>,
        captured: Option<Arc<std::sync::Mutex<Vec<Vec<(String, String)>>>>>,
    ) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let th = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(150)) {
                    if let Some(log) = &captured {
                        log.lock().unwrap().push(
                            req.headers()
                                .iter()
                                .map(|h| {
                                    (
                                        h.field.as_str().as_str().to_ascii_lowercase(),
                                        h.value.as_str().to_string(),
                                    )
                                })
                                .collect(),
                        );
                    }
                    let range = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Range"))
                        .map(|h| h.value.as_str().to_string());
                    let mut start = 0usize;
                    let mut end = body.len() - 1;
                    let mut partial = false;
                    if let Some(r) = range {
                        if let Some(spec) = r.strip_prefix("bytes=") {
                            let mut it = spec.split('-');
                            start = it.next().unwrap_or("0").parse().unwrap_or(0);
                            end = it
                                .next()
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(body.len() - 1);
                            end = end.min(body.len() - 1);
                            partial = true;
                        }
                    }
                    if start > end || start >= body.len() {
                        let _ = req.respond(tiny_http::Response::empty(416));
                        continue;
                    }
                    let slice = body[start..=end].to_vec();
                    let mut resp = tiny_http::Response::from_data(slice)
                        .with_header(
                            tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..])
                                .unwrap(),
                        )
                        .with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Type"[..],
                                &b"application/octet-stream"[..],
                            )
                            .unwrap(),
                        );
                    if partial {
                        resp = resp.with_status_code(206).with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Range"[..],
                                format!("bytes {}-{}/{}", start, end, body.len()).as_bytes(),
                            )
                            .unwrap(),
                        );
                    }
                    let _ = req.respond(resp);
                }
            }
        });
        (addr, stop, th)
    }

    #[test]
    fn ghost_chain_unwraps_thunder_link_and_downloads_http() {
        use base64::Engine as _;
        let body: Vec<u8> = (0..40_000u32).map(|i| (i % 241) as u8).collect();
        let (addr, stop, th) = serve_ghost_range_body(body.clone());
        let inner = format!("{addr}/inner.bin");
        let wrapped = format!(
            "thunder://{}",
            base64::engine::general_purpose::STANDARD.encode(format!("AA{inner}ZZ").as_bytes())
        );
        let dir = std::env::temp_dir().join(format!("qwget-ghost-chain-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &wrapped,
            dir.to_str().unwrap(),
            "inner.bin",
            4,
            "http",
            "ghost",
        );
        eng.start(id);
        let mut done = false;
        for _ in 0..120 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            if t.status.load(Ordering::Relaxed) == 3 {
                done = true;
                break;
            }
            if t.status.load(Ordering::Relaxed) == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert!(done, "thunder task did not finish: {:?}", eng.list());
        assert_eq!(std::fs::read(dir.join("inner.bin")).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_chain_rejects_unsupported_scheme() {
        let dir = std::env::temp_dir().join(format!("qwget-ghost-chain-bad-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            "unsupported-scheme://example.com/file.bin",
            dir.to_str().unwrap(),
            "unsupported.bin",
            4,
            "http",
            "ghost",
        );
        eng.start(id);
        let mut status = 1;
        for _ in 0..60 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            status = t.status.load(Ordering::Relaxed);
            if status == 4 {
                assert_eq!(*t.error.lock().unwrap(), "不支持该链接");
                break;
            }
        }
        assert_eq!(status, 4, "unsupported scheme should fail as unsupported");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_chain_runs_ftp_task() {
        use engines::ghost::ftp::{test_files_map, TestFtpServer, TestFtpServerConfig};
        let content: Vec<u8> = (0..120_000u32).map(|i| (i % 239) as u8).collect();
        let server = TestFtpServer::start(TestFtpServerConfig {
            files: test_files_map(&[("/pub/data.bin", &content)]),
            ..TestFtpServerConfig::default()
        });
        let dir = std::env::temp_dir().join(format!("qwget-ghost-ftp-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &server.url("/pub/data.bin"),
            dir.to_str().unwrap(),
            "data.bin",
            4,
            "http",
            "ghost",
        );
        eng.start(id);
        let mut status = 1;
        let mut error = String::new();
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            status = t.status.load(Ordering::Relaxed);
            error = t.error.lock().unwrap().clone();
            if status == 3 || status == 4 {
                break;
            }
        }
        assert_eq!(status, 3, "ftp chain task failed: {error}");
        assert_eq!(std::fs::read(dir.join("data.bin")).unwrap(), content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_chain_forwards_saved_headers_to_probe_and_download() {
        let body: Vec<u8> = (0..120_000u32).map(|i| (i % 239) as u8).collect();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, stop, th) =
            serve_ghost_range_body_capturing(body.clone(), Some(captured.clone()));
        let dir = std::env::temp_dir().join(format!("qwget-ghost-headers-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/headers.bin"),
            dir.to_str().unwrap(),
            "headers.bin",
            2,
            "http",
            "ghost",
        );
        eng.set_task_options(
            id,
            r#"{"headers":{"X-QW-Test":"hello","X-QW-Token":"abc123"}}"#,
        );
        eng.start(id);
        let mut status = 1;
        let mut error = String::new();
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            status = t.status.load(Ordering::Relaxed);
            error = t.error.lock().unwrap().clone();
            if status == 3 || status == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "ghost header task failed: {error}");
        assert_eq!(std::fs::read(dir.join("headers.bin")).unwrap(), body);
        let log = captured.lock().unwrap().clone();
        assert!(
            log.len() >= 2,
            "expected probe + download requests: {}",
            log.len()
        );
        for headers in &log {
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "x-qw-test" && v == "hello"),
                "missing custom header in {headers:?}"
            );
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "x-qw-token" && v == "abc123"),
                "missing custom header in {headers:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_http_step_lets_request_headers_override_preset_headers() {
        use engines::ghost::{
            base_headers, build_task, RemoteFile, RunHooks, TaskOptions, TaskStatus,
        };
        let body: Vec<u8> = (0..4096u32).map(|i| (i % 239) as u8).collect();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, stop, th) =
            serve_ghost_range_body_capturing(body.clone(), Some(captured.clone()));
        let dir = std::env::temp_dir().join(format!("qwget-ghost-preset-headers-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let mut options = TaskOptions::new(format!("{addr}/preset.bin"));
        options.output_folder = dir.clone();
        options.headers = base_headers();
        options.file = Some(RemoteFile::new(
            "preset.bin",
            body.len() as u64,
            true,
            "",
            "application/octet-stream",
        ));
        let mut task = build_task(&options).unwrap();
        assert_eq!(task.step.base.status, engines::ghost::TaskStatus::Waiting);
        task.task.set_status(TaskStatus::Running);
        let outcome = task.step.run(RunHooks::default()).unwrap();
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(outcome, engines::ghost::RunOutcome::Completed);
        assert_eq!(std::fs::read(dir.join("preset.bin")).unwrap(), body);
        let log = captured.lock().unwrap().clone();
        assert!(!log.is_empty());
        for headers in &log {
            let accept_encoding: Vec<&str> = headers
                .iter()
                .filter(|(k, _)| k == "accept-encoding")
                .map(|(_, v)| v.as_str())
                .collect();
            assert_eq!(accept_encoding, vec!["identity"], "headers: {headers:?}");
            assert!(headers
                .iter()
                .any(|(k, v)| k == "cookie" && v == "down_ip=1"));
            assert!(headers
                .iter()
                .any(|(k, v)| k == "accept-language" && v == "zh-CN,zh;q=0.9"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_task_options_override_identity_and_subworker_count() {
        let body: Vec<u8> = (0..9000u32).map(|i| (i % 239) as u8).collect();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, stop, th) =
            serve_ghost_range_body_capturing(body.clone(), Some(captured.clone()));
        let dir = std::env::temp_dir().join(format!("qwget-ghost-task-options-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/opts.bin"),
            dir.to_str().unwrap(),
            "opts.bin",
            8,
            "http",
            "ghost",
        );
        eng.set_task_options(
            id,
            r#"{"clientProfile":"raw","userAgent":"CustomUA/9.9","sourceUserAgent":"SourceUA","subworkerCount":1}"#,
        );
        eng.start(id);
        let mut status = 1;
        let mut error = String::new();
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            status = t.status.load(Ordering::Relaxed);
            error = t.error.lock().unwrap().clone();
            if status == 3 || status == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "ghost task options failed: {error}");
        assert_eq!(std::fs::read(dir.join("opts.bin")).unwrap(), body);
        let log = captured.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "probe + one subworker request: {log:?}");
        for headers in &log {
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "user-agent" && v == "CustomUA/9.9"),
                "custom userAgent missing in {headers:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_http_relink_downloads_same_file_from_new_url() {
        use engines::ghost::{build_task, RemoteFile, RunHooks, TaskOptions, TaskStatus};
        let body = vec![b'R'; 4096];
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (old_addr, old_stop, old_th) = serve_ghost_range_body(body.clone());
        let (new_addr, new_stop, new_th) =
            serve_ghost_range_body_capturing(body.clone(), Some(captured.clone()));
        let dir = std::env::temp_dir().join(format!("qwget-ghost-relink-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let make = |addr: &str| {
            let mut options = TaskOptions::new(format!("{addr}/same.bin"));
            options.output_folder = dir.clone();
            options.file = Some(RemoteFile::new(
                "same.bin",
                body.len() as u64,
                true,
                "",
                "application/octet-stream",
            ));
            build_task(&options).unwrap()
        };
        let mut old_task = make(&old_addr);
        let new_task = make(&new_addr);
        old_task.relink(&new_task).unwrap();
        assert_eq!(old_task.task.url, new_task.task.url);
        assert_eq!(old_task.step.base.status, TaskStatus::Waiting);
        let outcome = old_task.step.run(RunHooks::default()).unwrap();
        assert_eq!(outcome, engines::ghost::RunOutcome::Completed);
        assert_eq!(std::fs::read(dir.join("same.bin")).unwrap(), body);
        assert!(
            !captured.lock().unwrap().is_empty(),
            "download should hit the new URL after relink"
        );
        old_stop.store(true, Ordering::Relaxed);
        new_stop.store(true, Ordering::Relaxed);
        let _ = old_th.join();
        let _ = new_th.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_completed_tasks_removed_only_when_enabled() {
        let dir = std::env::temp_dir().join(format!("qwget-missing-task-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let missing_id = eng.add(
            "https://example.com/missing.bin",
            dir.to_str().unwrap(),
            "missing.bin",
            1,
            "http",
            "ghost",
        );
        let kept_id = eng.add(
            "https://example.com/kept.bin",
            dir.to_str().unwrap(),
            "kept.bin",
            1,
            "http",
            "ghost",
        );
        std::fs::write(dir.join("kept.bin"), b"ok").unwrap();
        for id in [missing_id, kept_id] {
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            t.status.store(3, Ordering::Relaxed);
            t.total.store(2, Ordering::Relaxed);
        }
        eng.remove_missing_tasks(false);
        assert_eq!(eng.tasks.lock().unwrap().len(), 2);
        eng.remove_missing_tasks(true);
        let tasks = eng.tasks.lock().unwrap();
        assert!(!tasks.contains_key(&missing_id));
        assert!(tasks.contains_key(&kept_id));
        drop(tasks);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_relink_validates_size_and_downloads_from_new_url() {
        let body = vec![b'L'; 4096];
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (old_addr, old_stop, old_th) = serve_ghost_range_body(body.clone());
        let (new_addr, new_stop, new_th) =
            serve_ghost_range_body_capturing(body.clone(), Some(captured.clone()));
        let (other_addr, other_stop, other_th) = serve_ghost_range_body(vec![b'X'; 2048]);
        let dir = std::env::temp_dir().join(format!("qwget-engine-relink-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{old_addr}/same.bin"),
            dir.to_str().unwrap(),
            "same.bin",
            2,
            "http",
            "ghost",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        task.total.store(body.len() as u64, Ordering::Relaxed);
        task.status.store(2, Ordering::Relaxed);

        let error = eng
            .relink(id, &format!("{other_addr}/other.bin"))
            .unwrap_err();
        assert!(error.contains("新链接的内容与原任务不同"), "{error}");
        assert!(eng
            .tasks
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .url
            .starts_with(&old_addr));

        eng.relink(id, &format!("{new_addr}/renamed.bin")).unwrap();
        {
            let tasks = eng.tasks.lock().unwrap();
            let updated = tasks.get(&id).unwrap();
            assert_eq!(updated.url, format!("{new_addr}/renamed.bin"));
            assert_eq!(updated.name, "same.bin");
            assert_eq!(updated.status.load(Ordering::Relaxed), 2);
            assert!(!updated.options.lock().unwrap().contains("headers"));
        }
        let db_url: String = eng
            .db
            .lock()
            .unwrap()
            .query_row("SELECT url FROM tasks WHERE id=?1", [id], |row| row.get(0))
            .unwrap();
        assert_eq!(db_url, format!("{new_addr}/renamed.bin"));

        eng.start(id);
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut status = 2;
        while Instant::now() < deadline {
            let current = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            status = current.status.load(Ordering::Relaxed);
            if status == 3 || status == 4 {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        assert_eq!(status, 3);
        assert_eq!(std::fs::read(dir.join("same.bin")).unwrap(), body);
        assert!(
            !captured.lock().unwrap().is_empty(),
            "resumed download should hit the new URL"
        );
        old_stop.store(true, Ordering::Relaxed);
        new_stop.store(true, Ordering::Relaxed);
        other_stop.store(true, Ordering::Relaxed);
        let _ = old_th.join();
        let _ = new_th.join();
        let _ = other_th.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manual_queue_limits_global_concurrency_and_prunes_canceled() {
        let body = vec![b'M'; 512 * 1024];
        let (addr, stop, th) = serve_ghost_range_body(body.clone());
        let dir = std::env::temp_dir().join(format!("qwget-manual-queue-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        eng.set_max_concurrent_downloads(1);
        let id1 = eng.add(
            &format!("{addr}/one.bin"),
            dir.to_str().unwrap(),
            "one.bin",
            2,
            "http",
            "ghost",
        );
        let id2 = eng.add(
            &format!("{addr}/two.bin"),
            dir.to_str().unwrap(),
            "two.bin",
            2,
            "http",
            "ghost",
        );
        let id3 = eng.add(
            &format!("{addr}/three.bin"),
            dir.to_str().unwrap(),
            "three.bin",
            2,
            "http",
            "ghost",
        );
        eng.start(id1);
        eng.start(id2);
        eng.start(id3);
        let status = |id: i64| {
            eng.tasks
                .lock()
                .unwrap()
                .get(&id)
                .unwrap()
                .status
                .load(Ordering::Relaxed)
        };
        assert_eq!(status(id1), 1, "first task should start immediately");
        assert_eq!(status(id2), 0, "second task should wait for a global slot");
        assert_eq!(status(id3), 0, "third task should wait for a global slot");
        let queue = eng.manual_queue_status_json();
        assert_eq!(queue["maxConcurrent"], 1);
        assert_eq!(queue["active"].as_array().unwrap().len(), 1);
        assert!(queue["pending"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(id2)));
        assert!(queue["pending"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(id3)));

        // 取消排队中的任务后应立即从手动队列摘除，后续不再被启动。
        eng.cancel(id2, false);
        let queue = eng.manual_queue_status_json();
        assert!(!queue["total"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(id2)));
        assert_eq!(status(id2), 5);

        // 提高上限后应立刻补足活动任务（跳过已取消的 id2）。
        eng.set_max_concurrent_downloads(2);
        assert_eq!(
            status(id3),
            1,
            "raising limit should start next pending task"
        );
        let mut final_status = (status(id1), status(id3));
        for _ in 0..200 {
            final_status = (status(id1), status(id3));
            if final_status.0 == 3 && final_status.1 == 3 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(final_status, (3, 3));
        assert_eq!(status(id2), 5);
        assert_eq!(std::fs::read(dir.join("one.bin")).unwrap(), body);
        assert_eq!(std::fs::read(dir.join("three.bin")).unwrap(), body);
        assert!(!dir.join("two.bin").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_chain_runs_zip_parser_and_downloads_archive() {
        use std::io::Write as _;
        use zip::write::SimpleFileOptions;
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            writer
                .start_file("readme.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"hello ghost zip").unwrap();
            writer.finish().unwrap();
        }
        let archive = cursor.into_inner();
        let (addr, stop, th) = serve_ghost_range_body(archive.clone());
        let dir = std::env::temp_dir().join(format!("qwget-ghost-zip-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/archive.zip"),
            dir.to_str().unwrap(),
            "archive.zip",
            4,
            "http",
            "ghost",
        );
        eng.start(id);
        let mut status = 1;
        let mut error = String::new();
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            status = t.status.load(Ordering::Relaxed);
            error = t.error.lock().unwrap().clone();
            if status == 3 || status == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "zip chain task failed: {error}");
        assert_eq!(std::fs::read(dir.join("archive.zip")).unwrap(), archive);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_chain_runs_video_parser_for_mp4() {
        let body = engines::ghost::ffmpeg::build_progressive_mp4(true, 0);
        let (addr, stop, th) = serve_ghost_range_body(body.clone());
        let dir = std::env::temp_dir().join(format!("qwget-ghost-video-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/clip.mp4"),
            dir.to_str().unwrap(),
            "clip.mp4",
            4,
            "http",
            "ghost",
        );
        eng.start(id);
        let mut status = 1;
        let mut error = String::new();
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            status = t.status.load(Ordering::Relaxed);
            error = t.error.lock().unwrap().clone();
            if status == 3 || status == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "video chain task failed: {error}");
        assert_eq!(std::fs::read(dir.join("clip.mp4")).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn run_ghost_chain_local(
        body: Vec<u8>,
        file_name: &str,
        dir_name: &str,
    ) -> (u8, String, std::path::PathBuf) {
        run_ghost_chain_local_named(body, file_name, file_name, dir_name)
    }

    fn run_ghost_chain_local_named(
        body: Vec<u8>,
        file_name: &str,
        task_name: &str,
        dir_name: &str,
    ) -> (u8, String, std::path::PathBuf) {
        let (addr, stop, th) = serve_ghost_range_body(body);
        let dir = std::env::temp_dir().join(format!("qwget-{dir_name}-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/{file_name}"),
            dir.to_str().unwrap(),
            task_name,
            4,
            "http",
            "ghost",
        );
        eng.start(id);
        let mut status = 1;
        let mut error = String::new();
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(100));
            let t = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
            status = t.status.load(Ordering::Relaxed);
            error = t.error.lock().unwrap().clone();
            if status == 3 || status == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        (status, error, dir)
    }

    #[test]
    fn ghost_chain_respects_custom_task_name() {
        use std::io::Write as _;
        use zip::write::SimpleFileOptions;
        // 压缩包：探测名 archive.zip，但应用侧填写了 custom.zip，应落盘 custom.zip。
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            writer
                .start_file("readme.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"custom name zip").unwrap();
            writer.finish().unwrap();
        }
        let archive = cursor.into_inner();
        let (status, error, dir) = run_ghost_chain_local_named(
            archive.clone(),
            "archive.zip",
            "custom.zip",
            "ghost-name-zip",
        );
        assert_eq!(status, 3, "custom-name zip failed: {error}");
        assert_eq!(std::fs::read(dir.join("custom.zip")).unwrap(), archive);
        assert!(!dir.join("archive.zip").exists());
        let _ = std::fs::remove_dir_all(&dir);

        // 视频：探测名 clip.mp4，任务名 renamed.mp4，应落盘 renamed.mp4。
        let body = engines::ghost::ffmpeg::build_progressive_mp4(true, 0);
        let (status, error, dir) = run_ghost_chain_local_named(
            body.clone(),
            "clip.mp4",
            "renamed.mp4",
            "ghost-name-video",
        );
        assert_eq!(status, 3, "custom-name video failed: {error}");
        assert_eq!(std::fs::read(dir.join("renamed.mp4")).unwrap(), body);
        assert!(!dir.join("clip.mp4").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_chain_falls_back_to_http_for_broken_zip() {
        // 后缀是 .zip 但内容不是合法压缩包：ZipParser.parse 失败后按普通文件下载。
        let body: Vec<u8> = (0..20_000u32).map(|i| (i % 239) as u8).collect();
        let (status, error, dir) =
            run_ghost_chain_local(body.clone(), "broken.zip", "ghost-badzip");
        assert_eq!(status, 3, "broken zip fallback failed: {error}");
        assert_eq!(std::fs::read(dir.join("broken.zip")).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghost_chain_falls_back_to_http_for_invalid_mp4() {
        // 后缀是 .mp4 但容器解析失败：VideoParser.parse 失败后按普通文件下载。
        let body = b"not an mp4 container".repeat(800);
        let (status, error, dir) =
            run_ghost_chain_local(body.clone(), "broken.mp4", "ghost-badvideo");
        assert_eq!(status, 3, "invalid mp4 fallback failed: {error}");
        assert_eq!(std::fs::read(dir.join("broken.mp4")).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn task_request_options_parses_headers_cookie_and_credentials() {
        let parsed = parse_task_request_options(
            r#"{"headers":{"X-Test":"abc","Referer":"https://example.com/"},"cookie":"sid=1","authInfo":{"userName":"alice","password":"secret"}}"#,
        );
        assert_eq!(
            parsed.headers,
            Some(HashMap::from([
                ("X-Test".to_string(), "abc".to_string()),
                ("Referer".to_string(), "https://example.com/".to_string()),
            ]))
        );
        assert_eq!(parsed.cookie.as_deref(), Some("sid=1"));
        assert_eq!(parsed.username.as_deref(), Some("alice"));
        assert_eq!(parsed.password.as_deref(), Some("secret"));

        // 蛇形 auth_info 与顶层 username/password 也接受；空串忽略。
        let parsed = parse_task_request_options(
            r#"{"auth_info":{"user_name":"bob","password":""},"password":"pw"}"#,
        );
        assert_eq!(parsed.headers, None);
        assert_eq!(parsed.cookie, None);
        assert_eq!(parsed.username.as_deref(), Some("bob"));
        assert_eq!(parsed.password.as_deref(), Some("pw"));

        let parsed = parse_task_request_options(r#"{"username":"carol"}"#);
        assert_eq!(parsed.username.as_deref(), Some("carol"));
        assert_eq!(parsed.password, None);

        assert_eq!(
            parse_task_request_options("not-json"),
            TaskRequestOptions::default()
        );
        assert_eq!(
            parse_task_request_options("[]"),
            TaskRequestOptions::default()
        );
    }

    #[test]
    fn xdm_task_info_carries_options_headers_cookie_and_auth() {
        let root = std::env::temp_dir().join(format!("qwget-xdm-info-{}", now_ms()));
        let _ = std::fs::create_dir_all(&root);
        let eng = Engine::open(
            root.join("tasks.db").to_str().unwrap(),
            root.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            "https://example.com/file.bin",
            root.to_str().unwrap(),
            "file.bin",
            3,
            "http",
            "xdm",
        );
        eng.set_task_options(
            id,
            &json!({
                "headers": {"X-Test": "abc"},
                "cookie": "sid=1",
                "authInfo": {"userName": "alice", "password": "secret"}
            })
            .to_string(),
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        let info = xdm_task_info_from_task(&task, 3);
        assert_eq!(info.max_piece, 3);
        assert_eq!(info.cookie.as_deref(), Some("sid=1"));
        assert_eq!(
            info.headers
                .as_ref()
                .and_then(|headers| headers.get("X-Test"))
                .map(String::as_str),
            Some("abc")
        );
        let auth = info.auth_info.expect("auth info");
        assert_eq!(auth.user_name, "alice");
        assert_eq!(auth.password.as_deref(), Some("secret"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_xdm_task_forwards_headers_and_cookie() {
        use std::sync::atomic::AtomicBool;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 241) as u8).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let body2 = body.clone();
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let th = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(150)) {
                    {
                        let mut log = seen2.lock().unwrap();
                        for h in req.headers() {
                            log.push((
                                h.field.as_str().as_str().to_ascii_lowercase(),
                                h.value.as_str().to_string(),
                            ));
                        }
                    }
                    let range = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Range"))
                        .map(|h| h.value.as_str().to_string());
                    let mut start = 0usize;
                    let mut end = body2.len() - 1;
                    let mut partial = false;
                    if let Some(r) = range {
                        if let Some(spec) = r.strip_prefix("bytes=") {
                            let mut it = spec.split('-');
                            start = it.next().unwrap_or("0").parse().unwrap_or(0);
                            end = it
                                .next()
                                .filter(|v| !v.is_empty())
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(body2.len() - 1);
                            end = end.min(body2.len() - 1);
                            partial = true;
                        }
                    }
                    if start > end {
                        let _ = req.respond(tiny_http::Response::empty(416));
                        continue;
                    }
                    let slice = body2[start..=end].to_vec();
                    let mut resp = tiny_http::Response::from_data(slice)
                        .with_chunked_threshold(usize::MAX)
                        .with_header(
                            tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..])
                                .unwrap(),
                        );
                    if partial {
                        resp = resp.with_status_code(206).with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Range"[..],
                                format!("bytes {}-{}/{}", start, end, body2.len()).as_bytes(),
                            )
                            .unwrap(),
                        );
                    }
                    let _ = req.respond(resp);
                }
            }
        });
        let root = std::env::temp_dir().join(format!("qwget-xdm-options-{}", now_ms()));
        let downloads = root.join("downloads");
        let db = root.join("tasks.db");
        let _ = std::fs::create_dir_all(&downloads);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/secret.bin"),
            downloads.to_str().unwrap(),
            "secret.bin",
            2,
            "http",
            "xdm",
        );
        eng.set_task_options(
            id,
            &json!({
                "headers": {"X-Test": "abc", "Referer": "https://example.com/page"},
                "cookie": "sid=1; theme=dark",
                "authInfo": {"userName": "alice", "password": "secret"}
            })
            .to_string(),
        );
        eng.start(id);
        let mut status = 0;
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(100));
            status = eng
                .tasks
                .lock()
                .unwrap()
                .get(&id)
                .unwrap()
                .status
                .load(Ordering::Relaxed);
            if status == 3 || status == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "xdm task failed: {:?}", eng.list());
        assert_eq!(std::fs::read(downloads.join("secret.bin")).unwrap(), body);
        let log = seen.lock().unwrap();
        assert!(!log.is_empty(), "server saw no requests");
        assert!(
            log.iter().any(|(k, v)| k == "x-test" && v == "abc"),
            "missing X-Test: {:?}",
            log.iter()
                .filter(|(k, _)| k == "x-test")
                .collect::<Vec<_>>()
        );
        assert!(
            log.iter()
                .any(|(k, v)| k == "referer" && v == "https://example.com/page"),
            "missing Referer in {log:?}"
        );
        assert!(
            log.iter()
                .any(|(k, v)| k == "cookie" && v == "sid=1; theme=dark"),
            "missing Cookie in {log:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_xdm_batch_task_downloads_folder_and_skips_no_content() {
        use std::sync::atomic::AtomicBool;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let seen_cookie: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let seen_cookie2 = seen_cookie.clone();
        let body: Vec<u8> = (0..70_000u32).map(|i| (i % 239) as u8).collect();
        let body2 = body.clone();
        let th = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(100)) {
                    let path = req.url().to_string();
                    if path.starts_with("/a.bin") {
                        if let Some(cookie) = req
                            .headers()
                            .iter()
                            .find(|h| h.field.equiv("Cookie"))
                            .map(|h| h.value.as_str().to_string())
                        {
                            *seen_cookie2.lock().unwrap() = Some(cookie);
                        }
                        let _ = req.respond(
                            tiny_http::Response::from_data(body2.clone())
                                .with_chunked_threshold(usize::MAX),
                        );
                    } else {
                        let _ = req.respond(tiny_http::Response::empty(204));
                    }
                }
            }
        });
        let root = std::env::temp_dir().join(format!("qwget-xdm-batch-e2e-{}", now_ms()));
        let downloads = root.join("downloads");
        let db = root.join("tasks.db");
        let _ = std::fs::create_dir_all(&downloads);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/batch-root"),
            downloads.to_str().unwrap(),
            "BatchFolder",
            2,
            "http",
            "xdm",
        );
        eng.set_task_options(
            id,
            &json!({
                "xdm": {
                    "batch": {
                        "items": [
                            {"url": format!("{addr}/a.bin"), "fileName": "a.bin", "cookieGroup": 0},
                            {"url": format!("{addr}/b.bin"), "fileName": "b.bin"}
                        ],
                        "cookies": ["sid=batch"]
                    }
                }
            })
            .to_string(),
        );
        eng.start(id);
        let mut status = 0;
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(50));
            status = eng
                .tasks
                .lock()
                .unwrap()
                .get(&id)
                .unwrap()
                .status
                .load(Ordering::Relaxed);
            if status == 3 || status == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "xdm batch failed: {:?}", eng.list());
        assert_eq!(
            std::fs::read(downloads.join("BatchFolder").join("a.bin")).unwrap(),
            body
        );
        assert!(!downloads.join("BatchFolder").join("b.bin").exists());
        assert_eq!(seen_cookie.lock().unwrap().as_deref(), Some("sid=batch"));
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        assert_eq!(task.output_name(), "BatchFolder");
        assert_eq!(task.done.load(Ordering::Relaxed) as usize, body.len());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn request_option_helpers_populate_gopeed_and_ab_models() {
        let root = std::env::temp_dir().join(format!("qwget-reqopts-{}", now_ms()));
        let _ = std::fs::create_dir_all(&root);
        let eng = Engine::open(
            root.join("tasks.db").to_str().unwrap(),
            root.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            "https://example.com/a.bin",
            root.to_str().unwrap(),
            "a.bin",
            4,
            "http",
            "gopeed",
        );
        eng.set_task_options(
            id,
            &json!({
                "headers": {"X-Test": "abc"},
                "cookie": "sid=1",
                "username": "u",
                "password": "p"
            })
            .to_string(),
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        let req = gopeed_request_for_task(&task);
        let extra = req.extra.expect("gopeed extra");
        assert_eq!(extra.header.get("X-Test").map(String::as_str), Some("abc"));
        assert_eq!(
            extra.header.get("Cookie").map(String::as_str),
            Some("sid=1")
        );
        assert_eq!(req.url, "https://example.com/a.bin");
        assert!(!req.skip_verify_cert);

        let mut item =
            engines::ab::HttpDownloadItem::new("https://example.com/a.bin", 1, "/tmp", "a.bin");
        apply_request_options_to_ab_item(&mut item, &task_request_options(&task));
        assert_eq!(
            item.headers
                .as_ref()
                .and_then(|h| h.get("X-Test"))
                .map(String::as_str),
            Some("abc")
        );
        assert_eq!(item.username.as_deref(), Some("u"));
        assert_eq!(item.password.as_deref(), Some("p"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_ab_task_forwards_headers_and_basic_auth() {
        use std::sync::atomic::AtomicBool;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 239) as u8).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let body2 = body.clone();
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let th = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(150)) {
                    {
                        let mut log = seen2.lock().unwrap();
                        for h in req.headers() {
                            log.push((
                                h.field.as_str().as_str().to_ascii_lowercase(),
                                h.value.as_str().to_string(),
                            ));
                        }
                    }
                    let range = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Range"))
                        .map(|h| h.value.as_str().to_string());
                    let mut start = 0usize;
                    let mut end = body2.len() - 1;
                    let mut partial = false;
                    if let Some(r) = range {
                        if let Some(spec) = r.strip_prefix("bytes=") {
                            let mut it = spec.split('-');
                            start = it.next().unwrap_or("0").parse().unwrap_or(0);
                            end = it
                                .next()
                                .filter(|v| !v.is_empty())
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(body2.len() - 1);
                            end = end.min(body2.len() - 1);
                            partial = true;
                        }
                    }
                    if start > end {
                        let _ = req.respond(tiny_http::Response::empty(416));
                        continue;
                    }
                    let slice = body2[start..=end].to_vec();
                    let mut resp = tiny_http::Response::from_data(slice)
                        .with_chunked_threshold(usize::MAX)
                        .with_header(
                            tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..])
                                .unwrap(),
                        );
                    if partial {
                        resp = resp.with_status_code(206).with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Range"[..],
                                format!("bytes {}-{}/{}", start, end, body2.len()).as_bytes(),
                            )
                            .unwrap(),
                        );
                    }
                    let _ = req.respond(resp);
                }
            }
        });
        let root = std::env::temp_dir().join(format!("qwget-ab-options-{}", now_ms()));
        let downloads = root.join("downloads");
        let db = root.join("tasks.db");
        let _ = std::fs::create_dir_all(&downloads);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let id = eng.add(
            &format!("{addr}/secret.bin"),
            downloads.to_str().unwrap(),
            "secret.bin",
            2,
            "http",
            "ab",
        );
        eng.set_task_options(
            id,
            &json!({
                "headers": {"X-Test": "ab-header"},
                "authInfo": {"userName": "bob", "password": "pw"}
            })
            .to_string(),
        );
        eng.start(id);
        let mut status = 0;
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(100));
            status = eng
                .tasks
                .lock()
                .unwrap()
                .get(&id)
                .unwrap()
                .status
                .load(Ordering::Relaxed);
            if status == 3 || status == 4 {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert_eq!(status, 3, "ab task failed: {:?}", eng.list());
        assert_eq!(std::fs::read(downloads.join("secret.bin")).unwrap(), body);
        let log = seen.lock().unwrap();
        assert!(
            log.iter().any(|(k, v)| k == "x-test" && v == "ab-header"),
            "missing X-Test in {log:?}"
        );
        assert!(
            log.iter()
                .any(|(k, v)| k == "authorization" && v.starts_with("Basic ")),
            "missing basic auth in {log:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    fn spawn_range_test_server(
        body: Vec<u8>,
        slow_per_chunk: Option<(usize, Duration)>,
    ) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        use std::sync::atomic::AtomicBool;
        struct SlowReader {
            data: Vec<u8>,
            pos: usize,
            slow: Option<(usize, Duration)>,
        }
        impl Read for SlowReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let (chunk, delay) = self.slow.unwrap_or((usize::MAX, Duration::ZERO));
                let n = buf.len().min(chunk).min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                Ok(n)
            }
        }
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let th = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(100)) {
                    let body = body.clone();
                    let slow = slow_per_chunk;
                    thread::spawn(move || {
                        let range = req
                            .headers()
                            .iter()
                            .find(|h| h.field.equiv("Range"))
                            .map(|h| h.value.as_str().to_string());
                        let mut start = 0usize;
                        let mut end = body.len().saturating_sub(1);
                        let mut partial = false;
                        if let Some(r) = range {
                            if let Some(spec) = r.strip_prefix("bytes=") {
                                let mut it = spec.split('-');
                                start = it.next().unwrap_or("0").parse().unwrap_or(0);
                                end = it
                                    .next()
                                    .filter(|v| !v.is_empty())
                                    .and_then(|v| v.parse().ok())
                                    .unwrap_or(body.len().saturating_sub(1));
                                end = end.min(body.len().saturating_sub(1));
                                partial = true;
                            }
                        }
                        if body.is_empty() || start > end || start >= body.len() {
                            let _ = req.respond(tiny_http::Response::empty(416));
                            return;
                        }
                        let slice = body[start..=end].to_vec();
                        let len = slice.len();
                        let status = if partial { 206 } else { 200 };
                        let mut headers = vec![
                            tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..])
                                .unwrap(),
                            tiny_http::Header::from_bytes(
                                &b"Last-Modified"[..],
                                &b"Wed, 21 Oct 2015 07:28:00 GMT"[..],
                            )
                            .unwrap(),
                        ];
                        if partial {
                            headers.push(
                                tiny_http::Header::from_bytes(
                                    &b"Content-Range"[..],
                                    format!("bytes {}-{}/{}", start, end, body.len()).as_bytes(),
                                )
                                .unwrap(),
                            );
                        }
                        let mut resp = tiny_http::Response::new(
                            status.into(),
                            headers,
                            SlowReader {
                                data: slice,
                                pos: 0,
                                slow,
                            },
                            Some(len),
                            None,
                        );
                        resp = resp.with_chunked_threshold(usize::MAX);
                        let _ = req.respond(resp);
                    });
                }
            }
        });
        (addr, stop, th)
    }

    #[test]
    fn ab_queues_engine_management_and_persistence() {
        let root = std::env::temp_dir().join(format!("qwget-queues-manage-{}", now_ms()));
        let downloads = root.join("downloads");
        let db = root.join("tasks.db");
        let _ = std::fs::create_dir_all(&downloads);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let initial = eng.queues_json();
        let initial = initial.as_array().unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0]["id"], 0);
        assert_eq!(initial[0]["name"], "Main");
        assert_eq!(initial[0]["maxConcurrent"], 2);
        assert_eq!(initial[0]["isActive"], false);

        let q11 = eng.add_queue("Night").unwrap();
        assert_eq!(q11, 11);
        let q12 = eng.add_queue("Weekend").unwrap();
        assert_eq!(q12, 12);
        let ids: Vec<i64> = (0..5)
            .map(|i| {
                eng.add(
                    &format!("https://example.com/{i}.bin"),
                    downloads.to_str().unwrap(),
                    &format!("{i}.bin"),
                    2,
                    "http",
                    "builtin",
                )
            })
            .collect();

        eng.queue_add_tasks(0, &[ids[0], ids[1], ids[2]]).unwrap();
        // 同队列重复加入不重复；只存在 main 中。
        eng.queue_add_tasks(0, &[ids[1]]).unwrap();
        assert!(eng.queue_add_tasks(0, &[99999]).is_err());

        // 配置更新走与 FFI 相同的 JSON patch，并校验 full ScheduleTimes 形态。
        eng.queue_update(
            0,
            &json!({
                "name": "Main2",
                "maxConcurrent": 3,
                "stopQueueOnEmpty": true,
                "scheduledTimes": {
                    "daysOfWeek": ["MONDAY", "FRIDAY"],
                    "startTime": "02:30:00",
                    "endTime": "07:45:00",
                    "enabledStartTime": true,
                    "enabledEndTime": true
                }
            })
            .to_string(),
        )
        .unwrap();
        let main = eng.queues_json()[0].clone();
        assert_eq!(main["name"], "Main2");
        assert_eq!(main["maxConcurrent"], 3);
        assert_eq!(main["stopQueueOnEmpty"], true);
        assert_eq!(
            main["scheduledTimes"]["daysOfWeek"],
            json!(["MONDAY", "FRIDAY"])
        );
        assert_eq!(main["scheduledTimes"]["startTime"], "02:30:00");
        assert_eq!(main["scheduledTimes"]["endTime"], "07:45:00");
        assert_eq!(main["scheduledTimes"]["enabledStartTime"], true);

        // 跨队列移动：从 main 移到 11，自动从 main 摘除。
        eng.queue_update(11, &json!({"addItems": [ids[1]]}).to_string())
            .unwrap();
        assert_eq!(eng.queues_json()[0]["queueItems"], json!([ids[0], ids[2]]));
        let night = eng
            .queues_json()
            .as_array()
            .unwrap()
            .iter()
            .find(|q| q["id"] == 11)
            .cloned()
            .unwrap();
        assert_eq!(night["queueItems"], json!([ids[1]]));

        // removeItems / move / swap / clear。
        eng.queue_update(0, &json!({"removeItems": [ids[2]]}).to_string())
            .unwrap();
        eng.queue_update(11, &json!({"addItems": [ids[3], ids[4]]}).to_string())
            .unwrap();
        eng.queue_update(
            11,
            &json!({"move": {"ids": [ids[4]], "diff": -1}}).to_string(),
        )
        .unwrap();
        let night = eng
            .queues_json()
            .as_array()
            .unwrap()
            .iter()
            .find(|q| q["id"] == 11)
            .cloned()
            .unwrap();
        assert_eq!(night["queueItems"], json!([ids[1], ids[4], ids[3]]));
        eng.queue_update(11, &json!({"swap": {"order": 0, "toOrder": 2}}).to_string())
            .unwrap();
        let night = eng
            .queues_json()
            .as_array()
            .unwrap()
            .iter()
            .find(|q| q["id"] == 11)
            .cloned()
            .unwrap();
        assert_eq!(night["queueItems"], json!([ids[3], ids[4], ids[1]]));

        // 主队列不可删；普通队列可删。
        eng.delete_queue(0).unwrap();
        assert_eq!(eng.queues_json().as_array().unwrap().len(), 3);
        eng.delete_queue(12).unwrap();
        assert_eq!(eng.queues_json().as_array().unwrap().len(), 2);

        // 落盘为 camelCase JSON。
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("queues/0.json")).unwrap()).unwrap();
        assert_eq!(stored["name"], "Main2");
        assert_eq!(stored["maxConcurrent"], 3);
        assert_eq!(stored["queueItems"], json!([ids[0]]));
        assert_eq!(
            stored["scheduledTimes"]["daysOfWeek"],
            json!(["MONDAY", "FRIDAY"])
        );

        drop(eng);
        thread::sleep(Duration::from_millis(150));
        let reopened = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let queues = reopened.queues_json();
        let queues = queues.as_array().unwrap();
        assert_eq!(queues.len(), 2);
        let main = queues.iter().find(|q| q["id"] == 0).unwrap();
        assert_eq!(main["name"], "Main2");
        assert_eq!(main["maxConcurrent"], 3);
        assert_eq!(main["queueItems"], json!([ids[0]]));
        let night = queues.iter().find(|q| q["id"] == 11).unwrap();
        assert_eq!(night["queueItems"], json!([ids[3], ids[4], ids[1]]));
        assert_eq!(night["name"], "Night");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ab_queue_tick_events_are_buffered_and_drained() {
        let root = std::env::temp_dir().join(format!("qwget-queues-events-{}", now_ms()));
        let downloads = root.join("downloads");
        let db = root.join("tasks.db");
        let _ = std::fs::create_dir_all(&downloads);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let now = engines::ab::current_local_time_snapshot();
        {
            let mut queues = eng.queues.lock().unwrap();
            queues.get_queue_mut(0).unwrap().next_start_ms = Some(now.now_ms);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let events = loop {
            eng.tick_ab_queues();
            let events = eng.take_queue_events();
            if !events.is_empty() {
                break events;
            }
            if Instant::now() >= deadline {
                break Vec::new();
            }
            thread::sleep(Duration::from_millis(20));
        };
        assert!(
            events.contains(&engines::ab::QueueEvent::OnQueueStartTimeReached {
                queue_id: 0,
                was_active: false,
            })
        );
        let payload: Vec<Value> = events.iter().map(queue_event_json).collect();
        assert!(payload
            .iter()
            .any(|event| event["type"] == "onQueueStartTimeReached"
                && event["queueId"] == 0
                && event["wasActive"] == false));
        assert!(eng.take_queue_events().is_empty());
        assert_eq!(eng.queues_json()[0]["isActive"], true);
        drop(eng);
        thread::sleep(Duration::from_millis(150));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ab_queue_start_runs_at_most_max_concurrent_and_drains() {
        let body: Vec<u8> = (0..900_000u32).map(|i| (i % 251) as u8).collect();
        let (addr, stop, th) = spawn_range_test_server(body.clone(), None);
        let root = std::env::temp_dir().join(format!("qwget-queues-run-{}", now_ms()));
        let downloads = root.join("downloads");
        let db = root.join("tasks.db");
        let _ = std::fs::create_dir_all(&downloads);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let mut ids = Vec::new();
        for i in 0..4 {
            ids.push(eng.add(
                &format!("{addr}/file-{i}.bin"),
                downloads.to_str().unwrap(),
                &format!("file-{i}.bin"),
                2,
                "http",
                "builtin",
            ));
        }
        eng.queue_add_tasks(0, &ids).unwrap();
        let started = eng.queue_start(0).unwrap();
        assert_eq!(started.started, vec![ids[0], ids[1]]);
        assert_eq!(eng.queues_json()[0]["isActive"], true);
        assert_eq!(eng.queues_json()[0]["active"], json!([ids[0], ids[1]]));

        let mut max_running = 0usize;
        let mut all_done = false;
        let wait_deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(20));
            let tasks = eng.tasks.lock().unwrap();
            let running = tasks
                .values()
                .filter(|t| t.status.load(Ordering::Relaxed) == 1)
                .count();
            max_running = max_running.max(running);
            let done = ids
                .iter()
                .all(|id| tasks.get(id).unwrap().status.load(Ordering::Relaxed) == 3);
            drop(tasks);
            if done {
                all_done = true;
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert!(all_done, "queue tasks not drained: {:?}", eng.list());
        assert!(
            max_running <= 2,
            "queue exceeded maxConcurrent: {max_running}"
        );
        assert!(max_running >= 1);
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(
                std::fs::read(downloads.join(format!("file-{i}.bin"))).unwrap(),
                body
            );
            let _ = id;
        }
        // 完成后从队列移除；任务状态先于 100ms 队列 ticker 回灌，轮询等待清理。
        let mut drained = false;
        for _ in 0..150 {
            let main = eng.queues_json()[0].clone();
            if main["queueItems"] == json!([]) && main["active"] == json!([]) {
                drained = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(drained, "queue not drained: {}", eng.queues_json());
        assert_eq!(eng.queues_json()[0]["isActive"], true);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ghost_m3u8_queued_task_saves_options_and_waits_for_queue_start() {
        let root = std::env::temp_dir().join(format!("qwget-m3u8-queued-{}", now_ms()));
        let downloads = root.join("downloads");
        let db = root.join("tasks.db");
        let _ = std::fs::create_dir_all(&downloads);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let options = r#"{"url":"https://example.com/live.m3u8","m3u8Options":{"format":"mp4"}}"#;
        let id = eng
            .add_queued(
                "https://example.com/live.m3u8",
                downloads.to_str().unwrap(),
                "live.m3u8",
                2,
                "http",
                "ghost",
                0,
            )
            .unwrap();
        eng.set_task_options(id, options);
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        assert_eq!(task.status.load(Ordering::Relaxed), 0);
        assert_eq!(*task.options.lock().unwrap(), options);
        let info = eng.queues_json()[0].clone();
        assert_eq!(info["isActive"], false);
        assert_eq!(info["queueItems"], json!([id]));
        assert_eq!(info["active"], json!([]));
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            task.status.load(Ordering::Relaxed),
            0,
            "M3U8 queued task must not auto-start"
        );
        // 关闭引擎后再打开，确认 options 已随任务落库。
        drop(eng);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        assert_eq!(*task.options.lock().unwrap(), options);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ab_queue_add_queued_creates_task_and_waits_for_queue_start() {
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 241) as u8).collect();
        let (addr, stop, th) = spawn_range_test_server(body.clone(), None);
        let root = std::env::temp_dir().join(format!("qwget-queues-add-{}", now_ms()));
        let downloads = root.join("downloads");
        let db = root.join("tasks.db");
        let _ = std::fs::create_dir_all(&downloads);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();

        // 非法队列不创建任务。
        let before = eng.tasks.lock().unwrap().len();
        let err = eng
            .add_queued(
                &format!("{addr}/invalid.bin"),
                downloads.to_str().unwrap(),
                "invalid.bin",
                2,
                "http",
                "builtin",
                999,
            )
            .unwrap_err();
        assert!(err.contains("not found"), "{err}");
        assert_eq!(eng.tasks.lock().unwrap().len(), before);

        let id = eng
            .add_queued(
                &format!("{addr}/queued.bin"),
                downloads.to_str().unwrap(),
                "queued.bin",
                2,
                "http",
                "builtin",
                0,
            )
            .unwrap();
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        assert_eq!(task.status.load(Ordering::Relaxed), 0);
        let info = eng.queues_json()[0].clone();
        assert_eq!(info["isActive"], false);
        assert_eq!(info["queueItems"], json!([id]));
        assert_eq!(info["active"], json!([]));
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            task.status.load(Ordering::Relaxed),
            0,
            "未启动的队列不应自动开下"
        );

        let started = eng.queue_start(0).unwrap();
        assert_eq!(started.started, vec![id]);
        let mut all_done = false;
        for _ in 0..300 {
            thread::sleep(Duration::from_millis(20));
            if task.status.load(Ordering::Relaxed) == 3 {
                all_done = true;
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert!(all_done, "queued task not finished: {:?}", eng.list());
        assert_eq!(std::fs::read(downloads.join("queued.bin")).unwrap(), body);
        // 任务状态先于队列 ticker 回灌变为完成，轮询等待队列清理（ticker 周期 100ms）。
        let mut drained = false;
        for _ in 0..150 {
            let info = eng.queues_json()[0].clone();
            if info["queueItems"] == json!([]) && info["active"] == json!([]) {
                drained = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(drained, "queue not drained: {}", eng.queues_json());
        assert_eq!(eng.queues_json()[0]["isActive"], true);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ab_queue_stop_pauses_active_and_restart_resumes_immediately() {
        let body: Vec<u8> = (0..2_000_000u32).map(|i| (i % 247) as u8).collect();
        let (addr, stop, th) =
            spawn_range_test_server(body.clone(), Some((16 * 1024, Duration::from_millis(10))));
        let root = std::env::temp_dir().join(format!("qwget-queues-stop-{}", now_ms()));
        let downloads = root.join("downloads");
        let db = root.join("tasks.db");
        let _ = std::fs::create_dir_all(&downloads);
        let eng = Engine::open(db.to_str().unwrap(), downloads.to_str().unwrap()).unwrap();
        let mut ids = Vec::new();
        for i in 0..2 {
            ids.push(eng.add(
                &format!("{addr}/slow-{i}.bin"),
                downloads.to_str().unwrap(),
                &format!("slow-{i}.bin"),
                1,
                "http",
                "builtin",
            ));
        }
        eng.queue_add_tasks(0, &ids).unwrap();
        let started = eng.queue_start(0).unwrap();
        assert_eq!(started.started, ids);
        // 等两个任务真正跑起来（开始下载字节）。
        for _ in 0..100 {
            let task = eng.tasks.lock().unwrap().get(&ids[0]).cloned().unwrap();
            if task.status.load(Ordering::Relaxed) == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(120));
        let stopped = eng.queue_stop(0).unwrap();
        assert_eq!(stopped, ids);
        {
            let tasks = eng.tasks.lock().unwrap();
            for id in &ids {
                let status = tasks.get(id).unwrap().status.load(Ordering::Relaxed);
                assert_eq!(status, 2, "task {id} should be paused after queue stop");
            }
        }
        let main = eng.queues_json()[0].clone();
        assert_eq!(main["isActive"], false);
        assert_eq!(main["active"], json!([]));
        assert_eq!(main["queueItems"], json!(ids));

        // 立刻再次启动：此前被队列停下的任务必须重新进入 active 并继续（而不是被 marked canceled）。
        let restarted = eng.queue_start(0).unwrap();
        assert_eq!(restarted.started, ids);
        let main = eng.queues_json()[0].clone();
        assert_eq!(main["active"], json!(ids));
        // 让它们继续跑并全部完成。
        let mut all_done = false;
        for _ in 0..400 {
            thread::sleep(Duration::from_millis(20));
            let tasks = eng.tasks.lock().unwrap();
            if ids.iter().all(|id| {
                let s = tasks.get(id).unwrap().status.load(Ordering::Relaxed);
                s == 3 || s == 4
            }) {
                all_done = tasks.get(&ids[0]).unwrap().status.load(Ordering::Relaxed) == 3;
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        assert!(all_done, "restarted tasks did not finish: {:?}", eng.list());
        for (i, _id) in ids.iter().enumerate() {
            assert_eq!(
                std::fs::read(downloads.join(format!("slow-{i}.bin"))).unwrap(),
                body
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn xdm_stream_ffmpeg_path_requires_toggle_and_path() {
        let off = json!({"ffmpegPath": "/usr/bin/ffmpeg"});
        assert_eq!(xdm_stream_ffmpeg_path(&off), None);
        let blank = json!({"useFfmpegMuxer": true, "ffmpegPath": "   "});
        assert_eq!(xdm_stream_ffmpeg_path(&blank), None);
        let on = json!({"useFfmpegMuxer": true, "ffmpegPath": " /opt/ffmpeg/bin/ffmpeg "});
        assert_eq!(
            xdm_stream_ffmpeg_path(&on),
            Some("/opt/ffmpeg/bin/ffmpeg".to_string())
        );
    }
    #[test]
    fn risuko_dispatches_magnet_and_ed2k_entries() {
        let dir = std::env::temp_dir().join(format!("qwget-risuko-p2p-entry-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();

        let magnet_id = eng.add(
            "magnet:?xt=urn:bad",
            dir.to_str().unwrap(),
            "bad-magnet",
            4,
            "http",
            "risuko",
        );
        let ed2k_id = eng.add(
            "ed2k://|file|bad.bin|0|nothex|/",
            dir.to_str().unwrap(),
            "bad-ed2k",
            4,
            "http",
            "risuko",
        );
        eng.start(magnet_id);
        eng.start(ed2k_id);
        let mut results = std::collections::HashMap::new();
        for _ in 0..100 {
            thread::sleep(Duration::from_millis(40));
            let tasks = eng.tasks.lock().unwrap();
            for id in [magnet_id, ed2k_id] {
                let t = tasks.get(&id).unwrap();
                let status = t.status.load(Ordering::Relaxed);
                if status == 4 || status == 3 {
                    results
                        .entry(id)
                        .or_insert((status, t.error.lock().unwrap().clone()));
                }
            }
            if results.len() == 2 {
                break;
            }
        }
        assert_eq!(results.len(), 2, "risuko P2P entries did not settle");
        let (magnet_status, magnet_error) = results.get(&magnet_id).unwrap();
        assert_eq!(
            *magnet_status, 4,
            "bad magnet should fail, error={magnet_error}"
        );
        assert!(!magnet_error.contains("不支持该链接"), "{magnet_error}");
        let (ed2k_status, ed2k_error) = results.get(&ed2k_id).unwrap();
        assert_eq!(*ed2k_status, 4, "bad ed2k should fail, error={ed2k_error}");
        assert!(!ed2k_error.contains("不支持该链接"), "{ed2k_error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn gopeed_bt_task_resumes_existing_file_and_completes() {
        use sha1::{Digest, Sha1};
        let dir = std::env::temp_dir().join(format!("qwget-gopeed-bt-resume-{}", now_ms()));
        let out = dir.join("out");
        let _ = std::fs::create_dir_all(&out);
        let piece1: [u8; 20] = Sha1::digest(b"hell").into();
        let piece2: [u8; 20] = Sha1::digest(b"o").into();
        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d8:announce31:http://tracker.example/announce4:infod");
        torrent.extend_from_slice(b"6:lengthi5e4:name5:hello12:piece lengthi4e6:pieces40:");
        torrent.extend_from_slice(&piece1);
        torrent.extend_from_slice(&piece2);
        torrent.extend_from_slice(b"ee");
        let torrent_path = dir.join("hello.torrent");
        std::fs::write(&torrent_path, torrent).unwrap();
        std::fs::write(out.join("hello"), b"hello").unwrap();
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            torrent_path.to_str().unwrap(),
            out.to_str().unwrap(),
            "hello",
            4,
            "http",
            "gopeed",
        );
        eng.set_task_options(
            id,
            r#"{"createSubfolder":false,"seedRatio":0,"seedTime":0}"#,
        );
        eng.start(id);
        let mut status = 0;
        for _ in 0..150 {
            thread::sleep(Duration::from_millis(40));
            let tasks = eng.tasks.lock().unwrap();
            let t = tasks.get(&id).unwrap();
            status = t.status.load(Ordering::Relaxed);
            if status == 3 || status == 4 {
                break;
            }
        }
        assert_eq!(status, 3, "gopeed BT task: {:?}", eng.list());
        assert_eq!(std::fs::read(out.join("hello")).unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gopeed_dispatches_ed2k_entry() {
        let dir = std::env::temp_dir().join(format!("qwget-gopeed-ed2k-entry-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            "ed2k://|file|bad.bin|0|nothex|/",
            dir.to_str().unwrap(),
            "bad-gopeed-ed2k",
            4,
            "http",
            "gopeed",
        );
        eng.start(id);
        let mut error = String::new();
        let mut status = 0;
        for _ in 0..100 {
            thread::sleep(Duration::from_millis(40));
            let tasks = eng.tasks.lock().unwrap();
            let t = tasks.get(&id).unwrap();
            status = t.status.load(Ordering::Relaxed);
            if status == 4 {
                error = t.error.lock().unwrap().clone();
                break;
            }
        }
        assert_eq!(status, 4, "bad gopeed ed2k should fail");
        assert!(!error.contains("不支持该链接"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gopeed_dispatches_magnet_entry() {
        let dir = std::env::temp_dir().join(format!("qwget-gopeed-p2p-entry-{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("tasks.db");
        let eng = Engine::open(db.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        let id = eng.add(
            "magnet:?xt=bad",
            dir.to_str().unwrap(),
            "bad-gopeed-magnet",
            4,
            "http",
            "gopeed",
        );
        eng.start(id);
        let mut error = String::new();
        let mut status = 0;
        for _ in 0..100 {
            thread::sleep(Duration::from_millis(40));
            let tasks = eng.tasks.lock().unwrap();
            let t = tasks.get(&id).unwrap();
            status = t.status.load(Ordering::Relaxed);
            if status == 4 {
                error = t.error.lock().unwrap().clone();
                break;
            }
        }
        assert_eq!(status, 4, "bad gopeed magnet should fail");
        assert!(!error.contains("不支持该链接"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn idm_compat_helpers_add_export_import_and_parse() {
        let dir =
            std::env::temp_dir().join(format!("qwget-idm-ffi-{}-{}", std::process::id(), now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Engine::open(
            dir.join("tasks.db").to_str().unwrap(),
            dir.to_str().unwrap(),
        )
        .unwrap();
        let base = dir.to_string_lossy().to_string();
        let mut spec = engines::idm::IdmTaskSpec::new("https://example.com/movie.mp4", "movie.mp4");
        spec.cookies = "SID=1".into();
        spec.queue = "IDM Main".into();
        let added = idm_add_spec(&engine, &spec, &base, Some(4), false, None);
        assert_eq!(added["ok"], true, "{added}");
        let id = added["id"].as_i64().unwrap();
        let task = engine.tasks.lock().unwrap().get(&id).cloned().unwrap();
        assert_eq!(task.engine, "idm");
        assert!(
            task.dir.replace('\\', "/").ends_with("/Video"),
            "{}",
            task.dir
        );
        assert_eq!(task.category, "video");
        let queue_id = added["queueId"].as_i64().unwrap();
        assert!(engine.queues.lock().unwrap().get_queue(queue_id).is_ok());
        let options = task.options.lock().unwrap().clone();
        assert!(options.contains("SID=1"), "{options}");

        let package = idm_build_export(&engine, &id.to_string()).unwrap();
        assert_eq!(package.items.len(), 1);
        assert_eq!(package.items[0].filename, "movie.mp4");
        assert_eq!(package.items[0].cookies, "SID=1");
        let text = engines::idm::write_ef2_text(&package);
        let reparsed = engines::idm::parse_ef2_text(&text).unwrap();
        assert_eq!(reparsed.items.len(), 1);
        assert_eq!(reparsed.items[0].url, "https://example.com/movie.mp4");

        let imported = idm_import_ef2_package(&engine, &reparsed, &base, false);
        assert_eq!(imported["ok"], true, "{imported}");
        assert_eq!(imported["count"], 1);
        let imported_id = imported["taskIds"][0].as_i64().unwrap();
        let imported_task = engine
            .tasks
            .lock()
            .unwrap()
            .get(&imported_id)
            .cloned()
            .unwrap();
        assert_eq!(imported_task.engine, "idm");
        assert!(imported_task.name.starts_with("movie"));
        // 同名冲突生成 (1)，不覆盖已有任务/文件。
        assert_ne!(imported_task.name, "movie.mp4");

        let cli = engines::idm::parse_idm_command_line_string(
            r#"IDMan.exe /d "https://example.com/a.zip" /p "D:\Downloads" /f "a.zip" /q /a /header "X-Test: 1""#,
        )
        .unwrap();
        assert_eq!(cli.spec.filename, "a.zip");
        assert_eq!(
            cli.spec.headers.get("X-Test").map(String::as_str),
            Some("1")
        );
        let browser = engines::idm::parse_browser_request(
            r#"{"action":"batch","links":["https://example.com/b.zip"],"pageUrl":"https://example.com/"}"#,
        )
        .unwrap();
        let outcome = engines::idm::handle_browser_request(
            &browser,
            &engines::idm::current_idm_config(),
            &base,
        );
        assert!(matches!(outcome, engines::idm::BrowserOutcome::Tasks(tasks) if tasks.len() == 1));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn end_to_end_mdm_core_downloads_file() {
        let body: Vec<u8> = (0..(48 * 1024u32)).map(|i| (i % 197) as u8).collect();
        let (origin_url, stop, handle) = spawn_range_test_server(body.clone(), None);
        let root = std::env::temp_dir().join(format!("qwget-mdm-e2e-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{origin_url}/mdm.bin"),
            download_dir.to_str().unwrap(),
            "mdm.bin",
            4,
            "http",
            "mdm",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        run_task(eng.clone(), task.clone());
        let mut status = 0;
        for _ in 0..200 {
            status = task.status.load(Ordering::Relaxed);
            if status == 3 || status == 4 || status == 5 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(status, 3, "MDM task did not finish: {}", task.error.lock().unwrap());
        let output = download_dir.join("mdm.bin");
        assert_eq!(std::fs::read(&output).unwrap(), body);
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_dlman_core_downloads_file() {
        let body: Vec<u8> = (0..(96 * 1024u32)).map(|i| (i % 193) as u8).collect();
        let (origin_url, stop, handle) = spawn_range_test_server(body.clone(), None);
        let root = std::env::temp_dir().join(format!("qwget-dlman-e2e-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{origin_url}/dlman.bin"),
            download_dir.to_str().unwrap(),
            "dlman-custom.bin",
            4,
            "http",
            "dlman",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        run_task(eng.clone(), task.clone());
        let mut status = 0;
        for _ in 0..300 {
            status = task.status.load(Ordering::Relaxed);
            if status == 3 || status == 4 || status == 5 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(status, 3, "DLMan task did not finish: {}", task.error.lock().unwrap());
        // 自定义任务名经上游 sanitize_filename + unique_filename 落盘。
        let output = download_dir.join("dlman-custom.bin");
        assert_eq!(std::fs::read(&output).unwrap(), body);
        assert_eq!(task.output_name(), "dlman-custom.bin");
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_dlman_pause_and_resume_continues_task() {
        let body: Vec<u8> = (0..(384 * 1024u32)).map(|i| (i % 211) as u8).collect();
        let (origin_url, stop, handle) =
            spawn_range_test_server(body.clone(), Some((2048, Duration::from_millis(15))));
        let root = std::env::temp_dir().join(format!("qwget-dlman-resume-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{origin_url}/resume.bin"),
            download_dir.to_str().unwrap(),
            "resume.bin",
            4,
            "http",
            "dlman",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        task.status.store(1, Ordering::Relaxed);
        let first_eng = eng.clone();
        let first_task = task.clone();
        let first_run = thread::spawn(move || run_task(first_eng, first_task));
        // 下载持续约数秒，250ms 后暂停；适配器应调用上游 pause_download 并保留断点。
        thread::sleep(Duration::from_millis(250));
        assert_eq!(task.status.load(Ordering::Relaxed), 1);
        eng.set_pause_flag(id);
        let mut paused = false;
        // Windows runner 并行跑全量测试且 sleep 粒度较粗，暂停落盘 + 等旧任务退出
        // 可能超过 5 秒；给足 20 秒避免调度抖动误报。
        for _ in 0..400 {
            if task.status.load(Ordering::Relaxed) == 2 {
                paused = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(paused, "DLMan task did not enter paused state: {}", task.error.lock().unwrap());
        let paused_bytes = task.done.load(Ordering::Relaxed);
        assert!(paused_bytes < body.len() as u64);
        let _ = first_run.join();
        // 再次启动走 resume：按同一 URL/目录找回暂停记录继续下载。
        task.stop.store(false, Ordering::Relaxed);
        task.pause.store(false, Ordering::Relaxed);
        task.status.store(1, Ordering::Relaxed);
        run_task(eng.clone(), task.clone());
        let mut status = 0;
        for _ in 0..400 {
            status = task.status.load(Ordering::Relaxed);
            if status == 3 || status == 4 || status == 5 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(status, 3, "DLMan resume did not finish: {}", task.error.lock().unwrap());
        assert_eq!(std::fs::read(download_dir.join("resume.bin")).unwrap(), body);
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_motrix_task_real_aria2c_when_configured() {
        let Some(binary) = std::env::var_os("QW_ARIA2C") else {
            return;
        };
        if !std::path::Path::new(&binary).is_file() {
            return;
        }
        let body: Vec<u8> = (0..(96 * 1024u32)).map(|i| (i % 223) as u8).collect();
        let (origin_url, stop, handle) = spawn_range_test_server(body.clone(), None);
        let root = std::env::temp_dir().join(format!("qwget-motrix-e2e-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let settings = engines::motrix::config_builder::EngineSettings {
            rpc_port: unused_local_port(),
            listen_port: unused_local_port(),
            dht_listen_port: unused_local_port(),
            rpc_secret: "qw-test-secret".into(),
            ..Default::default()
        };
        engines::motrix::settings_store::set_motrix_settings_store_path(
            root.join("motrix_settings.json"),
        );
        engines::motrix::settings_store::save_motrix_settings(&settings).unwrap();
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{origin_url}/motrix.bin"),
            download_dir.to_str().unwrap(),
            "motrix.bin",
            4,
            "http",
            "motrix",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        run_task(eng.clone(), task.clone());
        let mut status = 0;
        for _ in 0..400 {
            status = task.status.load(Ordering::Relaxed);
            if status == 3 || status == 4 || status == 5 {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let error = task.error.lock().unwrap().clone();
        engines::motrix::host::stop_motrix_engine();
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        assert_eq!(status, 3, "Motrix task did not finish: {error}");
        assert_eq!(std::fs::read(download_dir.join("motrix.bin")).unwrap(), body);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_fluxdown_downloads_file() {
        let body: Vec<u8> = (0..(160 * 1024u32)).map(|i| ((i * 11) % 251) as u8).collect();
        let (origin_url, stop, handle) = spawn_range_test_server(body.clone(), None);
        let root = std::env::temp_dir().join(format!("qwget-fluxdown-e2e-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{origin_url}/fluxdown.bin"),
            download_dir.to_str().unwrap(),
            "fluxdown-custom.bin",
            4,
            "http",
            "fluxdown",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        task.status.store(1, Ordering::Relaxed);
        run_task(eng.clone(), task.clone());
        assert_eq!(
            task.status.load(Ordering::Relaxed),
            3,
            "FluxDown task did not finish: {}",
            task.error.lock().unwrap()
        );
        let output = download_dir.join(task.output_name());
        assert_eq!(std::fs::read(&output).unwrap(), body);
        assert_eq!(task.output_name(), "fluxdown-custom.bin");
        assert_eq!(task.total.load(Ordering::Relaxed), body.len() as u64);
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn end_to_end_fluxdown_pause_and_resume_continues_task() {
        let body: Vec<u8> = (0..(384 * 1024u32)).map(|i| ((i * 5) % 239) as u8).collect();
        let (origin_url, stop, handle) =
            spawn_range_test_server(body.clone(), Some((512, Duration::from_millis(30))));
        let root = std::env::temp_dir().join(format!("qwget-fluxdown-resume-{}", now_ms()));
        let download_dir = root.join("downloads");
        let db_dir = root.join("db");
        let _ = std::fs::create_dir_all(&download_dir);
        let _ = std::fs::create_dir_all(&db_dir);
        let eng = Engine::open(
            db_dir.join("tasks.db").to_str().unwrap(),
            download_dir.to_str().unwrap(),
        )
        .unwrap();
        let id = eng.add(
            &format!("{origin_url}/resume.bin"),
            download_dir.to_str().unwrap(),
            "resume.bin",
            4,
            "http",
            "fluxdown",
        );
        let task = eng.tasks.lock().unwrap().get(&id).cloned().unwrap();
        task.status.store(1, Ordering::Relaxed);
        let first_eng = eng.clone();
        let first_task = task.clone();
        let first_run = thread::spawn(move || run_task(first_eng, first_task));
        let mut seen_running = false;
        for _ in 0..600 {
            if task.done.load(Ordering::Relaxed) > 0 {
                seen_running = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(seen_running, "FluxDown task did not report progress");
        eng.set_pause_flag(id);
        let mut paused = false;
        for _ in 0..400 {
            if task.status.load(Ordering::Relaxed) == 2 {
                paused = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            paused,
            "FluxDown task did not enter paused state: {}",
            task.error.lock().unwrap()
        );
        let paused_bytes = task.done.load(Ordering::Relaxed);
        assert!(paused_bytes > 0);
        assert!(paused_bytes < body.len() as u64);
        let _ = first_run.join();
        task.stop.store(false, Ordering::Relaxed);
        task.pause.store(false, Ordering::Relaxed);
        task.status.store(1, Ordering::Relaxed);
        run_task(eng.clone(), task.clone());
        assert_eq!(
            task.status.load(Ordering::Relaxed),
            3,
            "FluxDown resume did not finish: {}",
            task.error.lock().unwrap()
        );
        let output = download_dir.join(task.output_name());
        assert_eq!(std::fs::read(&output).unwrap(), body);
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

}
