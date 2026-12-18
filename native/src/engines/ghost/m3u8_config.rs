//! 上游 `features/m3u8_pack/config.py` 的逐行移植（配置项与 N_m3u8DL-RE 运行时路径）。
//!
//! Qt 设置卡片不在此模块，只保留配置值、默认值、合法性约束与二进制运行时解析。

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use super::task::TaskError;

pub const M3U8_REPO: &str = "nilaoda/N_m3u8DL-RE";
pub const M3U8_MIRROR_REPO: &str = "XiaoYouChR/N_m3u8DL-RE-mirror";
pub const M3U8_BINARY_NAME: &str = "N_m3u8DL-RE";
pub const M3U8_OUTPUT_FORMATS: &[&str] = &["mp4", "mkv"];
pub const M3U8_SUBTITLE_FORMATS: &[&str] = &["SRT", "VTT"];
pub const M3U8_AUDIO_SELECTIONS: &[&str] = &["all", "best"];
pub const M3U8_DECRYPTION_ENGINES: &[&str] = &["FFmpeg", "MP4Decrypt", "Shaka Packager"];

/// 对应 `config.py::M3U8Config` 的全部配置项与默认值。
#[derive(Clone, Debug, PartialEq)]
pub struct M3U8Config {
    pub install_folder: PathBuf,
    pub associate_file_types: bool,
    pub output_format: String,
    pub subtitle_format: String,
    pub default_audio_selection: String,
    pub subtitle_languages: String,
    pub ad_keyword: String,
    pub should_omit_date_info: bool,
    pub should_allow_hls_multi_ext_map: bool,
    pub thread_count: i64,
    pub retry_count: i64,
    pub request_timeout: i64,
    pub should_concurrent_download: bool,
    pub should_check_segments_count: bool,
    pub should_append_url_params: bool,
    pub decryption_engine: String,
    pub decryption_binary_path: PathBuf,
    pub decryption_key_file: PathBuf,
    pub should_use_mp4_real_time_decryption: bool,
    pub live_wait_time: i64,
    pub live_take_count: i64,
}

impl Default for M3U8Config {
    fn default() -> Self {
        Self {
            install_folder: default_install_folder(),
            associate_file_types: false,
            output_format: "mp4".to_string(),
            subtitle_format: "SRT".to_string(),
            default_audio_selection: "all".to_string(),
            subtitle_languages: String::new(),
            ad_keyword: String::new(),
            should_omit_date_info: false,
            should_allow_hls_multi_ext_map: false,
            thread_count: 8,
            retry_count: 3,
            request_timeout: 100,
            should_concurrent_download: true,
            should_check_segments_count: true,
            should_append_url_params: false,
            decryption_engine: "FFmpeg".to_string(),
            decryption_binary_path: PathBuf::new(),
            decryption_key_file: PathBuf::new(),
            should_use_mp4_real_time_decryption: false,
            live_wait_time: 0,
            live_take_count: 0,
        }
    }
}

fn default_install_folder() -> PathBuf {
    let base = dirs::data_local_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("GhostDownloader").join("M3U8DL")
}

fn clamp_value(value: i64, min: i64, max: i64) -> i64 {
    value.clamp(min, max)
}

fn pick_option(value: &str, allowed: &[&str], fallback: &str) -> String {
    if allowed.contains(&value) {
        value.to_string()
    } else {
        fallback.to_string()
    }
}

impl M3U8Config {
    /// 按上游 `OptionsValidator`/`RangeValidator` 约束归一化配置值。
    pub fn normalized(mut self) -> Self {
        self.output_format = pick_option(&self.output_format, M3U8_OUTPUT_FORMATS, "mp4");
        self.subtitle_format = pick_option(&self.subtitle_format, M3U8_SUBTITLE_FORMATS, "SRT");
        self.default_audio_selection =
            pick_option(&self.default_audio_selection, M3U8_AUDIO_SELECTIONS, "all");
        self.decryption_engine =
            pick_option(&self.decryption_engine, M3U8_DECRYPTION_ENGINES, "FFmpeg");
        self.thread_count = clamp_value(self.thread_count, 1, 64);
        self.retry_count = clamp_value(self.retry_count, 0, 20);
        self.request_timeout = clamp_value(self.request_timeout, 5, 600);
        self.live_wait_time = clamp_value(self.live_wait_time, 0, 100_000);
        self.live_take_count = clamp_value(self.live_take_count, 0, 1000);
        self
    }

    pub fn is_ffmpeg_decryption(&self) -> bool {
        self.decryption_engine == "FFmpeg"
    }

    pub fn decryption_engine_flag(&self) -> &'static str {
        match self.decryption_engine.as_str() {
            "MP4Decrypt" => "MP4DECRYPT",
            "Shaka Packager" => "SHAKA_PACKAGER",
            _ => "FFMPEG",
        }
    }
}

/// 对应 `config.py::M3U8Runtime`。
#[derive(Clone, Debug)]
pub struct M3U8Runtime {
    pub install_folder: PathBuf,
    /// 测试/设置覆盖：`Some("")` 表示明确视为未安装。
    pub path_override: Option<String>,
}

impl Default for M3U8Runtime {
    fn default() -> Self {
        Self {
            install_folder: default_install_folder(),
            path_override: None,
        }
    }
}

impl M3U8Runtime {
    pub fn new(install_folder: impl Into<PathBuf>) -> Self {
        Self {
            install_folder: install_folder.into(),
            path_override: None,
        }
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path_override = Some(path.into());
        self
    }

    /// 对应 `M3U8Runtime.path()`：Android 查 `libnm3u8dlre.so`，其余先查安装目录再查 PATH。
    pub fn path(&self) -> String {
        if let Some(value) = &self.path_override {
            return value.clone();
        }
        if cfg!(target_os = "android") {
            let binary = self.install_folder.join("libnm3u8dlre.so");
            return if binary.exists() {
                binary.to_string_lossy().into_owned()
            } else {
                String::new()
            };
        }
        find_executable(&self.install_folder, M3U8_BINARY_NAME)
    }

    pub fn installed_paths(&self) -> Vec<PathBuf> {
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        vec![self
            .install_folder
            .join(format!("{M3U8_BINARY_NAME}{suffix}"))]
    }

    /// 对应 `M3U8Runtime.install()` 的平台目标与资产后缀选择。
    pub fn asset_target(&self) -> Result<String, TaskError> {
        let platform = if cfg!(windows) {
            "win"
        } else if cfg!(target_os = "macos") {
            "osx"
        } else if cfg!(target_os = "linux") {
            "linux"
        } else {
            return Err(
                TaskError::new("当前平台暂不支持一键安装 N_m3u8DL-RE: {platform}")
                    .with_param("platform", std::env::consts::OS),
            );
        };
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        Ok(format!("{platform}-{arch}"))
    }

    pub fn archive_extension(&self) -> &'static str {
        if cfg!(windows) {
            ".zip"
        } else {
            ".tar.gz"
        }
    }

    /// 从 release 资产文件名里挑出与当前目标匹配且后缀正确的安装包。
    pub fn select_asset<'a>(&self, asset_names: &'a [String]) -> Result<&'a str, TaskError> {
        let target = self.asset_target()?;
        let extension = self.archive_extension();
        if let Some(name) = asset_names
            .iter()
            .find(|name| name.contains(&target) && name.ends_with(extension))
        {
            return Ok(name.as_str());
        }
        Err(TaskError::new("未找到适配 {target} 的 N_m3u8DL-RE 安装包")
            .with_param("target", target))
    }

    /// 对应 `M3U8Runtime.fetchLatestVersion()`。
    pub fn fetch_latest_version(&self) -> Result<String, TaskError> {
        Ok(fetch_latest_release(M3U8_REPO, Some(M3U8_MIRROR_REPO))?.version)
    }

    /// 对应 `M3U8Runtime.install()`：下载 release 压缩包并解压到安装目录。
    pub fn install(
        &self,
        _version: &str,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<(), TaskError> {
        let release = fetch_latest_release(M3U8_REPO, Some(M3U8_MIRROR_REPO))?;
        let names: Vec<String> = release
            .assets
            .iter()
            .map(|asset| asset.name.clone())
            .collect();
        let asset_name = self.select_asset(&names)?.to_string();
        std::fs::create_dir_all(&self.install_folder)
            .map_err(|error| TaskError::new(error.to_string()))?;
        let archive = self.install_folder.join(&asset_name);
        fetch_release_asset(
            M3U8_REPO,
            Some(M3U8_MIRROR_REPO),
            &release.version,
            &asset_name,
            &archive,
            on_progress,
        )?;
        install_archive(&archive, &self.install_folder)
    }
}

/// 对应 `app/sources.py::ReleaseAsset`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub size: u64,
    pub download_count: u64,
    pub download_url: String,
}

/// 对应 `app/sources.py::Release`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub published_at: String,
    pub body: String,
    pub page_url: String,
    pub prerelease: bool,
    pub assets: Vec<ReleaseAsset>,
}

impl Release {
    pub fn from_response(data: &serde_json::Value) -> Self {
        let version = ["tag_name", "name"]
            .iter()
            .filter_map(|key| data.get(*key).and_then(|v| v.as_str()))
            .map(|value| value.trim().to_string())
            .find(|value| !value.is_empty())
            .unwrap_or_default();
        let assets = data
            .get("assets")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .map(|item| ReleaseAsset {
                        name: item
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        size: item.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                        download_count: item
                            .get("download_count")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        download_url: item
                            .get("browser_download_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            version: if version.is_empty() {
                "Unknown".to_string()
            } else {
                version
            },
            published_at: data
                .get("published_at")
                .and_then(|v| v.as_str())
                .or_else(|| data.get("created_at").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string(),
            body: data
                .get("body")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            page_url: data
                .get("html_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            prerelease: data
                .get("prerelease")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            assets,
        }
    }
}

/// 对应 `app/update.py::parseVersion`。
pub fn parse_version(value: &str) -> Vec<i64> {
    let trimmed = value.trim_start_matches(['v', 'V']);
    let mut segments = Vec::new();
    let mut acc: i64 = 0;
    let mut has_digit = false;
    for ch in trimmed.chars() {
        if let Some(digit) = ch.to_digit(10) {
            acc = acc * 10 + digit as i64;
            has_digit = true;
        } else if ch == '.' && has_digit {
            segments.push(acc);
            acc = 0;
            has_digit = false;
        } else {
            break;
        }
    }
    if has_digit {
        segments.push(acc);
    }
    while segments.last() == Some(&0) {
        segments.pop();
    }
    segments
}

fn release_sources(repo: &str, mirror: Option<&str>) -> Vec<(String, String)> {
    let mut sources = vec![(
        format!("https://api.github.com/repos/{repo}/releases/latest"),
        "github".to_string(),
    )];
    if let Some(mirror) = mirror {
        sources.push((
            format!("https://api.gitcode.com/api/v5/repos/{mirror}/releases/latest"),
            "gitcode".to_string(),
        ));
    }
    sources
}

fn fetch_latest_release(repo: &str, mirror: Option<&str>) -> Result<Release, TaskError> {
    let mut handles = Vec::new();
    for (url, source) in release_sources(repo, mirror) {
        handles.push(std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .ok()?;
            let mut request = client.get(&url);
            if source == "github" {
                request = request.header("accept", "application/vnd.github+json");
            }
            let response = request.send().ok()?;
            if !response.status().is_success() {
                return None;
            }
            let data: serde_json::Value = response.json().ok()?;
            Some(Release::from_response(&data))
        }));
    }
    let mut chosen: Option<Release> = None;
    for handle in handles {
        let Ok(Some(release)) = handle.join() else {
            continue;
        };
        match &chosen {
            Some(current) if parse_version(&release.version) <= parse_version(&current.version) => {
            }
            _ => chosen = Some(release),
        }
    }
    chosen.ok_or_else(|| TaskError::new("无法获取 {name} 的最新 release").with_param("name", repo))
}

fn build_download_url(
    repo: &str,
    mirror: Option<&str>,
    tag: &str,
    asset: &str,
    source: &str,
) -> Option<String> {
    if source == "github" {
        return Some(format!(
            "https://github.com/{repo}/releases/download/{tag}/{asset}"
        ));
    }
    mirror.map(|name| format!("https://gitcode.com/{name}/releases/download/{tag}/{asset}"))
}

fn fetch_release_asset(
    repo: &str,
    mirror: Option<&str>,
    tag: &str,
    asset: &str,
    output_path: &Path,
    on_progress: &mut dyn FnMut(f64),
) -> Result<String, TaskError> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|error| TaskError::new(error.to_string()))?;
    let mut candidates = Vec::new();
    for source in ["github", "gitcode"] {
        if let Some(url) = build_download_url(repo, mirror, tag, asset, source) {
            candidates.push(url);
        }
    }
    let mut chosen: Option<String> = None;
    for candidate in &candidates {
        let probe = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .ok()
            .and_then(|probe_client| {
                probe_client
                    .get(candidate)
                    .header("Range", "bytes=0-0")
                    .send()
                    .ok()
            });
        if let Some(response) = probe {
            if response.status().is_success() {
                chosen = Some(candidate.clone());
                break;
            }
        }
    }
    let url = chosen.ok_or_else(|| {
        TaskError::new("无法下载 {name}/{tag}/{asset}")
            .with_param("name", repo)
            .with_param("tag", tag)
            .with_param("asset", asset)
    })?;
    let mut response = client
        .get(&url)
        .send()
        .map_err(|error| TaskError::new(error.to_string()))?;
    if !response.status().is_success() {
        return Err(TaskError::new(response.status().to_string()));
    }
    let total = response.content_length().unwrap_or(0);
    if let Some(parent) = output_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut file = File::create(output_path).map_err(|error| TaskError::new(error.to_string()))?;
    let mut downloaded: u64 = 0;
    let mut buffer = [0u8; 65536];
    loop {
        let read = response
            .read(&mut buffer)
            .map_err(|error| TaskError::new(error.to_string()))?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|error| TaskError::new(error.to_string()))?;
        downloaded += read as u64;
        if total > 0 {
            on_progress((downloaded as f64 / total as f64).clamp(0.0, 1.0));
        }
    }
    if total == 0 {
        on_progress(1.0);
    }
    Ok(url)
}

fn safe_member_path(folder: &Path, name: &str) -> Result<Option<PathBuf>, TaskError> {
    let mut clean = PathBuf::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => {
                return Err(TaskError::new("压缩包包含不安全路径：{path}").with_param("path", name));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(folder.join(clean)))
}

fn install_stream(
    source: &mut dyn Read,
    target: &Path,
    mode: Option<u32>,
) -> Result<(), TaskError> {
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file_name = target
        .file_name()
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default();
    let download_path = target.with_file_name(format!("{file_name}.download"));
    let result = (|| -> Result<(), TaskError> {
        let mut file =
            File::create(&download_path).map_err(|error| TaskError::new(error.to_string()))?;
        std::io::copy(source, &mut file).map_err(|error| TaskError::new(error.to_string()))?;
        drop(file);
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &download_path,
                std::fs::Permissions::from_mode(mode & 0o777),
            );
        }
        #[cfg(not(unix))]
        let _ = mode;
        if target.exists() {
            let stamp = uuid::Uuid::new_v4().simple().to_string();
            let backup = target.with_file_name(format!("{file_name}.{}.old", &stamp[..8]));
            if std::fs::rename(target, &backup).is_ok() {
                let _ = std::fs::remove_file(&backup);
            } else {
                let _ = std::fs::remove_file(target);
            }
        }
        std::fs::rename(&download_path, target).map_err(|error| TaskError::new(error.to_string()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&download_path);
    }
    result
}

/// 对应 `app/install.py::installArchive`（zip 与 tar.gz，防路径穿越）。
pub fn install_archive(archive: &Path, folder: &Path) -> Result<(), TaskError> {
    let result = (|| -> Result<(), TaskError> {
        std::fs::create_dir_all(folder).map_err(|error| TaskError::new(error.to_string()))?;
        let name = archive
            .file_name()
            .map(|v| v.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if name.ends_with(".zip") || name.ends_with(".whl") {
            let file = File::open(archive).map_err(|error| TaskError::new(error.to_string()))?;
            let mut zip =
                zip::ZipArchive::new(file).map_err(|error| TaskError::new(error.to_string()))?;
            for index in 0..zip.len() {
                let mut entry = zip
                    .by_index(index)
                    .map_err(|error| TaskError::new(error.to_string()))?;
                if entry.is_dir() {
                    continue;
                }
                let member_name = entry.name().to_string();
                let mode = entry.unix_mode();
                let Some(target) = safe_member_path(folder, &member_name)? else {
                    continue;
                };
                install_stream(&mut entry, &target, mode)?;
            }
        } else if name.ends_with(".tar.gz") {
            let file = File::open(archive).map_err(|error| TaskError::new(error.to_string()))?;
            let decoder = flate2::read::GzDecoder::new(file);
            let mut tar = tar::Archive::new(decoder);
            let entries = tar
                .entries()
                .map_err(|error| TaskError::new(error.to_string()))?;
            for item in entries {
                let mut entry = item.map_err(|error| TaskError::new(error.to_string()))?;
                if !entry.header().entry_type().is_file() {
                    continue;
                }
                let member_name = entry
                    .path()
                    .map_err(|error| TaskError::new(error.to_string()))?
                    .to_string_lossy()
                    .into_owned();
                let Some(target) = safe_member_path(folder, &member_name)? else {
                    continue;
                };
                let mode = entry.header().mode().ok();
                install_stream(&mut entry, &target, mode)?;
            }
        } else {
            return Err(
                TaskError::new("不支持的压缩格式：{name}").with_param("name", archive.display())
            );
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(archive);
    result
}

fn find_executable(install_folder: &Path, name: &str) -> String {
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let candidate = install_folder.join(&exe_name);
    if candidate.is_file() {
        return candidate.to_string_lossy().into_owned();
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for folder in std::env::split_paths(&paths) {
            let candidate = folder.join(&exe_name);
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_normalization_match_upstream() {
        let config = M3U8Config::default();
        assert_eq!(config.output_format, "mp4");
        assert_eq!(config.subtitle_format, "SRT");
        assert_eq!(config.default_audio_selection, "all");
        assert_eq!(config.thread_count, 8);
        assert_eq!(config.retry_count, 3);
        assert_eq!(config.request_timeout, 100);
        assert_eq!(config.decryption_engine, "FFmpeg");
        assert_eq!(config.decryption_engine_flag(), "FFMPEG");
        assert!(config.should_concurrent_download);
        assert!(config.should_check_segments_count);
        assert!(!config.should_append_url_params);
        assert!(!config.should_use_mp4_real_time_decryption);

        let fixed = M3U8Config {
            output_format: "webm".to_string(),
            subtitle_format: "ASS".to_string(),
            default_audio_selection: "none".to_string(),
            decryption_engine: "Widevine".to_string(),
            thread_count: 0,
            retry_count: 99,
            request_timeout: 1,
            live_wait_time: -5,
            live_take_count: 5000,
            ..Default::default()
        }
        .normalized();
        assert_eq!(fixed.output_format, "mp4");
        assert_eq!(fixed.subtitle_format, "SRT");
        assert_eq!(fixed.default_audio_selection, "all");
        assert_eq!(fixed.decryption_engine, "FFmpeg");
        assert_eq!(fixed.thread_count, 1);
        assert_eq!(fixed.retry_count, 20);
        assert_eq!(fixed.request_timeout, 5);
        assert_eq!(fixed.live_wait_time, 0);
        assert_eq!(fixed.live_take_count, 1000);

        let engine = M3U8Config {
            decryption_engine: "Shaka Packager".to_string(),
            ..Default::default()
        }
        .normalized();
        assert_eq!(engine.decryption_engine_flag(), "SHAKA_PACKAGER");
    }

    #[test]
    fn runtime_path_override_and_asset_selection() {
        let runtime = M3U8Runtime::new("/tmp/no-such-m3u8").with_path("/opt/N_m3u8DL-RE");
        assert_eq!(runtime.path(), "/opt/N_m3u8DL-RE");
        assert!(runtime.installed_paths()[0].starts_with("/tmp/no-such-m3u8"));
        let target = runtime.asset_target().unwrap();
        let extension = runtime.archive_extension();
        let names = vec![
            "other-os-x64.tar.gz".to_string(),
            format!("N_m3u8DL-RE_{target}_v0.6.0{extension}"),
            format!("N_m3u8DL-RE_{target}_debug.zip"),
        ];
        assert_eq!(
            runtime.select_asset(&names).unwrap(),
            format!("N_m3u8DL-RE_{target}_v0.6.0{extension}")
        );
        let error = runtime.select_asset(&["nope".to_string()]).unwrap_err();
        assert!(error.to_string().contains(&target));
    }

    #[test]
    fn parse_version_and_release_response_match_upstream() {
        assert_eq!(parse_version("v0.6.0"), vec![0, 6]);
        assert_eq!(parse_version("V1.2.3-rc1"), vec![1, 2, 3]);
        assert_eq!(parse_version("1.0.0.0"), vec![1]);
        assert!(parse_version("1.2") > parse_version("1.1.9"));
        let data = serde_json::json!({
            "tag_name": " v0.6.0 ",
            "published_at": "2026-01-02T00:00:00Z",
            "body": "notes",
            "html_url": "https://example/release",
            "prerelease": true,
            "assets": [{
                "name": "N_m3u8DL-RE_linux-x64.tar.gz",
                "size": 123,
                "download_count": 7,
                "browser_download_url": "https://example/a.tar.gz"
            }]
        });
        let release = Release::from_response(&data);
        assert_eq!(release.version, "v0.6.0");
        assert_eq!(release.published_at, "2026-01-02T00:00:00Z");
        assert_eq!(release.assets[0].name, "N_m3u8DL-RE_linux-x64.tar.gz");
        assert_eq!(release.assets[0].size, 123);
        assert_eq!(release.assets[0].download_count, 7);
        assert!(release.prerelease);
        let empty = Release::from_response(&serde_json::json!({"name": "x"}));
        assert_eq!(empty.version, "x");
        assert_eq!(
            Release::from_response(&serde_json::json!({})).version,
            "Unknown"
        );
    }

    #[test]
    fn archive_member_paths_reject_traversal() {
        assert!(safe_member_path(Path::new("/safe"), "../evil").is_err());
        assert!(safe_member_path(Path::new("/safe"), "/etc/passwd").is_err());
        assert_eq!(safe_member_path(Path::new("/safe"), "./").unwrap(), None);
        assert_eq!(
            safe_member_path(Path::new("/safe"), "bin/tool").unwrap(),
            Some(PathBuf::from("/safe/bin/tool"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_archive_extracts_tar_gz_and_sets_mode() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("tool.tar.gz");
        let data = b"binary-content";
        {
            let file = File::create(&archive).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "sub/N_m3u8DL-RE", &mut &data[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let folder = dir.path().join("install");
        install_archive(&archive, &folder).unwrap();
        assert!(!archive.exists());
        let installed = folder.join("sub/N_m3u8DL-RE");
        assert_eq!(std::fs::read(&installed).unwrap(), data);
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(
            std::fs::metadata(&installed).unwrap().permissions().mode() & 0o111,
            0
        );
    }
}
