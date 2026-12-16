//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/upload/s3.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：`risuko_http::Client` → `reqwest::blocking::Client`；流式上传用 `Body::sized(Read)`；
//! 多段上传按段顺序执行（保留 128 MiB 阈值、64 MiB 段、3 次重试、取消与进度语义）；`UploadSink` 为同步 trait。

use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hmac::{Hmac, Mac};
use reqwest::blocking::{Body, Client};
use reqwest::Url;
use sha2::{Digest, Sha256};

use super::upload_sink::{
    ensure_local_readable, validate_remote_base_path, validate_remote_relative, S3Config,
    UploadControl, UploadError, UploadFile, UploadSink,
};
use super::util::{atomic_saturating_sub, now_secs, ERROR_SNIPPET_BYTES, RESPONSE_BODY_LIMIT};

type HmacSha256 = Hmac<Sha256>;

const UNSIGNED: &str = "UNSIGNED-PAYLOAD";
const MULTIPART_THRESHOLD: u64 = 128 * 1024 * 1024;
const PART_ATTEMPTS: u32 = 3;
const DEFAULT_PART_SIZE: u64 = 64 * 1024 * 1024;
const MIN_PART_SIZE: u64 = 5 * 1024 * 1024;
const MAX_PARTS: u64 = 10_000;

pub struct S3Sink {
    cfg: S3Config,
    client: Client,
    base_url: Url,
    host_header: String,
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

fn read_snippet(resp: reqwest::blocking::Response, limit: usize) -> String {
    let mut buf = Vec::new();
    let _ = resp.take(limit as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn read_text_limited(resp: reqwest::blocking::Response, limit: usize) -> Result<String, String> {
    let mut buf = Vec::new();
    resp.take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read body: {e}"))?;
    if buf.len() > limit {
        return Err(format!("response body exceeds {limit} bytes"));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

struct SingleProgressReader {
    file: std::fs::File,
    sent: u64,
    total: u64,
    ctl: UploadControl,
}

impl Read for SingleProgressReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.ctl.cancel.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        let n = self.file.read(buf)?;
        if n > 0 {
            self.sent += n as u64;
            self.ctl.report(self.sent.min(self.total), self.total);
        }
        Ok(n)
    }
}

struct PartProgressReader {
    file: std::fs::File,
    remaining: u64,
    ctl: UploadControl,
    uploaded: Arc<AtomicU64>,
    part_last: Arc<AtomicU64>,
    total: u64,
}

impl Read for PartProgressReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.ctl.cancel.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        if self.remaining == 0 {
            return Ok(0);
        }
        let want = buf.len().min(self.remaining as usize);
        let n = self.file.read(&mut buf[..want])?;
        if n > 0 {
            self.remaining -= n as u64;
            self.part_last.fetch_add(n as u64, Ordering::Relaxed);
            let cum = self.uploaded.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
            self.ctl.report(cum.min(self.total), self.total);
        }
        Ok(n)
    }
}

fn sleep_cancelable(delay: Duration, ctl: &UploadControl) -> bool {
    let deadline = std::time::Instant::now() + delay;
    loop {
        if ctl.cancel.is_cancelled() {
            return false;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

impl S3Sink {
    pub fn new(cfg: S3Config) -> Result<Self, String> {
        let endpoint = cfg.endpoint.trim_end_matches('/');
        if endpoint.is_empty() {
            return Err("S3 endpoint is empty".into());
        }
        if cfg.bucket.trim().is_empty() {
            return Err("S3 bucket is empty".into());
        }
        if cfg.access_key_id.trim().is_empty() {
            return Err("S3 access key is empty".into());
        }
        if cfg.secret_access_key.trim().is_empty() {
            return Err("S3 secret access key is empty".into());
        }

        let base_url = Url::parse(endpoint).map_err(|e| format!("Invalid S3 endpoint URL: {e}"))?;
        let host_header = match base_url.port() {
            Some(p) => format!(
                "{}:{}",
                base_url
                    .host_str()
                    .ok_or_else(|| "S3 endpoint missing host".to_string())?,
                p
            ),
            None => base_url
                .host_str()
                .ok_or_else(|| "S3 endpoint missing host".to_string())?
                .to_string(),
        };

        validate_remote_base_path(&cfg.prefix)?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("risuko/upload")
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

        Ok(Self {
            cfg,
            client,
            base_url,
            host_header,
        })
    }

    fn object_key(&self, remote_relative: &str) -> String {
        let pre = self.cfg.prefix.trim_matches('/');
        let rel = remote_relative.trim_start_matches('/');
        if pre.is_empty() {
            rel.to_string()
        } else {
            format!("{pre}/{rel}")
        }
    }

    fn object_url(&self, key: &str) -> Result<Url, String> {
        let encoded = uri_encode(key, false);
        if self.cfg.force_path_style {
            let mut u = self.base_url.clone();
            let path = format!(
                "{}/{}/{}",
                u.path().trim_end_matches('/'),
                uri_encode(&self.cfg.bucket, false),
                encoded
            );
            u.set_path(&path);
            Ok(u)
        } else {
            let host = self
                .base_url
                .host_str()
                .ok_or_else(|| "S3 endpoint missing host".to_string())?;
            let scheme = self.base_url.scheme();
            let port_part = match self.base_url.port() {
                Some(p) => format!(":{p}"),
                None => String::new(),
            };
            let base_path = self.base_url.path().trim_end_matches('/');
            let s = format!(
                "{scheme}://{}.{host}{port_part}{base_path}/{encoded}",
                uri_encode(&self.cfg.bucket, false)
            );
            Url::parse(&s).map_err(|e| format!("Invalid object URL: {e}"))
        }
    }

    fn canonical_host(&self) -> String {
        if self.cfg.force_path_style {
            self.host_header.clone()
        } else {
            format!("{}.{}", self.cfg.bucket, self.host_header)
        }
    }

    fn sign_put(&self, url: &Url, amz_date: &str, datestamp: &str) -> String {
        self.sign_request("PUT", url, "", UNSIGNED, amz_date, datestamp)
    }

    fn sign_request(
        &self,
        method: &str,
        url: &Url,
        canonical_query: &str,
        payload_hash: &str,
        amz_date: &str,
        datestamp: &str,
    ) -> String {
        let region = if self.cfg.region.trim().is_empty() {
            "us-east-1"
        } else {
            self.cfg.region.trim()
        };
        let service = "s3";
        let host = self.canonical_host();

        let canonical_uri = canonical_uri(url.path());
        let canonical_headers =
            format!("host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";
        let canonical_request = format!(
            "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );

        let hashed_request = hex_encode(&Sha256::digest(canonical_request.as_bytes()));
        let scope = format!("{datestamp}/{region}/{service}/aws4_request");
        let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{hashed_request}");

        let signing_key =
            derive_signing_key(&self.cfg.secret_access_key, datestamp, region, service);
        let signature = hex_encode(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));

        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={signed_headers},Signature={signature}",
            self.cfg.access_key_id
        )
    }

    fn upload_multipart(
        &self,
        file: &UploadFile,
        ctl: &UploadControl,
    ) -> Result<String, UploadError> {
        let key = self.object_key(&file.remote_relative);
        let url = self.object_url(&key).map_err(UploadError::fatal)?;
        let part_size = choose_part_size(file.size);

        let upload_id = self.initiate_multipart(&url, ctl)?;

        let result = self.upload_parts_and_complete(file, ctl, &url, &upload_id, part_size);

        if result.is_err() {
            if let Err(e) = self.abort_multipart(&url, &upload_id) {
                eprintln!("S3 abort multipart {upload_id}: {e}");
            }
        }

        result
    }

    fn upload_parts_and_complete(
        &self,
        file: &UploadFile,
        ctl: &UploadControl,
        url: &Url,
        upload_id: &str,
        part_size: u64,
    ) -> Result<String, UploadError> {
        let total = file.size;

        let mut descriptors: Vec<(u32, u64, u64)> = Vec::new();
        let mut offset: u64 = 0;
        let mut part_number: u32 = 1;
        while offset < total {
            let len = part_size.min(total - offset);
            descriptors.push((part_number, offset, len));
            offset += len;
            if part_number as u64 >= MAX_PARTS && offset < total {
                return Err(UploadError::fatal(format!(
                    "S3 multipart: part count exceeded {MAX_PARTS} (file too large for chosen part size)"
                )));
            }
            part_number += 1;
        }

        let uploaded = Arc::new(AtomicU64::new(0));
        let mut parts: Vec<(u32, String)> = Vec::new();
        for (pn, off, len) in descriptors {
            if ctl.cancel.is_cancelled() {
                return Err(UploadError::fatal("cancelled"));
            }
            let etag =
                self.upload_part(file, ctl, url, upload_id, pn, off, len, &uploaded, total)?;
            parts.push((pn, etag));
        }
        parts.sort_by_key(|(pn, _)| *pn);

        self.complete_multipart(url, upload_id, &parts)?;
        ctl.report(total, total);
        Ok(url.to_string())
    }

    fn initiate_multipart(&self, url: &Url, ctl: &UploadControl) -> Result<String, UploadError> {
        if ctl.cancel.is_cancelled() {
            return Err(UploadError::fatal("cancelled"));
        }
        let mut init_url = url.clone();
        init_url.set_query(Some("uploads="));
        let now = chrono_now_utc();
        let auth = self.sign_request("POST", &init_url, "uploads=", UNSIGNED, &now.0, &now.1);
        let req = self
            .client
            .post(init_url.as_str())
            .header("host", self.canonical_host())
            .header("x-amz-content-sha256", UNSIGNED)
            .header("x-amz-date", now.0)
            .header("authorization", auth)
            .header("content-length", "0")
            .timeout(Duration::from_secs(30));

        let resp = req
            .send()
            .map_err(|e| UploadError::transient(format!("S3 initiate multipart: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let body = read_snippet(resp, ERROR_SNIPPET_BYTES);
            return Err(UploadError {
                message: format!("S3 initiate multipart returned {status}: {body}"),
                retryable: is_retryable_response(status.as_u16(), &body),
            });
        }
        let body = read_text_limited(resp, RESPONSE_BODY_LIMIT)
            .map_err(|e| UploadError::transient(format!("S3 initiate multipart read body: {e}")))?;
        parse_upload_id(&body).ok_or_else(|| {
            UploadError::transient(format!(
                "S3 initiate multipart: missing UploadId in response: {body}"
            ))
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_part(
        &self,
        file: &UploadFile,
        ctl: &UploadControl,
        url: &Url,
        upload_id: &str,
        part_number: u32,
        offset: u64,
        len: u64,
        uploaded: &Arc<AtomicU64>,
        total: u64,
    ) -> Result<String, UploadError> {
        let mut attempt = 1;
        loop {
            let part_last = Arc::new(AtomicU64::new(0));
            let res = self.upload_part_once(
                file,
                ctl,
                url,
                upload_id,
                part_number,
                offset,
                len,
                uploaded,
                total,
                &part_last,
            );
            let (err, retryable) = match res {
                Ok(etag) => return Ok(etag),
                Err(e) => e,
            };
            let sent = part_last.load(Ordering::Relaxed);
            atomic_saturating_sub(uploaded, sent);
            if !retryable || attempt >= PART_ATTEMPTS || ctl.cancel.is_cancelled() {
                return Err(UploadError {
                    message: err,
                    retryable,
                });
            }
            eprintln!("S3 UploadPart {part_number} attempt {attempt} failed: {err}");
            let backoff = Duration::from_secs(1 << (attempt - 1));
            if !sleep_cancelable(backoff, ctl) {
                return Err(UploadError::fatal("cancelled"));
            }
            attempt += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_part_once(
        &self,
        file: &UploadFile,
        ctl: &UploadControl,
        url: &Url,
        upload_id: &str,
        part_number: u32,
        offset: u64,
        len: u64,
        uploaded: &Arc<AtomicU64>,
        total: u64,
        part_last: &Arc<AtomicU64>,
    ) -> Result<String, (String, bool)> {
        let query = format!(
            "partNumber={part_number}&uploadId={}",
            uri_encode(upload_id, true)
        );
        let mut part_url = url.clone();
        part_url.set_query(Some(&query));

        let now = chrono_now_utc();
        let auth = self.sign_request("PUT", &part_url, &query, UNSIGNED, &now.0, &now.1);

        let mut f = std::fs::File::open(&file.local_path)
            .map_err(|e| (format!("open local file: {e}"), false))?;
        {
            use std::io::Seek;
            f.seek(std::io::SeekFrom::Start(offset))
                .map_err(|e| (format!("seek local file: {e}"), false))?;
        }
        let reader = PartProgressReader {
            file: f,
            remaining: len,
            ctl: ctl.clone(),
            uploaded: uploaded.clone(),
            part_last: part_last.clone(),
            total,
        };
        let req = self
            .client
            .put(part_url.as_str())
            .body(Body::sized(reader, len))
            .header("host", self.canonical_host())
            .header("x-amz-content-sha256", UNSIGNED)
            .header("x-amz-date", now.0)
            .header("authorization", auth)
            .header("content-length", len.to_string());

        let resp = req
            .send()
            .map_err(|e| (format!("S3 UploadPart {part_number}: {e}"), true))?;
        let status = resp.status();
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        if !status.is_success() {
            let body = read_snippet(resp, ERROR_SNIPPET_BYTES);
            return Err((
                format!("S3 UploadPart {part_number} returned {status}: {body}"),
                is_retryable_response(status.as_u16(), &body),
            ));
        }
        etag.ok_or_else(|| {
            (
                format!("S3 UploadPart {part_number}: missing ETag header"),
                false,
            )
        })
    }

    fn complete_multipart(
        &self,
        url: &Url,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<(), UploadError> {
        let body = build_complete_xml(parts);
        let body_bytes = body.into_bytes();
        let payload_hash = hex_encode(&Sha256::digest(&body_bytes));

        let query = format!("uploadId={}", uri_encode(upload_id, true));
        let mut complete_url = url.clone();
        complete_url.set_query(Some(&query));
        let now = chrono_now_utc();
        let auth = self.sign_request("POST", &complete_url, &query, &payload_hash, &now.0, &now.1);

        let req = self
            .client
            .post(complete_url.as_str())
            .body(body_bytes)
            .header("host", self.canonical_host())
            .header("x-amz-content-sha256", payload_hash)
            .header("x-amz-date", now.0)
            .header("authorization", auth)
            .header("content-type", "application/xml")
            .timeout(Duration::from_secs(300));

        let resp = req
            .send()
            .map_err(|e| UploadError::transient(format!("S3 CompleteMultipart: {e}")))?;
        let status = resp.status();
        let resp_body = read_text_limited(resp, RESPONSE_BODY_LIMIT).unwrap_or_default();
        if !status.is_success() {
            return Err(UploadError {
                message: format!("S3 CompleteMultipart returned {status}: {resp_body}"),
                retryable: is_retryable_response(status.as_u16(), &resp_body),
            });
        }
        if resp_body.contains("<Error>") {
            return Err(UploadError::transient(format!(
                "S3 CompleteMultipart error body: {resp_body}"
            )));
        }
        Ok(())
    }

    fn abort_multipart(&self, url: &Url, upload_id: &str) -> Result<(), String> {
        let query = format!("uploadId={}", uri_encode(upload_id, true));
        let mut abort_url = url.clone();
        abort_url.set_query(Some(&query));
        let now = chrono_now_utc();
        let auth = self.sign_request("DELETE", &abort_url, &query, UNSIGNED, &now.0, &now.1);
        let req = self
            .client
            .delete(abort_url.as_str())
            .header("host", self.canonical_host())
            .header("x-amz-content-sha256", UNSIGNED)
            .header("x-amz-date", now.0)
            .header("authorization", auth)
            .timeout(Duration::from_secs(30));
        let resp = req.send().map_err(|e| format!("S3 AbortMultipart: {e}"))?;
        let status = resp.status();
        if !status.is_success() && status.as_u16() != 404 {
            let body = read_snippet(resp, ERROR_SNIPPET_BYTES);
            return Err(format!("S3 AbortMultipart returned {status}: {body}"));
        }
        Ok(())
    }
}

impl UploadSink for S3Sink {
    fn upload(&self, file: &UploadFile, ctl: &UploadControl) -> Result<String, UploadError> {
        if ctl.cancel.is_cancelled() {
            return Err(UploadError::fatal("cancelled"));
        }
        let safe_rel =
            validate_remote_relative(&file.remote_relative).map_err(UploadError::fatal)?;
        ensure_local_readable(&file.local_path)?;

        if file.size > MULTIPART_THRESHOLD {
            let mut safe_file = file.clone();
            safe_file.remote_relative = safe_rel;
            return self.upload_multipart(&safe_file, ctl);
        }

        let key = self.object_key(&safe_rel);
        let url = self.object_url(&key).map_err(UploadError::fatal)?;

        let now = chrono_now_utc();
        let amz_date = now.0;
        let datestamp = now.1;

        let auth = self.sign_put(&url, &amz_date, &datestamp);
        let total = file.size;
        let f = std::fs::File::open(&file.local_path)
            .map_err(|e| UploadError::fatal(format!("open local file: {e}")))?;
        let reader = SingleProgressReader {
            file: f,
            sent: 0,
            total,
            ctl: ctl.clone(),
        };
        let req = self
            .client
            .put(url.as_str())
            .body(Body::sized(reader, total))
            .header("host", self.canonical_host())
            .header("x-amz-content-sha256", UNSIGNED)
            .header("x-amz-date", amz_date)
            .header("authorization", auth)
            .header("content-length", file.size.to_string());

        let resp = req
            .send()
            .map_err(|e| UploadError::transient(format!("PUT failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(|l| format!(" (Location: {l})"))
                .unwrap_or_default();
            let body = read_snippet(resp, ERROR_SNIPPET_BYTES);
            return Err(UploadError {
                message: format!("S3 PUT {url} returned {status}{location}: {body}"),
                retryable: !status.is_redirection()
                    && is_retryable_response(status.as_u16(), &body),
            });
        }

        ctl.report(file.size, file.size);
        Ok(url.to_string())
    }

    fn test(&self) -> Result<(), String> {
        let url = if self.cfg.force_path_style {
            let mut u = self.base_url.clone();
            let path = format!(
                "{}/{}",
                u.path().trim_end_matches('/'),
                uri_encode(&self.cfg.bucket, false)
            );
            u.set_path(&path);
            u
        } else {
            self.object_url("")?
        };

        let now = chrono_now_utc();
        let host = self.canonical_host();
        let auth = self.sign_request("HEAD", &url, "", UNSIGNED, &now.0, &now.1);

        let resp = self
            .client
            .request(reqwest::Method::HEAD, url.as_str())
            .header("host", host)
            .header("x-amz-content-sha256", UNSIGNED)
            .header("x-amz-date", now.0)
            .header("authorization", auth)
            .timeout(Duration::from_secs(15))
            .send()
            .map_err(|e| format!("HEAD bucket: {e}"))?;

        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        if status.as_u16() == 403 {
            let now = chrono_now_utc();
            let auth = self.sign_request("GET", &url, "", UNSIGNED, &now.0, &now.1);
            let resp = self
                .client
                .request(reqwest::Method::GET, url.as_str())
                .header("host", self.canonical_host())
                .header("x-amz-content-sha256", UNSIGNED)
                .header("x-amz-date", now.0)
                .header("authorization", auth)
                .timeout(Duration::from_secs(15))
                .send()
                .map_err(|e| format!("GET bucket: {e}"))?;
            let body = read_snippet(resp, ERROR_SNIPPET_BYTES);
            if s3_error_is_credential_failure(&body) {
                return Err(format!("S3 credentials rejected: {body}"));
            }
            return Ok(());
        }
        let body = read_snippet(resp, ERROR_SNIPPET_BYTES);
        Err(format!("S3 HEAD bucket returned {status}: {body}"))
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn derive_signing_key(secret: &str, datestamp: &str, region: &str, service: &str) -> Vec<u8> {
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), datestamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b'/' if !encode_slash => out.push('/'),
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

fn canonical_uri(path: &str) -> String {
    if path.is_empty() {
        "/".to_string()
    } else {
        let decoded = percent_encoding::percent_decode_str(path)
            .decode_utf8_lossy()
            .into_owned();
        uri_encode(&decoded, false)
    }
}

fn chrono_now_utc() -> (String, String) {
    let secs = now_secs().max(0) as u64;
    let (y, mo, d, h, mi, s) = epoch_to_ymdhms(secs);
    let amz = format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z");
    let day = format!("{y:04}{mo:02}{d:02}");
    (amz, day)
}

fn epoch_to_ymdhms(secs: u64) -> (i64, u8, u8, u8, u8, u8) {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let h = (rem / 3600) as u8;
    let mi = ((rem % 3600) / 60) as u8;
    let s = (rem % 60) as u8;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let mo = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
    let y = if mo <= 2 { y + 1 } else { y };
    (y, mo, d, h, mi, s)
}

fn is_retryable_status(code: u16) -> bool {
    code >= 500 || code == 408 || code == 429
}

fn is_retryable_response(code: u16, body: &str) -> bool {
    is_retryable_status(code) || (code == 400 && body.contains("<Code>RequestTimeout</Code>"))
}

fn s3_error_is_credential_failure(body: &str) -> bool {
    [
        "<Code>SignatureDoesNotMatch</Code>",
        "<Code>InvalidAccessKeyId</Code>",
        "<Code>InvalidToken</Code>",
        "<Code>ExpiredToken</Code>",
        "<Code>AuthorizationHeaderMalformed</Code>",
        "<Code>RequestTimeTooSkewed</Code>",
    ]
    .iter()
    .any(|code| body.contains(code))
}

fn choose_part_size(file_size: u64) -> u64 {
    let mut size = DEFAULT_PART_SIZE;
    while file_size.div_ceil(size) > MAX_PARTS {
        size = size.saturating_mul(2);
    }
    size.max(MIN_PART_SIZE)
}

fn parse_upload_id(xml: &str) -> Option<String> {
    let start = xml.find("<UploadId>")? + "<UploadId>".len();
    let end = xml[start..].find("</UploadId>")?;
    Some(xml[start..start + end].to_string())
}

fn build_complete_xml(parts: &[(u32, String)]) -> String {
    let mut s = String::with_capacity(64 + parts.len() * 96);
    s.push_str("<CompleteMultipartUpload>");
    for (n, etag) in parts {
        s.push_str("<Part><PartNumber>");
        s.push_str(&n.to_string());
        s.push_str("</PartNumber><ETag>");
        s.push_str(etag);
        s.push_str("</ETag></Part>");
    }
    s.push_str("</CompleteMultipartUpload>");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(endpoint: &str, bucket: &str, prefix: &str, path_style: bool) -> S3Config {
        S3Config {
            endpoint: endpoint.into(),
            region: "us-east-1".into(),
            bucket: bucket.into(),
            access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            prefix: prefix.into(),
            force_path_style: path_style,
        }
    }

    #[test]
    fn rejects_invalid_configs() {
        assert!(S3Sink::new(cfg("", "bkt", "", true)).is_err());
        assert!(S3Sink::new(cfg("https://s3.amazonaws.com", "", "", false)).is_err());
        let mut c = cfg("https://s3.amazonaws.com", "bkt", "", false);
        c.access_key_id.clear();
        assert!(S3Sink::new(c).is_err());
        assert!(S3Sink::new(cfg("not a url", "bkt", "", false)).is_err());
    }

    #[test]
    fn object_keys_and_urls() {
        let s = S3Sink::new(cfg("https://s3.amazonaws.com", "mybucket", "", true)).unwrap();
        assert_eq!(s.object_key("/file.bin"), "file.bin");
        assert_eq!(
            s.object_url("foo/bar.bin").unwrap().as_str(),
            "https://s3.amazonaws.com/mybucket/foo/bar.bin"
        );
        let s = S3Sink::new(cfg(
            "https://s3.amazonaws.com",
            "mybucket",
            "/uploads/",
            false,
        ))
        .unwrap();
        assert_eq!(s.object_key("dir/file.bin"), "uploads/dir/file.bin");
        assert_eq!(
            s.object_url(&s.object_key("foo/bar.bin")).unwrap().as_str(),
            "https://mybucket.s3.amazonaws.com/uploads/foo/bar.bin"
        );
        let s = S3Sink::new(cfg("http://minio.local:9000", "data", "", true)).unwrap();
        assert_eq!(s.canonical_host(), "minio.local:9000");
        assert_eq!(
            s.object_url("hello world.bin").unwrap().as_str(),
            "http://minio.local:9000/data/hello%20world.bin"
        );
        let s = S3Sink::new(cfg("http://s3.local:9000", "bkt", "", false)).unwrap();
        assert_eq!(s.canonical_host(), "bkt.s3.local:9000");
        assert_eq!(
            s.object_url("a.bin").unwrap().as_str(),
            "http://bkt.s3.local:9000/a.bin"
        );
    }

    #[test]
    fn epoch_conversion_matches_upstream() {
        assert_eq!(epoch_to_ymdhms(1_704_164_645), (2024, 1, 2, 3, 4, 5));
        assert_eq!(epoch_to_ymdhms(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(epoch_to_ymdhms(1_709_164_800), (2024, 2, 29, 0, 0, 0));
        assert_eq!(epoch_to_ymdhms(951_868_800), (2000, 3, 1, 0, 0, 0));
    }

    #[test]
    fn parts_and_xml_helpers() {
        assert_eq!(choose_part_size(10), DEFAULT_PART_SIZE);
        assert_eq!(choose_part_size(129 * 1024 * 1024), DEFAULT_PART_SIZE);
        let huge = MAX_PARTS * DEFAULT_PART_SIZE + 1;
        assert!(choose_part_size(huge) > DEFAULT_PART_SIZE);
        assert_eq!(parse_upload_id("<InitiateMultipartUploadResult><UploadId>abc</UploadId></InitiateMultipartUploadResult>").as_deref(), Some("abc"));
        assert_eq!(build_complete_xml(&[(1, "\"e1\"".into())]), "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>\"e1\"</ETag></Part></CompleteMultipartUpload>");
        assert!(is_retryable_response(503, ""));
        assert!(is_retryable_response(400, "<Code>RequestTimeout</Code>"));
        assert!(s3_error_is_credential_failure(
            "<Code>InvalidAccessKeyId</Code>"
        ));
        assert_eq!(uri_encode("a b/c", true), "a%20b%2Fc");
        assert_eq!(uri_encode("a b/c", false), "a%20b/c");
    }
}
