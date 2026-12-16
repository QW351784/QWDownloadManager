//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/upload/manager.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：tokio RwLock/Mutex → `mirror::Mutex`；Semaphore → 本地 Condvar 信号量；tokio::spawn → std 线程；
//! `UploadSink`/`watch` 使用本地同步形态；SFTP sink 尚未移植，`build_sink_runtime` 对其返回明确错误。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::upload_ftp::FtpSink;
use super::upload_rules::{select_rule_sink, RuleInput, UploadRule};
use super::upload_s3::S3Sink;
use super::upload_sink::{
    validate_remote_relative, BoxedSink, PostUploadAction, SinkConfig, UploadControl, UploadFile,
    UploadProgress, UploadSinkRecord,
};
use super::upload_webdav::WebdavSink;
use super::util::{is_cross_device_error, now_secs};

fn now_u64() -> u64 {
    now_secs().max(0) as u64
}
use crate::engines::risuko::mirror::{watch, CancelToken, Mutex as RisukoMutex};

const UPLOAD_STORE_KEY: &str = "upload-sinks";
const MAX_TERMINAL_JOBS: usize = 200;
const MAX_UPLOAD_ATTEMPTS: u32 = 3;

pub trait EventSink: Send + Sync {
    fn emit(&self, event: &str, payload: Value);
}

pub trait StorageBackend: Send + Sync {
    fn load(&self, key: &str) -> Result<Option<Value>, String>;
    fn save(&self, key: &str, value: &Value) -> Result<(), String>;
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn keep_unreadable_copy(storage: &dyn StorageBackend, key: &str, value: &Value) {
    let digest = Sha256::digest(value.to_string().as_bytes());
    let backup_key = format!("{key}.unreadable-{}", hex_encode(&digest[..8]));
    match storage.save(&backup_key, value) {
        Ok(()) => eprintln!("kept a copy of the unreadable {key} data under {backup_key}"),
        Err(e) => {
            eprintln!("could not keep a copy of the unreadable {key} data under {backup_key}: {e}")
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct UploadStore {
    #[serde(default)]
    sinks: Vec<UploadSinkRecord>,
    #[serde(default)]
    rules: Vec<UploadRule>,
    #[serde(default)]
    default_sink_id: Option<String>,
    #[serde(default = "default_concurrency")]
    max_concurrency: usize,
    #[serde(default)]
    secret_fallback: HashMap<String, Value>,
}

fn default_concurrency() -> usize {
    2
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum JobStatus {
    Queued,
    Active,
    Complete,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadJob {
    pub id: String,
    pub gid: String,
    pub sink_id: String,
    pub local_path: PathBuf,
    pub remote_relative: String,
    pub size: u64,
    pub uploaded: u64,
    pub status: JobStatus,
    pub error: Option<String>,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
}

struct Semaphore {
    permits: RisukoMutex<usize>,
    cv: Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            permits: RisukoMutex::new(permits),
            cv: Condvar::new(),
        }
    }

    fn acquire(&self, cancel: &CancelToken) -> bool {
        let mut permits = self.permits.lock();
        loop {
            if *permits > 0 {
                *permits -= 1;
                return true;
            }
            if cancel.is_cancelled() {
                return false;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(permits, std::time::Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            permits = guard;
        }
    }

    fn release(&self) {
        let mut permits = self.permits.lock();
        *permits += 1;
        drop(permits);
        self.cv.notify_one();
    }
}

pub struct UploadSinkManager {
    store: Arc<RisukoMutex<UploadStore>>,
    storage: Arc<dyn StorageBackend>,
    event_sink: Arc<dyn EventSink>,
    jobs: Arc<RisukoMutex<HashMap<String, UploadJob>>>,
    active: Arc<RisukoMutex<HashMap<String, watch::Receiver<UploadProgress>>>>,
    cancels: Arc<RisukoMutex<HashMap<String, CancelToken>>>,
    semaphore: Arc<RisukoMutex<Arc<Semaphore>>>,
    sink_runtimes: RisukoMutex<HashMap<String, BoxedSink>>,
}

impl UploadSinkManager {
    pub fn new(storage: Arc<dyn StorageBackend>, event_sink: Arc<dyn EventSink>) -> Self {
        Self {
            store: Arc::new(RisukoMutex::new(UploadStore {
                max_concurrency: default_concurrency(),
                ..Default::default()
            })),
            storage,
            event_sink,
            jobs: Arc::new(RisukoMutex::new(HashMap::new())),
            active: Arc::new(RisukoMutex::new(HashMap::new())),
            cancels: Arc::new(RisukoMutex::new(HashMap::new())),
            semaphore: Arc::new(RisukoMutex::new(Arc::new(Semaphore::new(
                default_concurrency(),
            )))),
            sink_runtimes: RisukoMutex::new(HashMap::new()),
        }
    }

    pub fn load(&self) -> Result<(), String> {
        if let Some(val) = self.storage.load(UPLOAD_STORE_KEY)? {
            if let Some(data_val) = val.get("data").cloned() {
                let data: UploadStore = serde_json::from_value(data_val).map_err(|e| {
                    keep_unreadable_copy(self.storage.as_ref(), UPLOAD_STORE_KEY, &val);
                    format!("Failed to parse upload sinks: {e}")
                })?;
                let new_concurrency = data.max_concurrency.clamp(1, 16);
                {
                    let mut s = self.store.lock();
                    *s = data;
                    s.max_concurrency = new_concurrency;
                }
                *self.semaphore.lock() = Arc::new(Semaphore::new(new_concurrency));
            }
        }
        Ok(())
    }

    pub fn save(&self) -> Result<(), String> {
        let data = {
            let s = self.store.lock();
            serde_json::to_value(&*s).map_err(|e| format!("Serialize upload sinks failed: {e}"))?
        };
        let wrapper = serde_json::json!({ "data": data });
        self.storage.save(UPLOAD_STORE_KEY, &wrapper)?;
        Ok(())
    }

    pub fn get_sink_secret_fallback(&self, id: &str) -> Option<Value> {
        self.store.lock().secret_fallback.get(id).cloned()
    }

    pub fn put_sink_secret_fallback(&self, id: &str, secrets: &Value) -> Result<(), String> {
        self.store
            .lock()
            .secret_fallback
            .insert(id.to_string(), secrets.clone());
        self.save()
    }

    pub fn remove_sink_secret_fallback(&self, id: &str) -> Result<(), String> {
        self.store.lock().secret_fallback.remove(id);
        self.save()
    }

    pub fn list_sinks(&self) -> Vec<UploadSinkRecord> {
        self.store.lock().sinks.clone()
    }

    pub fn list_rules(&self) -> Vec<UploadRule> {
        self.store.lock().rules.clone()
    }

    pub fn default_sink_id(&self) -> Option<String> {
        self.store.lock().default_sink_id.clone()
    }

    pub fn list_jobs(&self) -> Vec<UploadJob> {
        let mut jobs: Vec<UploadJob> = self.jobs.lock().values().cloned().collect();
        let active = self.active.lock();
        for job in jobs.iter_mut() {
            if let Some(a) = active.get(&job.id) {
                job.uploaded = a.borrow().uploaded;
            }
        }
        jobs.sort_by_key(|j| std::cmp::Reverse(j.created_at));
        jobs
    }

    pub fn has_pending_jobs(&self) -> bool {
        self.jobs
            .lock()
            .values()
            .any(|j| matches!(j.status, JobStatus::Queued | JobStatus::Active))
    }

    pub fn add_sink(&self, mut record: UploadSinkRecord) -> Result<UploadSinkRecord, String> {
        if record.id.is_empty() {
            record.id = uuid::Uuid::new_v4().to_string();
        }
        record.created_at = now_u64();
        let _ = build_sink_runtime(&record.config)?;

        let mut s = self.store.lock();
        if s.sinks.iter().any(|x| x.id == record.id) {
            return Err(format!("sink id already exists: {}", record.id));
        }
        s.sinks.push(record.clone());
        if s.default_sink_id.is_none() {
            s.default_sink_id = Some(record.id.clone());
        }
        drop(s);
        self.save()?;
        Ok(record)
    }

    pub fn update_sink(&self, mut record: UploadSinkRecord) -> Result<(), String> {
        let mut s = self.store.lock();
        let slot = s
            .sinks
            .iter_mut()
            .find(|x| x.id == record.id)
            .ok_or_else(|| format!("unknown sink {}", record.id))?;
        merge_secrets(&mut record.config, &slot.config);
        let _ = build_sink_runtime(&record.config)?;
        *slot = record;
        let id = slot.id.clone();
        drop(s);
        self.invalidate_sink_runtime(&id);
        self.save()
    }

    pub fn remove_sink(&self, id: &str) -> Result<(), String> {
        let mut s = self.store.lock();
        let before = s.sinks.len();
        s.sinks.retain(|x| x.id != id);
        if s.sinks.len() == before {
            return Err(format!("unknown sink {id}"));
        }
        s.rules.retain(|r| r.sink_id != id);
        if s.default_sink_id.as_deref() == Some(id) {
            s.default_sink_id = s.sinks.first().map(|x| x.id.clone());
        }
        s.secret_fallback.remove(id);
        drop(s);
        self.invalidate_sink_runtime(id);
        self.save()
    }

    pub fn set_default_sink(&self, id: Option<String>) -> Result<(), String> {
        let mut s = self.store.lock();
        if let Some(ref new_id) = id {
            if !s.sinks.iter().any(|x| &x.id == new_id) {
                return Err(format!("unknown sink {new_id}"));
            }
        }
        s.default_sink_id = id;
        drop(s);
        self.save()
    }

    pub fn add_rule(&self, mut rule: UploadRule) -> Result<UploadRule, String> {
        if rule.id.is_empty() {
            rule.id = uuid::Uuid::new_v4().to_string();
        }
        let mut s = self.store.lock();
        if !s.sinks.iter().any(|x| x.id == rule.sink_id) {
            return Err(format!("rule references unknown sink {}", rule.sink_id));
        }
        if s.rules.iter().any(|r| r.id == rule.id) {
            return Err(format!("duplicate rule id {}", rule.id));
        }
        s.rules.push(rule.clone());
        drop(s);
        self.save()?;
        Ok(rule)
    }

    pub fn remove_rule(&self, id: &str) -> Result<(), String> {
        let mut s = self.store.lock();
        let before = s.rules.len();
        s.rules.retain(|r| r.id != id);
        if s.rules.len() == before {
            return Err(format!("unknown rule {id}"));
        }
        drop(s);
        self.save()
    }

    pub fn update_rule(&self, rule: UploadRule) -> Result<(), String> {
        let mut s = self.store.lock();
        if !s.sinks.iter().any(|x| x.id == rule.sink_id) {
            return Err(format!("rule references unknown sink {}", rule.sink_id));
        }
        let slot = s
            .rules
            .iter_mut()
            .find(|r| r.id == rule.id)
            .ok_or_else(|| format!("unknown rule {}", rule.id))?;
        *slot = rule;
        drop(s);
        self.save()
    }

    pub fn test_sink(&self, id: &str) -> Result<(), String> {
        let cfg = {
            let s = self.store.lock();
            s.sinks
                .iter()
                .find(|x| x.id == id)
                .map(|x| x.config.clone())
                .ok_or_else(|| format!("unknown sink {id}"))?
        };
        let runtime = build_sink_runtime(&cfg)?;
        runtime.test()
    }

    pub fn cancel_job(&self, id: &str) -> Result<(), String> {
        let token = {
            let cancels = self.cancels.lock();
            cancels
                .get(id)
                .ok_or_else(|| format!("job {id} not found"))?
                .clone()
        };
        token.cancel();
        Ok(())
    }

    pub fn clear_history(&self) {
        let mut jobs = self.jobs.lock();
        jobs.retain(|_, j| matches!(j.status, JobStatus::Queued | JobStatus::Active));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_for_file(
        self: &Arc<Self>,
        gid: &str,
        local_path: PathBuf,
        remote_relative: String,
        category: Option<String>,
        task_kind: &str,
        override_sink_id: Option<String>,
        keep_local: bool,
    ) {
        let remote_relative = match validate_remote_relative(&remote_relative) {
            Ok(safe) => safe,
            Err(e) => {
                eprintln!("upload: skipping {}: {e}", local_path.display());
                return;
            }
        };
        let size = match std::fs::metadata(&local_path) {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => {
                eprintln!("upload: skipping {}: not a file", local_path.display());
                return;
            }
            Err(e) => {
                eprintln!("upload: skipping {}: {e}", local_path.display());
                return;
            }
        };
        let chosen_sink = self.pick_sink(
            &local_path,
            size,
            category.as_deref(),
            task_kind,
            override_sink_id,
        );

        let Some(sink_id) = chosen_sink else {
            return;
        };

        let mut sink_record = {
            let s = self.store.lock();
            match s.sinks.iter().find(|x| x.id == sink_id).cloned() {
                Some(r) => r,
                None => {
                    eprintln!("upload: sink {sink_id} disappeared before enqueue");
                    return;
                }
            }
        };
        if (task_kind == "torrent" || keep_local)
            && sink_record.post_action != PostUploadAction::Keep
        {
            eprintln!("upload: keeping local files of {gid} despite post-action");
            sink_record.post_action = PostUploadAction::Keep;
        }

        let job_id = uuid::Uuid::new_v4().to_string();
        let job = UploadJob {
            id: job_id.clone(),
            gid: gid.to_string(),
            sink_id: sink_id.clone(),
            local_path: local_path.clone(),
            remote_relative: remote_relative.clone(),
            size,
            uploaded: 0,
            status: JobStatus::Queued,
            error: None,
            created_at: now_u64(),
            started_at: None,
            finished_at: None,
        };

        {
            let mut jobs = self.jobs.lock();
            jobs.insert(job_id.clone(), job.clone());
            prune_terminal_jobs(&mut jobs, MAX_TERMINAL_JOBS);
        }
        let cancel = CancelToken::new();
        self.cancels.lock().insert(job_id.clone(), cancel.clone());
        self.emit_event("engine:upload-queued", &job);

        let this = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name(format!("risuko-upload-{job_id}"))
            .spawn(move || {
                this.run_job(
                    job_id,
                    sink_record,
                    local_path,
                    remote_relative,
                    size,
                    cancel,
                );
            });
    }

    fn pick_sink(
        &self,
        local_path: &Path,
        size: u64,
        category: Option<&str>,
        task_kind: &str,
        override_sink_id: Option<String>,
    ) -> Option<String> {
        let s = self.store.lock();
        if let Some(id) = override_sink_id {
            return if s.sinks.iter().any(|x| x.id == id) {
                Some(id)
            } else {
                None
            };
        }
        let input = RuleInput {
            file_path: local_path,
            size,
            category,
            task_kind,
        };
        if let Some(sink_id) = select_rule_sink(&s.rules, &input) {
            return Some(sink_id.to_string());
        }
        s.default_sink_id.clone()
    }

    fn invalidate_sink_runtime(&self, id: &str) {
        self.sink_runtimes.lock().remove(id);
    }

    fn sink_runtime_for(&self, record: &UploadSinkRecord) -> Result<BoxedSink, String> {
        let (current_cfg, cached) = {
            let s = self.store.lock();
            let current = s.sinks.iter().find(|x| x.id == record.id).cloned();
            let cached = self.sink_runtimes.lock().get(&record.id).cloned();
            (current.map(|c| c.config), cached)
        };
        let Some(cfg) = current_cfg else {
            return build_sink_runtime(&record.config);
        };
        if let Some(rt) = cached {
            return Ok(rt);
        }
        let rt = build_sink_runtime(&cfg)?;
        self.sink_runtimes
            .lock()
            .insert(record.id.clone(), rt.clone());
        Ok(rt)
    }

    fn run_job(
        self: Arc<Self>,
        job_id: String,
        sink_record: UploadSinkRecord,
        local_path: PathBuf,
        remote_relative: String,
        size: u64,
        cancel: CancelToken,
    ) {
        let sem = self.semaphore.lock().clone();
        if !sem.acquire(&cancel) {
            self.cancels.lock().remove(&job_id);
            if cancel.is_cancelled() {
                self.cancel_job_state(&job_id);
            }
            return;
        }
        let permit = Permit { sem };

        if cancel.is_cancelled() {
            drop(permit);
            self.cancels.lock().remove(&job_id);
            self.cancel_job_state(&job_id);
            return;
        }

        let tx = watch::Sender::new(UploadProgress {
            uploaded: 0,
            total: size,
        });
        let rx = tx.subscribe();
        self.active.lock().insert(job_id.clone(), rx);

        let snapshot = {
            let mut jobs = self.jobs.lock();
            jobs.get_mut(&job_id).map(|j| {
                j.status = JobStatus::Active;
                j.started_at = Some(now_u64());
                j.clone()
            })
        };
        if let Some(snap) = snapshot {
            self.emit_event("engine:upload-start", &snap);
        }

        let sink_runtime = match self.sink_runtime_for(&sink_record) {
            Ok(r) => r,
            Err(e) => {
                drop(permit);
                self.cleanup_active(&job_id);
                self.fail_job(&job_id, &format!("sink init failed: {e}"));
                return;
            }
        };

        let file = UploadFile {
            local_path: local_path.clone(),
            remote_relative,
            size,
        };
        let ctl = UploadControl {
            cancel: cancel.clone(),
            progress: tx,
        };

        let mut attempt = 1;
        let result = loop {
            let res = sink_runtime.upload(&file, &ctl);
            match res {
                Err(e)
                    if attempt < MAX_UPLOAD_ATTEMPTS && !cancel.is_cancelled() && e.retryable =>
                {
                    eprintln!("upload {job_id}: attempt {attempt} failed ({e}), retrying");
                    ctl.report(0, size);
                    let delay = upload_retry_delay(attempt);
                    let deadline = std::time::Instant::now() + delay;
                    while std::time::Instant::now() < deadline {
                        if cancel.is_cancelled() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    attempt += 1;
                }
                other => break other,
            }
        };
        drop(permit);
        self.cleanup_active(&job_id);

        match result {
            Ok(_remote_url) => {
                if let Err(e) = run_post_action(
                    &local_path,
                    &file.remote_relative,
                    sink_record.post_action,
                    sink_record.move_target.as_deref(),
                ) {
                    eprintln!("upload {job_id}: post-action failed: {e}");
                }
                self.complete_job(&job_id);
                self.touch_sink_used(&sink_record.id);
            }
            Err(e) => {
                if cancel.is_cancelled() {
                    self.cancel_job_state(&job_id);
                } else {
                    self.fail_job(&job_id, &e.message);
                }
            }
        }
    }

    fn cleanup_active(&self, job_id: &str) {
        self.active.lock().remove(job_id);
        self.cancels.lock().remove(job_id);
    }

    fn complete_job(&self, job_id: &str) {
        let snapshot = {
            let mut jobs = self.jobs.lock();
            jobs.get_mut(job_id).map(|j| {
                j.status = JobStatus::Complete;
                j.uploaded = j.size;
                j.finished_at = Some(now_u64());
                j.clone()
            })
        };
        if let Some(snapshot) = snapshot {
            self.emit_event("engine:upload-complete", &snapshot);
        }
    }

    fn fail_job(&self, job_id: &str, error: &str) {
        let snapshot = {
            let mut jobs = self.jobs.lock();
            jobs.get_mut(job_id).map(|j| {
                j.status = JobStatus::Failed;
                j.error = Some(error.to_string());
                j.finished_at = Some(now_u64());
                j.clone()
            })
        };
        if let Some(snapshot) = snapshot {
            self.emit_event("engine:upload-error", &snapshot);
        }
    }

    fn cancel_job_state(&self, job_id: &str) {
        let snapshot = {
            let mut jobs = self.jobs.lock();
            jobs.get_mut(job_id).map(|j| {
                j.status = JobStatus::Cancelled;
                j.finished_at = Some(now_u64());
                j.clone()
            })
        };
        if let Some(snapshot) = snapshot {
            self.emit_event("engine:upload-cancelled", &snapshot);
        }
    }

    fn touch_sink_used(&self, sink_id: &str) {
        let now = now_u64();
        let changed = {
            let mut s = self.store.lock();
            match s.sinks.iter_mut().find(|x| x.id == sink_id) {
                Some(sink) if sink.last_used_at != Some(now) => {
                    sink.last_used_at = Some(now);
                    true
                }
                _ => false,
            }
        };
        if changed {
            let _ = self.save();
        }
    }

    fn emit_event(&self, name: &str, job: &UploadJob) {
        match serde_json::to_value(job) {
            Ok(v) => self.event_sink.emit(name, v),
            Err(e) => eprintln!("upload event serialize failed: {e}"),
        }
    }
}

struct Permit {
    sem: Arc<Semaphore>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.sem.release();
    }
}

fn prune_terminal_jobs(jobs: &mut HashMap<String, UploadJob>, max_terminal: usize) {
    let mut terminal: Vec<(u64, String)> = jobs
        .values()
        .filter(|j| {
            matches!(
                j.status,
                JobStatus::Complete | JobStatus::Failed | JobStatus::Cancelled
            )
        })
        .map(|j| (j.created_at, j.id.clone()))
        .collect();
    if terminal.len() <= max_terminal {
        return;
    }
    terminal.sort_by_key(|(created_at, _)| *created_at);
    let to_remove = terminal.len() - max_terminal;
    for (_, id) in terminal.into_iter().take(to_remove) {
        jobs.remove(&id);
    }
}

pub fn build_sink_runtime(cfg: &SinkConfig) -> Result<BoxedSink, String> {
    match cfg {
        SinkConfig::Webdav(c) => Ok(Arc::new(WebdavSink::new(c.clone())?)),
        SinkConfig::S3(c) => Ok(Arc::new(S3Sink::new(c.clone())?)),
        SinkConfig::Sftp(_) => {
            Err("SFTP sink is not available yet (russh transport not ported)".into())
        }
        SinkConfig::Ftp(c) => Ok(Arc::new(FtpSink::new(c.clone())?)),
    }
}

fn move_destination(target: &Path, remote_relative: &str, path: &Path) -> Option<PathBuf> {
    let mut dst = target.to_path_buf();
    let mut any = false;
    for comp in Path::new(remote_relative).components() {
        if let std::path::Component::Normal(part) = comp {
            dst.push(part);
            any = true;
        }
    }
    if !any {
        dst.push(path.file_name()?);
    }
    Some(dst)
}

fn free_destination(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path
        .file_stem()
        .and_then(|v| v.to_str())
        .unwrap_or("file")
        .to_string();
    let ext = path
        .extension()
        .and_then(|v| v.to_str())
        .map(str::to_string);
    for index in 1..10_000u32 {
        let name = match &ext {
            Some(ext) => format!("{stem} ({index}).{ext}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = path.with_file_name(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    path.with_file_name(format!("{stem}.{}", uuid::Uuid::new_v4().simple()))
}

fn upload_retry_delay(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_secs(2u64.saturating_mul(u64::from(attempt)).min(30))
}

fn run_post_action(
    path: &Path,
    remote_relative: &str,
    action: PostUploadAction,
    move_target: Option<&Path>,
) -> Result<(), String> {
    match action {
        PostUploadAction::Keep => Ok(()),
        PostUploadAction::Trash => {
            std::fs::remove_file(path).map_err(|e| format!("remove {}: {e}", path.display()))
        }
        PostUploadAction::Move => {
            let target = match move_target {
                Some(t) => t,
                None => return Err("move post-action requires move_target".into()),
            };
            std::fs::create_dir_all(target)
                .map_err(|e| format!("mkdir {}: {e}", target.display()))?;
            let dst = move_destination(target, remote_relative, path)
                .ok_or_else(|| "source has no file name".to_string())?;
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
            let dst = free_destination(dst);
            if let Err(e) = std::fs::rename(path, &dst) {
                if !is_cross_device_error(&e) {
                    return Err(format!(
                        "rename {} -> {}: {e}",
                        path.display(),
                        dst.display()
                    ));
                }
                std::fs::copy(path, &dst)
                    .map_err(|e| format!("copy {} -> {}: {e}", path.display(), dst.display()))?;
                std::fs::remove_file(path)
                    .map_err(|e| format!("cleanup {}: {e}", path.display()))?;
            }
            Ok(())
        }
    }
}

fn same_host(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

fn same_endpoint(a: &str, b: &str) -> bool {
    let parse = |value: &str| reqwest::Url::parse(value.trim().trim_end_matches('/'));
    match (parse(a), parse(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub fn same_sink_destination(a: &SinkConfig, b: &SinkConfig) -> bool {
    match (a, b) {
        (SinkConfig::Webdav(a), SinkConfig::Webdav(b)) => same_endpoint(&a.endpoint, &b.endpoint),
        (SinkConfig::S3(a), SinkConfig::S3(b)) => {
            same_endpoint(&a.endpoint, &b.endpoint) && a.bucket.trim() == b.bucket.trim()
        }
        (SinkConfig::Sftp(a), SinkConfig::Sftp(b)) => {
            same_host(&a.host, &b.host) && a.port == b.port
        }
        (SinkConfig::Ftp(a), SinkConfig::Ftp(b)) => {
            same_host(&a.host, &b.host) && a.port == b.port && a.secure == b.secure
        }
        _ => false,
    }
}

fn merge_secrets(new: &mut SinkConfig, old: &SinkConfig) {
    if !same_sink_destination(new, old) {
        return;
    }
    match (new, old) {
        (SinkConfig::Webdav(n), SinkConfig::Webdav(o)) if n.password.is_empty() => {
            n.password = o.password.clone();
        }
        (SinkConfig::S3(n), SinkConfig::S3(o)) if n.secret_access_key.is_empty() => {
            n.secret_access_key = o.secret_access_key.clone();
        }
        (SinkConfig::Sftp(n), SinkConfig::Sftp(o)) => {
            if n.password.is_empty() {
                n.password = o.password.clone();
            }
            if n.private_key.is_empty() {
                n.private_key = o.private_key.clone();
            }
        }
        (SinkConfig::Ftp(n), SinkConfig::Ftp(o)) if n.password.is_empty() => {
            n.password = o.password.clone();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::risuko::upload_sink::{FtpConfig, WebdavConfig};

    struct Noop;
    impl EventSink for Noop {
        fn emit(&self, _event: &str, _payload: Value) {}
    }

    struct MemStore(RisukoMutex<HashMap<String, Value>>);
    impl StorageBackend for MemStore {
        fn load(&self, key: &str) -> Result<Option<Value>, String> {
            Ok(self.0.lock().get(key).cloned())
        }
        fn save(&self, key: &str, value: &Value) -> Result<(), String> {
            self.0.lock().insert(key.to_string(), value.clone());
            Ok(())
        }
    }

    fn manager() -> UploadSinkManager {
        UploadSinkManager::new(
            Arc::new(MemStore(RisukoMutex::new(HashMap::new()))),
            Arc::new(Noop),
        )
    }

    fn webdav(endpoint: &str) -> SinkConfig {
        SinkConfig::Webdav(WebdavConfig {
            endpoint: endpoint.into(),
            base_path: "/risuko".into(),
            username: "u".into(),
            password: "p".into(),
            insecure: false,
        })
    }

    fn ftp(host: &str) -> SinkConfig {
        SinkConfig::Ftp(FtpConfig {
            host: host.into(),
            port: 21,
            username: "u".into(),
            password: "p".into(),
            base_path: "/up".into(),
            secure: false,
            insecure: false,
        })
    }

    fn record(label: &str, config: SinkConfig) -> UploadSinkRecord {
        UploadSinkRecord {
            id: String::new(),
            label: label.into(),
            config,
            post_action: PostUploadAction::Keep,
            move_target: None,
            created_at: 0,
            last_used_at: None,
        }
    }

    #[test]
    fn sink_crud_and_default() {
        let mgr = manager();
        let first = mgr
            .add_sink(record("First", webdav("https://dav.example.com")))
            .unwrap();
        assert!(!first.id.is_empty());
        assert!(first.created_at > 0);
        assert_eq!(mgr.default_sink_id(), Some(first.id.clone()));
        assert!(mgr
            .add_sink(UploadSinkRecord {
                id: first.id.clone(),
                ..record("dup", ftp("ftp.example.com"))
            })
            .is_err());
        let mut updated = first.clone();
        updated.label = "New".into();
        mgr.update_sink(updated).unwrap();
        assert_eq!(mgr.list_sinks()[0].label, "New");
        mgr.remove_sink(&first.id).unwrap();
        assert!(mgr.list_sinks().is_empty());
        assert_eq!(mgr.default_sink_id(), None);
    }

    #[test]
    fn update_sink_inherits_secret_when_empty() {
        let mgr = manager();
        let created = mgr
            .add_sink(record("A", webdav("https://dav.example.com")))
            .unwrap();
        let mut updated = created.clone();
        if let SinkConfig::Webdav(c) = &mut updated.config {
            c.password.clear();
        }
        mgr.update_sink(updated).unwrap();
        match &mgr.list_sinks()[0].config {
            SinkConfig::Webdav(c) => assert_eq!(c.password, "p"),
            _ => panic!("expected webdav"),
        }
    }

    #[test]
    fn load_and_save_round_trip() {
        let mgr = manager();
        let created = mgr
            .add_sink(record("Saved", webdav("https://dav.example.com")))
            .unwrap();
        let mgr2 = UploadSinkManager::new(Arc::clone(&mgr.storage), Arc::new(Noop));
        mgr2.load().unwrap();
        assert_eq!(mgr2.list_sinks().len(), 1);
        assert_eq!(mgr2.list_sinks()[0].id, created.id);
    }

    #[test]
    fn build_sink_runtime_checks_configs() {
        assert!(build_sink_runtime(&webdav("https://dav.example.com")).is_ok());
        assert!(build_sink_runtime(&webdav("not a url")).is_err());
        assert!(build_sink_runtime(&ftp("ftp.example.com")).is_ok());
        assert!(build_sink_runtime(&ftp("")).is_err());
        assert!(build_sink_runtime(&SinkConfig::Sftp(
            crate::engines::risuko::upload_sink::SftpConfig {
                host: "h".into(),
                port: 22,
                username: "u".into(),
                password: "p".into(),
                private_key: String::new(),
                base_path: String::new()
            }
        ))
        .is_err());
    }

    #[test]
    fn move_post_action_never_overwrites_and_preserves_subtree() {
        let base = std::env::temp_dir().join(format!(
            "risuko-upload-move-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(dst_dir.join("a")).unwrap();
        let src = src_dir.join("f.bin");
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(dst_dir.join("a/f.bin"), b"old").unwrap();
        run_post_action(&src, "a/f.bin", PostUploadAction::Move, Some(&dst_dir)).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(dst_dir.join("a/f.bin")).unwrap(), b"old");
        assert_eq!(std::fs::read(dst_dir.join("a/f (1).bin")).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn trash_post_action_removes_only_after_called() {
        let dir = std::env::temp_dir().join(format!(
            "risuko-upload-trash-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.bin");
        std::fs::write(&f, b"x").unwrap();
        run_post_action(&f, "x.bin", PostUploadAction::Trash, None).unwrap();
        assert!(!f.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_sink_destination_and_secret_merge() {
        let a = webdav("https://dav.example.com/");
        let b = webdav("https://dav.example.com");
        assert!(same_sink_destination(&a, &b));
        assert!(!same_sink_destination(
            &webdav("https://a"),
            &webdav("https://b")
        ));
        assert!(same_sink_destination(&ftp("H"), &ftp("h")));
    }
}
