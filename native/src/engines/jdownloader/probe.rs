//! 逐行移植自 JDownloader 2 `src/jd/plugins/hoster/DirectHTTP.java#requestFileInformation`
//! （约 1185-1320 行）中不依赖网络的探测结果落盘逻辑：
//! 最终文件名解析（FIXNAME / Content-Disposition / URL 提取 / php 与 IP 过滤 /
//! `urlDecodeFinalFileName` / 扩展名纠正）、响应头 HashInfo 强弱替换、
//! `Content-Encoding` 与 `X-Mod-H264-Streaming` 对 verifiedFileSize 的影响、
//! `Accept-Ranges: none` 禁用断点、HTML 嵌入链接唯一候选选择与重试判定。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use super::contract::{link_status, DownloadLink, HostPlugin, PluginException, PropertyValue};
use super::direct_http::{DirectHttp, FIXNAME, FORCE_NOVERIFIEDFILESIZE, NORESUME};
use super::hash::HashInfo;
use super::plugin::{
    best_encoding_url_decode, correct_or_apply_filename_extension, extract_file_name_from_url,
};

/// 对应 `IP.IP_PATTERN`，Java `String.matches` 语义为整串匹配。
pub const IP_PATTERN: &str = r"\b(?:(?:25[0-5]|2[0-4][0-9]|[01]?[0-9][0-9]?)\.){3}(?:25[0-5]|2[0-4][0-9]|[01]?[0-9][0-9]?)\b";

/// `Files.getExtension(fileName)` 的本地等价实现：取最后一个 `.` 之后的部分；
/// 没有 `.` 时返回 `None`（与 `StringUtils.equalsIgnoreCase("php", null)` 为 false 一致）。
fn java_files_extension(file_name: &str) -> Option<&str> {
    let index = file_name.rfind('.')?;
    Some(&file_name[index + 1..])
}

fn is_ip_address(value: &str) -> bool {
    regex::Regex::new(&format!("^(?:{IP_PATTERN})$"))
        .map(|regex| regex.is_match(value))
        .unwrap_or(false)
}

/// `requestFileInformation` 中 `application/pls` + `.mp3` 响应的分支动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlsProbeAction {
    /// 对应 `setDownloadURL(mp3URL, null)` 后递归重试。
    FollowMp3(String),
    /// 对应 `hasCustomDownloadURL()` 时抛 `ERROR_FILE_NOT_FOUND`。
    FileNotFound,
    /// 不是 PLS+mp3 场景或页面未匹配到 mp3 URL，继续原流程。
    Continue,
}

/// 对应 `requestFileInformation` 捕获 `IOException` 的异常类型分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeIoErrorKind {
    Connect,
    UnknownHost,
    Other,
}

/// HTML 页面嵌入链接选择分支的返回值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmbeddedLinkResult {
    /// 找到一个候选，对应 `setDownloadURL(embeddedLink, downloadLink)` 后递归重试。
    Found(String),
    /// 没有候选但存在 `POSSIBLE_GETPARAM`，对应写入 `POSSIBLE_URLPARAM=Property.NULL`、
    /// URL 追加参数后递归重试。
    RetryWithUrlParams(String),
    /// 对应抛出 `LinkStatus.ERROR_FILE_NOT_FOUND`。
    FileNotFound,
}

impl DirectHttp {
    /// 对应 `HTTPDownloader.getHashInfoFromHeaders` 结果与 `downloadLink.getHashInfo()` 的合并：
    /// 仅当已有为空，或已有非 forced 且连接头 HashInfo 更强时替换。
    pub fn select_response_hash_info(
        connection_hash_info: Option<HashInfo>,
        known_hash_info: Option<&HashInfo>,
    ) -> Option<HashInfo> {
        let connection_hash_info = connection_hash_info?;
        match known_hash_info {
            None => Some(connection_hash_info),
            Some(known) => {
                if !known.is_forced() && connection_hash_info.is_stronger_than(Some(known)) {
                    Some(connection_hash_info)
                } else {
                    None
                }
            }
        }
    }

    /// 对应 `requestFileInformation` 中 `length >= 0` 分支的元数据落盘：
    /// downloadSize、响应头 HashInfo 选择、verifiedFileSize（受 `Content-Encoding`
    /// 与 `X-Mod-H264-Streaming` 头约束）。返回实际写入 link 的新 HashInfo（若发生替换）。
    pub fn apply_probe_metadata(
        &self,
        link: &mut DownloadLink,
        complete_length: i64,
        connection_hash_info: Option<HashInfo>,
        content_encoding: Option<&str>,
        has_x_mod_h264_streaming_header: bool,
    ) -> Option<HashInfo> {
        if complete_length >= 0 {
            link.set_download_size(complete_length);
            let known_hash_info = link.get_hash_info();
            let selected =
                Self::select_response_hash_info(connection_hash_info, known_hash_info.as_ref());
            if let Some(hash_info) = &selected {
                link.set_hash_info(Some(hash_info.clone()));
            }
            let encoding_is_identity = content_encoding
                .map(|encoding| encoding.eq_ignore_ascii_case("none"))
                .unwrap_or(true);
            if !has_x_mod_h264_streaming_header && encoding_is_identity {
                if link.get_boolean_property(FORCE_NOVERIFIEDFILESIZE, false) {
                    link.set_verified_file_size(-1);
                } else {
                    link.set_verified_file_size(complete_length);
                }
            }
            selected
        } else {
            link.set_download_size(-1);
            link.set_verified_file_size(-1);
            None
        }
    }

    /// 对应 `requestFileInformation` 的最终文件名分支（约 1174-1225 行）。
    /// `disposition_header_present` 对应 `parseDispositionHeader(urlConnection) != null`；
    /// `disposition_filename` 是该对象的 `getFilename()`；`connection_extension` 对应
    /// `getExtensionFromConnection(urlConnection)`。返回更新后的最终文件名。
    pub fn apply_probe_file_name(
        &self,
        link: &mut DownloadLink,
        request_url: &str,
        disposition_header_present: bool,
        disposition_filename: Option<&str>,
        connection_extension: Option<&str>,
    ) -> Option<String> {
        if let Some(final_file_name) = link.get_final_file_name() {
            if !disposition_header_present {
                let old_final_file_name = final_file_name.to_string();
                let new_final_file_name = correct_or_apply_filename_extension(
                    Some(&old_final_file_name),
                    None,
                    connection_extension,
                )
                .unwrap_or_else(|| old_final_file_name.clone());
                if old_final_file_name != new_final_file_name {
                    link.set_final_file_name(new_final_file_name.clone());
                    return Some(new_final_file_name);
                }
                return Some(old_final_file_name);
            }
            return Some(final_file_name.to_string());
        }
        let mut allow_file_extension_correction = true;
        let mut file_name = link
            .get_string_property(FIXNAME, None)
            .filter(|name| !name.is_empty());
        if file_name.is_none() {
            if disposition_header_present {
                // trust given filename extension via Content-Disposition header
                allow_file_extension_correction = false;
                file_name = disposition_filename
                    .filter(|name| !name.is_empty())
                    .map(ToString::to_string);
            }
            if file_name.is_none() {
                file_name =
                    extract_file_name_from_url(Some(request_url)).filter(|name| !name.is_empty());
                if let Some(extracted) = file_name.clone() {
                    if java_files_extension(&extracted)
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("php"))
                        || is_ip_address(&extracted)
                    {
                        file_name = None;
                    }
                }
            }
            if let Some(name) = file_name.clone() {
                if link.get_boolean_property("urlDecodeFinalFileName", true) {
                    file_name = Some(best_encoding_url_decode(&name));
                }
            }
        }
        if file_name.as_deref().is_none_or(str::is_empty) {
            file_name = Some(link.name.clone());
        }
        let mut file_name = file_name?;
        if allow_file_extension_correction {
            file_name =
                correct_or_apply_filename_extension(Some(&file_name), None, connection_extension)
                    .unwrap_or(file_name);
        }
        link.set_final_file_name(file_name.clone());
        link.set_property(FIXNAME, PropertyValue::Str(file_name.clone()));
        Some(file_name)
    }

    /// 对应 `requestFileInformation` 末尾的响应头写入：
    /// `lastRefURL`、`allowOrigin`、`Accept-Ranges: none` → `NORESUME=true`。
    pub fn apply_probe_response_headers(
        &self,
        link: &mut DownloadLink,
        last_referer: Option<&str>,
        access_control_allow_origin: Option<&str>,
        accept_ranges: Option<&str>,
    ) {
        match last_referer {
            Some(referer) => {
                link.set_property("lastRefURL", PropertyValue::Str(referer.to_string()));
            }
            None => link.remove_property("lastRefURL"),
        }
        match access_control_allow_origin {
            Some(origin) => {
                link.set_property("allowOrigin", PropertyValue::Str(origin.to_string()));
            }
            None => link.remove_property("allowOrigin"),
        }
        if accept_ranges.is_some_and(|value| value.to_ascii_lowercase().contains("none")) {
            link.set_property(NORESUME, PropertyValue::Bool(true));
        }
    }

    /// 对应 `requestFileInformation` 中 HTML 页面嵌入链接的挑选与后续动作
    /// （约 1118-1165 行）：单候选直用；多候选先匹配原 URL，再按原 URL 扩展名
    /// 大小写不敏感 `endsWith` 选唯一候选；无候选时使用 `POSSIBLE_GETPARAM` 重试。
    pub fn select_embedded_link(
        original_url: &str,
        embedded_links: &[String],
        possible_url_params: Option<&str>,
    ) -> EmbeddedLinkResult {
        let mut embedded_link: Option<String> = None;
        if embedded_links.len() == 1 {
            embedded_link = embedded_links.first().cloned();
        } else {
            let extension = java_files_extension(original_url).unwrap_or("");
            if embedded_links.iter().any(|check| check == original_url) {
                embedded_link = Some(original_url.to_string());
            } else if !extension.is_empty() {
                for check in embedded_links {
                    if check
                        .to_ascii_lowercase()
                        .ends_with(&extension.to_ascii_lowercase())
                    {
                        if embedded_link.is_none() {
                            embedded_link = Some(check.clone());
                            break;
                        }
                    }
                }
            }
            if embedded_link.is_none() {
                if let Some(params) = possible_url_params {
                    return EmbeddedLinkResult::RetryWithUrlParams(format!(
                        "{original_url}{params}"
                    ));
                }
                return EmbeddedLinkResult::FileNotFound;
            }
        }
        match embedded_link {
            Some(link) => EmbeddedLinkResult::Found(link),
            None => EmbeddedLinkResult::FileNotFound,
        }
    }

    /// 对应 `requestFileInformation` 中 `catch (PluginException)`:
    /// 先保存 `finalFileName`，执行 `resetDownloadlink`，再恢复 `finalFileName`。
    pub fn reset_probe_link_preserving_final_name(&mut self, link: &mut DownloadLink) {
        let final_file_name = link.get_final_file_name().map(ToString::to_string);
        self.reset_download_link(link);
        if let Some(final_file_name) = final_file_name {
            link.set_final_file_name(final_file_name);
        }
    }

    /// 对应 `requestFileInformation` 中 `catch (IOException)`：
    /// 重置 link（保留最终文件名），非离线时累加 `IOEXCEPTIONS`；超过 2 次且为
    /// Connect/UnknownHost 时返回 `ERROR_FILE_NOT_FOUND`，否则设置计数并返回
    /// `ERROR_TEMPORARILY_UNAVAILABLE`（message 前缀 `Network problem: `，冷却 30 分钟）。
    /// 上游 `BlockedByException` 直接透传原始异常，本模型无该专用异常类型，归入 Other 分支。
    pub fn handle_probe_io_exception(
        &mut self,
        link: &mut DownloadLink,
        io_exceptions: i32,
        is_offline: bool,
        kind: ProbeIoErrorKind,
        message: Option<&str>,
    ) -> PluginException {
        self.reset_probe_link_preserving_final_name(link);
        if !is_offline {
            let next_io_exceptions = io_exceptions + 1;
            if next_io_exceptions > 2
                && matches!(
                    kind,
                    ProbeIoErrorKind::Connect | ProbeIoErrorKind::UnknownHost
                )
            {
                return PluginException::new(link_status::ERROR_FILE_NOT_FOUND);
            }
            link.set_property(
                "IOEXCEPTIONS",
                PropertyValue::Int(next_io_exceptions as i64),
            );
        }
        PluginException::with_message(
            link_status::ERROR_TEMPORARILY_UNAVAILABLE,
            format!("Network problem: {}", message.unwrap_or("null")),
        )
    }

    /// 对应 `requestFileInformation` 的 `application/pls` + `.mp3` 分支：
    /// 页面中匹配首个 `(https?://.*?\.mp3)`；自定义 URL 存在时抛文件不存在，
    /// 否则命中则更新 downloadURL 重试，未命中继续原流程。
    pub fn classify_pls_probe(
        content_type: Option<&str>,
        url_path: &str,
        page_content: &str,
        has_custom_download_url: bool,
    ) -> PlsProbeAction {
        let is_pls = content_type
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/pls"));
        let path_is_mp3 = url_path.to_ascii_lowercase().ends_with(".mp3");
        if !is_pls || !path_is_mp3 {
            return PlsProbeAction::Continue;
        }
        if has_custom_download_url {
            return PlsProbeAction::FileNotFound;
        }
        let regex = regex::Regex::new(r"(https?://.*?\.mp3)").expect("valid pls mp3 regex");
        match regex
            .find(page_content)
            .map(|found| found.as_str().to_string())
        {
            Some(mp3_url) => PlsProbeAction::FollowMp3(mp3_url),
            None => PlsProbeAction::Continue,
        }
    }

    /// 对应 `requestFileInformation` 的 `responseCode` 主分支（401 WWW-Authenticate 前置
    /// 分支之外的 503/504、200/206、其他、以及空 responseCode）：
    /// 返回 `Err(PluginException)` 表示应抛出；`Ok(())` 表示继续处理响应体元数据。
    pub fn classify_probe_response_code(
        status: Option<u16>,
        verify_downloadable_content: Option<bool>,
    ) -> Result<(), super::contract::PluginException> {
        use super::contract::{link_status, PluginException};
        let Some(status) = status else {
            return Err(PluginException::new(link_status::ERROR_FILE_NOT_FOUND));
        };
        match status {
            503 | 504 => Err(PluginException::with_message(
                link_status::ERROR_TEMPORARILY_UNAVAILABLE,
                format!("HTTP {status}"),
            )),
            200 | 206 => {
                if verify_downloadable_content == Some(false) {
                    Err(PluginException::with_message(
                        link_status::ERROR_FILE_NOT_FOUND,
                        format!("HTTP {status}"),
                    ))
                } else {
                    Ok(())
                }
            }
            _ => Err(PluginException::with_message(
                link_status::ERROR_FILE_NOT_FOUND,
                format!("HTTP {status}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::hash::HashType;

    fn link(name: &str, url: &str) -> DownloadLink {
        DownloadLink::new(name, url, "example.com")
    }

    #[test]
    fn response_hash_replacement_follows_forced_and_strength_rules() {
        let sha256 = HashInfo::new(&"a".repeat(64), HashType::Sha256, true, false).unwrap();
        let md5 = HashInfo::new(&"b".repeat(32), HashType::Md5, true, false).unwrap();
        let sha512 = HashInfo::new(&"c".repeat(128), HashType::Sha512, true, false).unwrap();
        assert_eq!(
            DirectHttp::select_response_hash_info(Some(sha256.clone()), None),
            Some(sha256.clone())
        );
        assert_eq!(
            DirectHttp::select_response_hash_info(Some(sha256.clone()), Some(&md5)),
            Some(sha256.clone())
        );
        assert_eq!(
            DirectHttp::select_response_hash_info(Some(sha256.clone()), Some(&sha512)),
            None
        );
        let forced_md5 = HashInfo::new(&"b".repeat(32), HashType::Md5, true, true).unwrap();
        assert_eq!(
            DirectHttp::select_response_hash_info(Some(sha512), Some(&forced_md5)),
            None
        );
        assert_eq!(
            DirectHttp::select_response_hash_info(None, Some(&md5)),
            None
        );

        let plugin = DirectHttp::default();
        let mut dl = link("a.bin", "https://example.com/a.bin");
        dl.set_hash_info(Some(md5.clone()));
        let selected =
            plugin.apply_probe_metadata(&mut dl, 1024, Some(sha256.clone()), None, false);
        assert_eq!(selected, Some(sha256));
        assert_eq!(
            dl.get_hash_info(),
            Some(HashInfo::new(&"a".repeat(64), HashType::Sha256, true, false).unwrap())
        );
        assert_eq!(dl.get_download_size(), 1024);
        assert_eq!(dl.get_verified_file_size(), 1024);
    }

    #[test]
    fn probe_metadata_handles_encoding_xmod_force_and_unknown_length() {
        let plugin = DirectHttp::default();
        let mut dl = link("a.bin", "https://example.com/a.bin");
        dl.set_property(FORCE_NOVERIFIEDFILESIZE, PropertyValue::Bool(true));
        plugin.apply_probe_metadata(&mut dl, 2048, None, Some("none"), false);
        assert_eq!(dl.get_download_size(), 2048);
        assert_eq!(dl.get_verified_file_size(), -1);

        dl.remove_property(FORCE_NOVERIFIEDFILESIZE);
        dl.set_verified_file_size(10);
        plugin.apply_probe_metadata(&mut dl, 2048, None, Some("gzip"), false);
        assert_eq!(dl.get_verified_file_size(), 10);
        plugin.apply_probe_metadata(&mut dl, 2048, None, Some("NONE"), false);
        assert_eq!(dl.get_verified_file_size(), 2048);
        dl.set_verified_file_size(10);
        plugin.apply_probe_metadata(&mut dl, 2048, None, None, true);
        assert_eq!(dl.get_verified_file_size(), 10);

        plugin.apply_probe_metadata(&mut dl, -1, None, Some("gzip"), false);
        // downloadMax 归 -1，current 仍为 0：getDownloadSize 为 max(0,-1)=0，known 为 -1。
        assert_eq!(dl.get_download_size(), 0);
        assert_eq!(dl.get_known_download_size(), -1);
        assert_eq!(dl.get_verified_file_size(), -1);
        assert_eq!(
            plugin.apply_probe_metadata(&mut dl, -1, None, None, false),
            None
        );
    }

    #[test]
    fn probe_file_name_correction_disposition_php_ip_and_url_decode() {
        let plugin = DirectHttp::default();
        // URL 提取 + 扩展名纠正（connection 给 .mp4）。
        let mut dl = link("fallback", "https://example.com/clip");
        assert_eq!(
            plugin
                .apply_probe_file_name(
                    &mut dl,
                    "https://example.com/clip",
                    false,
                    None,
                    Some(".mp4")
                )
                .as_deref(),
            Some("clip.mp4")
        );
        assert_eq!(dl.get_final_file_name(), Some("clip.mp4"));
        assert_eq!(
            dl.get_string_property(FIXNAME, None).as_deref(),
            Some("clip.mp4")
        );

        // 已有 finalFileName：无 disposition 时纠正扩展名；有 disposition 时保持。
        assert_eq!(
            plugin
                .apply_probe_file_name(&mut dl, "https://example.com/x", false, None, Some(".mkv"))
                .as_deref(),
            Some("clip.mkv")
        );
        assert_eq!(
            plugin
                .apply_probe_file_name(
                    &mut dl,
                    "https://example.com/x",
                    true,
                    Some("other.mp4"),
                    Some(".mp4")
                )
                .as_deref(),
            Some("clip.mkv")
        );

        // Content-Disposition 文件名优先且禁用扩展名纠正。
        let mut dl = link("fallback", "https://example.com/video.mp4");
        let name = plugin
            .apply_probe_file_name(
                &mut dl,
                "https://example.com/video.mp4",
                true,
                Some("given.pdf"),
                Some(".mp4"),
            )
            .unwrap();
        assert_eq!(name, "given.pdf");
        assert_eq!(
            dl.get_string_property(FIXNAME, None).as_deref(),
            Some("given.pdf")
        );

        // php 与 IPv4 文件名视作无文件名，回退 link.name，并经 connection 扩展名纠正。
        let mut dl = link("fallback", "https://example.com/download.php?x=1");
        let name = plugin
            .apply_probe_file_name(
                &mut dl,
                "https://example.com/download.php?x=1",
                false,
                None,
                Some(".mp4"),
            )
            .unwrap();
        assert_eq!(name, "fallback.mp4");
        let mut dl = link("fallback.bin", "https://example.com/1.2.3.4");
        let name = plugin
            .apply_probe_file_name(&mut dl, "https://example.com/1.2.3.4", false, None, None)
            .unwrap();
        assert_eq!(name, "fallback.bin");

        // 二次编码的 URL：默认 urlDecodeFinalFileName 再解码一次；关闭时保留。
        let mut dl = link("x", "https://example.com/x");
        let name = plugin
            .apply_probe_file_name(
                &mut dl,
                "https://example.com/%25E4%25B8%25AD%25E6%2596%2587.txt",
                false,
                None,
                None,
            )
            .unwrap();
        assert_eq!(name, "中文.txt");
        let mut dl = link("x", "https://example.com/x");
        dl.set_property("urlDecodeFinalFileName", PropertyValue::Bool(false));
        let name = plugin
            .apply_probe_file_name(
                &mut dl,
                "https://example.com/%25E4%25B8%25AD%25E6%2596%2587.txt",
                false,
                None,
                None,
            )
            .unwrap();
        assert_eq!(name, "%E4%B8%AD%E6%96%87.txt");

        // FIXNAME 已存在时直接复用，不重新从 URL 提取。
        let mut dl = link("fallback", "https://example.com/x");
        dl.set_property(FIXNAME, PropertyValue::Str("cached.mp4".to_string()));
        let name = plugin
            .apply_probe_file_name(&mut dl, "https://example.com/other", false, None, None)
            .unwrap();
        assert_eq!(name, "cached.mp4");
    }

    #[test]
    fn embedded_link_choice_and_probe_response_codes() {
        let single = vec!["https://cdn.example/file.bin".to_string()];
        assert_eq!(
            DirectHttp::select_embedded_link("https://example.com/a", &single, None),
            EmbeddedLinkResult::Found("https://cdn.example/file.bin".to_string())
        );
        let multiple = vec![
            "https://cdn.example/b.txt".to_string(),
            "https://cdn.example/a.ZIP".to_string(),
        ];
        assert_eq!(
            DirectHttp::select_embedded_link("https://example.com/a.zip", &multiple, None),
            EmbeddedLinkResult::Found("https://cdn.example/a.ZIP".to_string())
        );
        let with_original = vec![
            "https://example.com/a.zip".to_string(),
            "https://cdn.example/a.zip".to_string(),
        ];
        assert_eq!(
            DirectHttp::select_embedded_link("https://example.com/a.zip", &with_original, None),
            EmbeddedLinkResult::Found("https://example.com/a.zip".to_string())
        );
        assert_eq!(
            DirectHttp::select_embedded_link(
                "https://example.com/a.pdf",
                &multiple,
                Some("?token=1")
            ),
            EmbeddedLinkResult::RetryWithUrlParams("https://example.com/a.pdf?token=1".to_string())
        );
        assert_eq!(
            DirectHttp::select_embedded_link("https://example.com/a.pdf", &multiple, None),
            EmbeddedLinkResult::FileNotFound
        );

        assert!(DirectHttp::classify_probe_response_code(Some(200), None).is_ok());
        assert!(DirectHttp::classify_probe_response_code(Some(206), Some(true)).is_ok());
        assert_eq!(
            DirectHttp::classify_probe_response_code(Some(200), Some(false))
                .unwrap_err()
                .link_status
                .status,
            crate::engines::jdownloader::contract::link_status::ERROR_FILE_NOT_FOUND
        );
        let unavailable = DirectHttp::classify_probe_response_code(Some(503), None).unwrap_err();
        assert_eq!(
            unavailable.link_status.status,
            crate::engines::jdownloader::contract::link_status::ERROR_TEMPORARILY_UNAVAILABLE
        );
        assert!(DirectHttp::classify_probe_response_code(Some(404), None).is_err());
        assert!(DirectHttp::classify_probe_response_code(None, None).is_err());
    }

    #[test]
    fn probe_response_headers_set_referer_origin_and_noresume() {
        let plugin = DirectHttp::default();
        let mut dl = link("a.bin", "https://example.com/a.bin");
        plugin.apply_probe_response_headers(
            &mut dl,
            Some("https://ref.example/"),
            Some("*"),
            Some("bytes"),
        );
        assert_eq!(
            dl.get_string_property("lastRefURL", None).as_deref(),
            Some("https://ref.example/")
        );
        assert_eq!(
            dl.get_string_property("allowOrigin", None).as_deref(),
            Some("*")
        );
        assert!(!dl.get_boolean_property(NORESUME, false));
        plugin.apply_probe_response_headers(&mut dl, None, None, Some("NONE"));
        assert!(dl.get_string_property("lastRefURL", None).is_none());
        assert!(dl.get_string_property("allowOrigin", None).is_none());
        assert!(dl.get_boolean_property(NORESUME, false));
    }

    #[test]
    fn probe_io_and_plugin_errors_reset_link_but_preserve_final_name() {
        let mut plugin = DirectHttp::default();
        let mut dl = link("a.bin", "https://example.com/a.bin");
        dl.set_final_file_name("kept.mp4");
        dl.set_property("streamMod", PropertyValue::Bool(true));
        dl.set_property(NORESUME, PropertyValue::Bool(true));
        dl.set_property("IOEXCEPTIONS", PropertyValue::Int(2));
        let error = plugin.handle_probe_io_exception(
            &mut dl,
            1,
            false,
            ProbeIoErrorKind::Other,
            Some("reset"),
        );
        assert_eq!(
            error.link_status.status,
            link_status::ERROR_TEMPORARILY_UNAVAILABLE
        );
        assert_eq!(
            error.link_status.error_message.as_deref(),
            Some("Network problem: reset")
        );
        assert_eq!(dl.get_final_file_name(), Some("kept.mp4"));
        assert_eq!(dl.get_integer_property("IOEXCEPTIONS", 0), 2);
        assert!(dl.get_property("streamMod").is_none());
        assert!(!dl.get_boolean_property(NORESUME, false));

        // 超过 2 次且 Connect：文件不存在，且不再写回 IOEXCEPTIONS。
        let mut dl = link("a.bin", "https://example.com/a.bin");
        dl.set_final_file_name("kept.bin");
        let error =
            plugin.handle_probe_io_exception(&mut dl, 2, false, ProbeIoErrorKind::Connect, None);
        assert_eq!(error.link_status.status, link_status::ERROR_FILE_NOT_FOUND);
        assert_eq!(dl.get_final_file_name(), Some("kept.bin"));
        assert_eq!(dl.get_integer_property("IOEXCEPTIONS", 0), 0);

        // 离线不计入 IOEXCEPTIONS；UnknownHost 第 3 次同样文件不存在。
        let mut dl = link("a.bin", "https://example.com/a.bin");
        let error = plugin.handle_probe_io_exception(
            &mut dl,
            5,
            true,
            ProbeIoErrorKind::UnknownHost,
            Some("offline"),
        );
        assert_eq!(
            error.link_status.status,
            link_status::ERROR_TEMPORARILY_UNAVAILABLE
        );
        assert_eq!(dl.get_integer_property("IOEXCEPTIONS", 0), 0);
        let error =
            plugin.handle_probe_io_exception(&mut dl, 2, true, ProbeIoErrorKind::UnknownHost, None);
        // 离线分支不检查 nextIOExceptions > 2。
        assert_eq!(
            error.link_status.status,
            link_status::ERROR_TEMPORARILY_UNAVAILABLE
        );
        let mut dl = link("a.bin", "https://example.com/a.bin");
        let error = plugin.handle_probe_io_exception(
            &mut dl,
            2,
            false,
            ProbeIoErrorKind::UnknownHost,
            None,
        );
        assert_eq!(error.link_status.status, link_status::ERROR_FILE_NOT_FOUND);

        // PluginException 重置同样保留 finalFileName。
        let mut dl = link("a.bin", "https://example.com/a.bin");
        dl.set_final_file_name("kept.mkv");
        dl.set_property("streamMod", PropertyValue::Bool(true));
        plugin.reset_probe_link_preserving_final_name(&mut dl);
        assert_eq!(dl.get_final_file_name(), Some("kept.mkv"));
        assert!(dl.get_property("streamMod").is_none());
    }

    #[test]
    fn pls_mp3_branch_matches_upstream() {
        let page =
            r#"<a href="https://cdn.example/one.mp3">x</a> https://cdn.example/two.mp3 tail"#;
        assert_eq!(
            DirectHttp::classify_pls_probe(
                Some("Application/PLS; charset=x"),
                "/stream.MP3",
                page,
                false
            ),
            PlsProbeAction::FollowMp3("https://cdn.example/one.mp3".to_string())
        );
        assert_eq!(
            DirectHttp::classify_pls_probe(
                Some("application/pls+xml"),
                "/stream.mp3?x=1",
                page,
                false
            ),
            PlsProbeAction::Continue
        );
        assert_eq!(
            DirectHttp::classify_pls_probe(Some("application/pls"), "/stream.mp3", page, true),
            PlsProbeAction::FileNotFound
        );
        assert_eq!(
            DirectHttp::classify_pls_probe(Some("application/pls"), "/a.mp3", "no links", false),
            PlsProbeAction::Continue
        );
        assert_eq!(
            DirectHttp::classify_pls_probe(Some("text/plain"), "/a.mp3", page, true),
            PlsProbeAction::Continue
        );
    }
}
