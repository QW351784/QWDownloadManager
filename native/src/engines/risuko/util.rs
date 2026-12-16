//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/util.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：HTTP 代理类型改用本地 `super::proxy`。

pub(crate) use super::filename::safe_filename;

pub(crate) fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) const ERROR_SNIPPET_BYTES: usize = 512;

pub(crate) const RESPONSE_BODY_LIMIT: usize = 64 * 1024;

pub(crate) fn atomic_saturating_sub(counter: &std::sync::atomic::AtomicU64, amount: u64) {
    use std::sync::atomic::Ordering;
    let mut current = counter.load(Ordering::Relaxed);
    while let Err(actual) = counter.compare_exchange_weak(
        current,
        current.saturating_sub(amount),
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        current = actual;
    }
}

pub(crate) fn reserve_unique_path(
    dir: &std::path::Path,
    name: &str,
) -> Result<std::path::PathBuf, String> {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    for n in 0u32.. {
        let candidate = if n == 0 {
            dir.join(name)
        } else {
            dir.join(format!("{stem}.{n}{ext}"))
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed to reserve output file: {e}")),
        }
    }
    Err("Failed to reserve output filename".to_string())
}

pub(crate) fn dedup_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }

    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };

    for n in 1u32.. {
        let numbered = if ext.is_empty() {
            format!("{stem}.{n}")
        } else {
            format!("{stem}.{n}{ext}")
        };
        let path = dir.join(&numbered);
        if !path.exists() {
            return path;
        }
    }
    candidate
}

pub(crate) fn is_cross_device_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    match e.raw_os_error() {
        #[cfg(unix)]
        Some(18) => true,
        #[cfg(windows)]
        Some(17) => true,
        _ => false,
    }
}

pub(crate) fn http_proxy_from_options(
    options: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<super::proxy::ProxyConnector>, String> {
    let server = options
        .get("all-proxy")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    if server.is_empty() {
        return Ok(None);
    }
    let proxy = super::proxy::Proxy::all(server)
        .map_err(|error| format!("Invalid HTTP profile proxy: {error}"))?;
    let bypass = options
        .get("no-proxy")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    Ok(Some(super::proxy::ProxyConnector::from_proxy(
        proxy.with_no_proxy(super::proxy::NoProxy::parse(bypass)),
    )))
}

pub(crate) fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim_start();
    if trimmed
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("ed2k:"))
    {
        return raw.to_string();
    }
    let Ok(url) = reqwest::Url::parse(raw) else {
        return "<unparsable url>".to_string();
    };
    if url.scheme() == "magnet" {
        let mut hash = None;
        let mut trackers = 0usize;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "xt" if hash.is_none() => hash = Some(value.into_owned()),
                "tr" => trackers += 1,
                _ => {}
            }
        }
        return format!(
            "magnet:?xt={} ({trackers} trackers)",
            hash.unwrap_or_default()
        );
    }
    if url.cannot_be_a_base() {
        return format!("{}:<redacted>", url.scheme());
    }
    let mut out = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        out.push(':');
        out.push_str(&port.to_string());
    }
    out.push_str(url.path());
    if url.query().is_some_and(|query| !query.is_empty()) {
        out.push_str("?<redacted>");
    }
    out
}

pub(crate) fn redact_urls(raw: &[String]) -> Vec<String> {
    raw.iter().map(|uri| redact_url(uri)).collect()
}

#[cfg(test)]
mod tests {
    use super::{atomic_saturating_sub, redact_url, redact_urls, reserve_unique_path};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn atomic_saturating_sub_never_underflows() {
        let counter = AtomicU64::new(5);
        atomic_saturating_sub(&counter, 3);
        assert_eq!(counter.load(Ordering::Relaxed), 2);
        atomic_saturating_sub(&counter, 10);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn reserve_unique_path_creates_exclusive_files() {
        let dir = std::env::temp_dir().join(format!("risuko-util-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = reserve_unique_path(&dir, "a.bin").unwrap();
        let second = reserve_unique_path(&dir, "a.bin").unwrap();
        assert_eq!(first.file_name().unwrap(), "a.bin");
        assert_eq!(second.file_name().unwrap(), "a.1.bin");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn util_redact_url_matches_upstream() {
        assert_eq!(
            redact_url("https://user:secret@example.com:8443/a/b.zip?token=abc&x=1#frag"),
            "https://example.com:8443/a/b.zip?<redacted>"
        );
        assert_eq!(redact_url("not a url"), "<unparsable url>");
        let raw = vec![
            "https://u:p@a.example/x?t=1".to_string(),
            "http://b.example/y".to_string(),
        ];
        assert_eq!(
            redact_urls(&raw),
            vec![
                "https://a.example/x?<redacted>".to_string(),
                "http://b.example/y".to_string()
            ]
        );
    }
}
