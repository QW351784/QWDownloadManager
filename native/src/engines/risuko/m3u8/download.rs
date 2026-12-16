//! 移植自 Risuko `crates/risuko-engine/src/engine/m3u8/download.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 当前批次先落 `parser` 拉取所需的 `RequestHeaders`/`NetrcStamp`/`select_variant`；
//! 完整 HLS 下载管线（解密、分片并发、合并）后续批次继续 1:1 搬运。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value};

use super::parser::Variant;
use crate::engines::risuko::http;
use crate::engines::risuko::mirror::Mutex;
use crate::engines::risuko::netrc::Netrc;

#[derive(Clone)]
pub(super) struct RequestHeaders {
    base: reqwest::header::HeaderMap,
    primary: String,
    options: Map<String, Value>,
    cache: Arc<Mutex<std::collections::HashMap<String, reqwest::header::HeaderMap>>>,
    netrc_cache: Arc<Mutex<Option<(NetrcStamp, Arc<Netrc>)>>>,
}

impl RequestHeaders {
    pub(super) fn new(options: &Map<String, Value>, primary: &str) -> Self {
        Self {
            base: http::build_headers(options),
            primary: primary.to_string(),
            options: options.clone(),
            cache: Arc::new(Mutex::new(std::collections::HashMap::new())),
            netrc_cache: Arc::new(Mutex::new(None)),
        }
    }

    fn load_netrc_cached(&self, path: &Path) -> Option<Arc<Netrc>> {
        let Some(stamp) = netrc_stamp(path) else {
            *self.netrc_cache.lock() = None;
            return None;
        };
        if let Some((cached_stamp, cached_netrc)) = self.netrc_cache.lock().as_ref() {
            if *cached_stamp == stamp {
                return Some(Arc::clone(cached_netrc));
            }
        }
        let parsed = Netrc::from_path(path).ok().map(Arc::new);
        let mut guard = self.netrc_cache.lock();
        *guard = parsed.as_ref().map(|n| (stamp, Arc::clone(n)));
        parsed
    }

    pub(super) fn for_url(&self, url: &str) -> reqwest::header::HeaderMap {
        let key = header_cache_key(url);
        let cached = self.cache.lock().get(&key).cloned();
        let mut headers = match cached {
            Some(cached) => cached,
            None => {
                let computed =
                    http::static_headers_for_uri(&self.base, url, &self.primary, &self.options);
                let mut cache = self.cache.lock();
                if cache.len() < 64 {
                    cache.insert(key, computed.clone());
                }
                computed
            }
        };
        http::apply_netrc_auth_with(&mut headers, url, &self.options, |path| {
            self.load_netrc_cached(path)
        });
        headers
    }
}

fn header_cache_key(url: &str) -> String {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        let scheme = parsed.scheme();
        let user = parsed.username();
        let pass = parsed.password().unwrap_or_default();
        let host = parsed.host_str().unwrap_or_default();
        let port = parsed.port_or_known_default().unwrap_or(0);
        format!("{scheme}://{user}:{pass}@{host}:{port}")
    } else {
        url.to_string()
    }
}

#[allow(dead_code)]
fn select_variant<'a>(variants: &'a [Variant], options: &Map<String, Value>) -> &'a Variant {
    if let Some(chosen_url) = options.get("m3u8-variant-url").and_then(|v| v.as_str()) {
        if let Some(v) = variants.iter().find(|v| v.url == chosen_url) {
            return v;
        }
    }

    variants
        .iter()
        .max_by_key(|v| v.bandwidth)
        .unwrap_or(&variants[0])
}

#[derive(Clone, PartialEq, Eq)]
struct NetrcStamp {
    path: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

fn netrc_stamp(path: &Path) -> Option<NetrcStamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(NetrcStamp {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
            ino: meta.ino(),
            ctime_nsec: meta.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(NetrcStamp {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}
