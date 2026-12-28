//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-trust-store.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;

pub const CA_BUNDLE_FILENAME: &str = "aria2-ca-bundle.pem";

const PROXY_ENVIRONMENT_KEYS: &[&str] = &[
    "http_proxy",
    "https_proxy",
    "ftp_proxy",
    "all_proxy",
    "no_proxy",
];

const WINDOWS_OPENSSL_OVERRIDE_KEYS: &[&str] = &[
    "openssl_conf",
    "openssl_conf_include",
    "openssl_engines",
    "openssl_modules",
    "openssl_ia32cap",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aria2CertificateSource {
    System,
    Bundled,
}

pub type EnvMap = BTreeMap<String, String>;
pub type GetCertificates = Arc<dyn Fn(Aria2CertificateSource) -> Vec<String> + Send + Sync>;

pub struct Aria2TrustStoreOptions {
    pub platform: Option<String>,
    pub env: Option<EnvMap>,
    pub get_certificates: Option<GetCertificates>,
}

impl Default for Aria2TrustStoreOptions {
    fn default() -> Self {
        Self {
            platform: None,
            env: None,
            get_certificates: None,
        }
    }
}

fn normalize_certificates(certificates: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for certificate in certificates {
        let trimmed = certificate.trim().to_string();
        if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
            out.push(trimmed);
        }
    }
    out
}

fn without_keys(env: &EnvMap, keys: &[&str]) -> EnvMap {
    env.iter()
        .filter(|(key, _)| !keys.contains(&key.to_lowercase().as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn default_process_env() -> EnvMap {
    std::env::vars().collect()
}

fn default_get_certificates(source: Aria2CertificateSource) -> Vec<String> {
    // 系统根证书读取属于宿主环境注入面：Linux 由调用方注入；默认空表示
    // 需要 bundled 兜底。这里只读取常见的系统 CA 文件作为便捷默认。
    match source {
        Aria2CertificateSource::System => {
            let candidates = [
                "/etc/ssl/certs/ca-certificates.crt",
                "/etc/pki/tls/certs/ca-bundle.crt",
                "/etc/ssl/cert.pem",
            ];
            for path in candidates {
                if let Ok(text) = std::fs::read_to_string(path) {
                    return text
                        .split("-----BEGIN CERTIFICATE-----")
                        .skip(1)
                        .map(|part| format!("-----BEGIN CERTIFICATE-----{part}"))
                        .collect();
                }
            }
            Vec::new()
        }
        Aria2CertificateSource::Bundled => Vec::new(),
    }
}

pub struct Aria2TrustStore {
    platform: String,
    env: EnvMap,
    get_certificates: GetCertificates,
    user_config_dir: PathBuf,
    bundle_path: String,
}

impl Aria2TrustStore {
    pub fn new(user_config_dir: impl AsRef<Path>, options: Aria2TrustStoreOptions) -> Self {
        let dir = user_config_dir.as_ref().to_path_buf();
        let bundle_path = dir.join(CA_BUNDLE_FILENAME).to_string_lossy().into_owned();
        Self {
            platform: options
                .platform
                .unwrap_or_else(|| std::env::consts::OS.to_string()),
            env: options.env.unwrap_or_else(default_process_env),
            get_certificates: options
                .get_certificates
                .unwrap_or_else(|| Arc::new(default_get_certificates)),
            user_config_dir: dir,
            bundle_path,
        }
    }

    pub fn bundle_path(&self) -> &str {
        &self.bundle_path
    }

    /// 准备子进程环境：清除代理环境变量（win32 额外清除 OpenSSL 覆盖项）；
    /// Linux 上生成合并 CA bundle 并设置 `SSL_CERT_FILE`。
    pub async fn prepare_environment(&self) -> Result<EnvMap, String> {
        let mut child_environment = without_keys(&self.env, PROXY_ENVIRONMENT_KEYS);
        if self.platform == "win32" {
            // 打包的 Windows 引擎静态链接 OpenSSL 与 providers；机器级
            // OpenSSL 配置不得替换其配置、provider 路径或 CPU 分派。
            child_environment = without_keys(&child_environment, WINDOWS_OPENSSL_OVERRIDE_KEYS);
        }
        if self.platform != "linux" {
            return Ok(child_environment);
        }
        // 调用方显式提供 OpenSSL 信任库时原样沿用。
        let caller_provided = |key: &str| {
            self.env
                .get(key)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
        };
        if caller_provided("SSL_CERT_FILE") || caller_provided("SSL_CERT_DIR") {
            return Ok(child_environment);
        }

        let mut certificates = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.get_certificates)(Aria2CertificateSource::System)
        })) {
            Ok(list) => normalize_certificates(list),
            Err(_) => Vec::new(),
        };
        if certificates.is_empty() {
            certificates =
                normalize_certificates((self.get_certificates)(Aria2CertificateSource::Bundled));
        }
        if certificates.is_empty() {
            return Err("No CA certificates are available for aria2 HTTPS".into());
        }
        fs::create_dir_all(&self.user_config_dir)
            .await
            .map_err(|e| e.to_string())?;
        let contents = format!("{}\n", certificates.join("\n"));
        write_atomic_0600(&self.bundle_path, contents.as_bytes()).await?;
        child_environment.insert("SSL_CERT_FILE".into(), self.bundle_path.clone());
        Ok(child_environment)
    }
}

async fn write_atomic_0600(path: &str, contents: &[u8]) -> Result<(), String> {
    let temp = format!("{path}.tmp-{}", std::process::id());
    fs::write(&temp, contents)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(|e| e.to_string())?;
    }
    if let Err(error) = fs::rename(&temp, path).await {
        let _ = fs::remove_file(&temp).await;
        return Err(error.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn strips_proxy_env_and_keeps_other_platform_env() {
        let store = Aria2TrustStore::new(
            std::env::temp_dir().join("qw-trust-mac"),
            Aria2TrustStoreOptions {
                platform: Some("darwin".into()),
                env: Some(env(&[
                    ("HTTP_PROXY", "http://bad:1"),
                    ("https_proxy", "http://bad:2"),
                    ("NO_PROXY", "localhost"),
                    ("PATH", "/usr/bin"),
                    ("SSL_CERT_FILE", "/custom/ca.pem"),
                ])),
                get_certificates: None,
            },
        );
        let out = store.prepare_environment().await.unwrap();
        assert!(!out.contains_key("HTTP_PROXY"));
        assert!(!out.contains_key("https_proxy"));
        assert!(!out.contains_key("NO_PROXY"));
        assert_eq!(out.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(
            out.get("SSL_CERT_FILE").map(String::as_str),
            Some("/custom/ca.pem")
        );
    }

    #[tokio::test]
    async fn windows_also_removes_openssl_overrides() {
        let store = Aria2TrustStore::new(
            std::env::temp_dir().join("qw-trust-win"),
            Aria2TrustStoreOptions {
                platform: Some("win32".into()),
                env: Some(env(&[
                    ("OPENSSL_CONF", "C:\\bad.cnf"),
                    ("OpenSSL_ia32cap", "~0x0"),
                    ("SystemRoot", "C:\\Windows"),
                ])),
                get_certificates: None,
            },
        );
        let out = store.prepare_environment().await.unwrap();
        assert!(!out.contains_key("OPENSSL_CONF"));
        assert!(!out.contains_key("OpenSSL_ia32cap"));
        assert_eq!(
            out.get("SystemRoot").map(String::as_str),
            Some("C:\\Windows")
        );
    }

    #[tokio::test]
    async fn linux_writes_system_bundle_and_sets_ssl_cert_file() {
        let dir = std::env::temp_dir().join(format!("qw-trust-linux-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Aria2TrustStore::new(
            &dir,
            Aria2TrustStoreOptions {
                platform: Some("linux".into()),
                env: Some(env(&[("PATH", "/usr/bin")])),
                get_certificates: Some(Arc::new(|source| match source {
                    Aria2CertificateSource::System => vec![
                        " CERT-A \n".into(),
                        "CERT-B".into(),
                        "CERT-A".into(),
                        "  ".into(),
                    ],
                    Aria2CertificateSource::Bundled => vec![],
                })),
            },
        );
        let out = store.prepare_environment().await.unwrap();
        let path = store.bundle_path().to_string();
        assert_eq!(
            out.get("SSL_CERT_FILE").map(String::as_str),
            Some(path.as_str())
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "CERT-A\nCERT-B\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[tokio::test]
    async fn linux_falls_back_to_bundled_and_respects_caller_trust_store() {
        let dir = std::env::temp_dir().join(format!("qw-trust-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Aria2TrustStore::new(
            &dir,
            Aria2TrustStoreOptions {
                platform: Some("linux".into()),
                env: Some(env(&[])),
                get_certificates: Some(Arc::new(|source| match source {
                    Aria2CertificateSource::System => vec![],
                    Aria2CertificateSource::Bundled => vec!["BUNDLED".into()],
                })),
            },
        );
        let out = store.prepare_environment().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(store.bundle_path()).unwrap(),
            "BUNDLED\n"
        );
        assert!(out.contains_key("SSL_CERT_FILE"));

        let caller = Aria2TrustStore::new(
            &dir,
            Aria2TrustStoreOptions {
                platform: Some("linux".into()),
                env: Some(env(&[("SSL_CERT_DIR", "/etc/ssl/certs")])),
                get_certificates: Some(Arc::new(|_| panic!("must not read certificates"))),
            },
        );
        let out = caller.prepare_environment().await.unwrap();
        assert_eq!(
            out.get("SSL_CERT_DIR").map(String::as_str),
            Some("/etc/ssl/certs")
        );
        assert!(!out.contains_key("SSL_CERT_FILE"));
    }

    #[tokio::test]
    async fn linux_without_any_certificates_fails() {
        let dir = std::env::temp_dir().join(format!("qw-trust-empty-{}", std::process::id()));
        let store = Aria2TrustStore::new(
            &dir,
            Aria2TrustStoreOptions {
                platform: Some("linux".into()),
                env: Some(env(&[])),
                get_certificates: Some(Arc::new(|_| vec![])),
            },
        );
        let err = store.prepare_environment().await.unwrap_err();
        assert_eq!(err, "No CA certificates are available for aria2 HTTPS");
    }
}
