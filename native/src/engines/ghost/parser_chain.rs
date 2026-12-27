//! 上游 `app/services/feature_service.py::FeatureService._parse` 的统一解析器链。
//!
//! 上游在 `loadPacks` 里按 `features/<name>/manifest.toml` 的目录名排序并前置依赖：
//! `http → arxiv → ffmpeg(Merge, Video) → bili → bittorrent → ed2k → ftp → github →
//! huggingface → jack_yao → m3u8 → wrapped_link → yt_dlp → zip`，
//! 再把每个 pack 的 `parsers` 按 `priority` 稳定排序。本模块只登记已移植的解析器，
//! 已登记 bili 50（仅匹配，执行层待接）并保留未移植槽位（ed2k 45 / yt_dlp 70 / bittorrent 85）的注释，
//! 同优先级仍保持上游的注册先后（arxiv 早于 m3u8、bittorrent 早于 huggingface）。
//!
//! `_parse` 语义：
//! 1. `matched = [p for p in parsers if p.match(options)]`，为空报「不支持该链接」；
//! 2. 未 probe（`options.file is None`）只跑 `matched[0].parse(options)`；
//! 3. 已 probe 依次尝试 `matched[:-1]`，异常时记警告并回落，最后 `matched[-1].parse`。
//!
//! 与之配套的 `plan_parse` 同时覆盖两种情况：返回的候选列表按顺序尝试，
//! 前面的失败只记警告，最后一个失败才让任务失败（未 probe 时列表只有一个元素，
//! 它本身就是最后一个，异常直接上抛，与上游一致）。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use super::arxiv::ArxivParser;
use super::bili::BilibiliParser;
use super::bittorrent::{BitTorrentConfig, TorrentParser};
use super::ed2k::Ed2kParser;
use super::ffmpeg::VideoParser;
use super::ftp::FtpParser;
use super::github::{
    to_proxy_site, validate_proxy_site, GitHubParser, AUTO_SITE_KEY,
    CUSTOM_SITE_KEY as GITHUB_CUSTOM_SITE_KEY, GITHUB_PROXY_SITES,
};
use super::huggingface::{
    correct_mirror_site, HuggingFaceConfig, HuggingFaceParser,
    CUSTOM_SITE_KEY as HF_CUSTOM_SITE_KEY, MIRROR_SITES,
};
use super::m3u8_pack::match_options as match_m3u8_options;
use super::pack::HttpParser;
use super::task::TaskOptions;
use super::wrapped_link::WrappedLinkParser;
use super::yt_dlp_pack::YtDlpParser;
use super::zip::ZipParser;

pub const WRAPPED_LINK_PARSER_PRIORITY: i32 = 10;
pub const ED2K_PARSER_PRIORITY: i32 = 45;
pub const BILI_PARSER_PRIORITY: i32 = 50;
pub const MERGE_PARSER_PRIORITY: i32 = 60;
pub const YT_DLP_PARSER_PRIORITY: i32 = 70;
pub const GITHUB_PARSER_PRIORITY: i32 = 75;
pub const ARXIV_PARSER_PRIORITY: i32 = 80;
pub const BIT_TORRENT_PARSER_PRIORITY: i32 = 85;
pub const HUGGINGFACE_PARSER_PRIORITY: i32 = 85;
pub const FTP_PARSER_PRIORITY: i32 = 95;
pub const ZIP_PARSER_PRIORITY: i32 = 96;
pub const VIDEO_PARSER_PRIORITY: i32 = 97;
pub const HTTP_PARSER_PRIORITY: i32 = 100;

/// 已移植的 Ghost 解析器（对应上游各 `FeaturePack.parsers` 的类）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GhostParserId {
    /// `wrapped_link_pack::WrappedLinkParser`（10）。
    WrappedLink,
    /// `ed2k_pack::ED2kParser`（45）。
    Ed2k,
    /// `bili_pack::BilibiliParser`（50）。
    Bili,
    /// `ffmpeg_pack::MergeParser`（60），只匹配 `MergeTaskOptions`。
    Merge,
    /// `yt_dlp_pack::YouTubeParser`（70）。
    YtDlp,
    /// `github_pack::GitHubParser`（75）。
    GitHub,
    /// `arxiv_pack::ArxivParser`（80）。
    Arxiv,
    /// `m3u8_pack::M3U8Parser`（80）。
    M3U8,
    /// `bittorrent_pack::TorrentParser`（85，注册早于 huggingface）。
    Bittorrent,
    /// `huggingface_pack::HuggingFaceParser`（85）。
    HuggingFace,
    /// `ftp_pack::FtpParser`（95）。
    Ftp,
    /// `zip_pack::ZipParser`（96）。
    Zip,
    /// `ffmpeg_pack::VideoParser`（97）。
    Video,
    /// `http_pack::HttpParser`（100）。
    Http,
}

impl GhostParserId {
    /// 上游 pack 目录名（`pack.packId`），用于日志与文档。
    pub fn pack_id(self) -> &'static str {
        match self {
            Self::WrappedLink => "wrapped_link",
            Self::Ed2k => "ed2k",
            Self::Bili => "bili",
            Self::Merge | Self::Video => "ffmpeg",
            Self::YtDlp => "ytdlp",
            Self::GitHub => "github",
            Self::Arxiv => "arxiv",
            Self::M3U8 => "m3u8",
            Self::Bittorrent => "bt",
            Self::HuggingFace => "huggingface",
            Self::Ftp => "ftp",
            Self::Zip => "zip",
            Self::Http => "http",
        }
    }

    pub fn parser_id(self) -> &'static str {
        match self {
            Self::WrappedLink => "WrappedLinkParser",
            Self::Ed2k => "ED2kParser",
            Self::Bili => "BilibiliParser",
            Self::Merge => "MergeParser",
            Self::YtDlp => "YouTubeParser",
            Self::GitHub => "GitHubParser",
            Self::Arxiv => "ArxivParser",
            Self::M3U8 => "M3U8Parser",
            Self::Bittorrent => "TorrentParser",
            Self::HuggingFace => "HuggingFaceParser",
            Self::Ftp => "FtpParser",
            Self::Zip => "ZipParser",
            Self::Video => "VideoParser",
            Self::Http => "HttpParser",
        }
    }

    pub fn priority(self) -> i32 {
        match self {
            Self::WrappedLink => WRAPPED_LINK_PARSER_PRIORITY,
            Self::Ed2k => ED2K_PARSER_PRIORITY,
            Self::Bili => BILI_PARSER_PRIORITY,
            Self::Merge => MERGE_PARSER_PRIORITY,
            Self::YtDlp => YT_DLP_PARSER_PRIORITY,
            Self::GitHub => GITHUB_PARSER_PRIORITY,
            Self::Arxiv => ARXIV_PARSER_PRIORITY,
            Self::M3U8 => super::m3u8_pack::M3U8_PARSER_PRIORITY,
            Self::Bittorrent => BIT_TORRENT_PARSER_PRIORITY,
            Self::HuggingFace => HUGGINGFACE_PARSER_PRIORITY,
            Self::Ftp => FTP_PARSER_PRIORITY,
            Self::Zip => ZIP_PARSER_PRIORITY,
            Self::Video => VIDEO_PARSER_PRIORITY,
            Self::Http => HTTP_PARSER_PRIORITY,
        }
    }
}

/// 上游解析器注册顺序按 `priority` 稳定排序后的结果（全部 14 个槽位）。
pub const PARSER_CHAIN_ORDER: &[GhostParserId] = &[
    GhostParserId::WrappedLink,
    GhostParserId::Ed2k,
    GhostParserId::Bili,
    GhostParserId::Merge,
    GhostParserId::YtDlp,
    GhostParserId::GitHub,
    GhostParserId::Arxiv,
    GhostParserId::M3U8,
    GhostParserId::Bittorrent,
    GhostParserId::HuggingFace,
    GhostParserId::Ftp,
    GhostParserId::Zip,
    GhostParserId::Video,
    GhostParserId::Http,
];

/// 各 pack `config.py` 的开关与实例（对应上游 `githubConfig.enabled`、`arxivConfig.isEnabled` 等）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParserChainConfig {
    /// `githubConfig.enabled`，上游默认 false。
    pub github_enabled: bool,
    /// `arxivConfig.isEnabled`，上游默认 true。
    pub arxiv_enabled: bool,
    /// `githubConfig.selectedSite/customSite`。
    pub github: GitHubParser,
    /// `huggingfaceConfig`（上游 `HuggingFaceParser.match` 不检查 `isEnabled`，此处保持一致）。
    pub huggingface: HuggingFaceConfig,
    /// `bittorrentConfig`（`TorrentParser.match` 检查 `shouldParseOnlineTorrent`）。
    pub bittorrent: BitTorrentConfig,
}

impl Default for ParserChainConfig {
    fn default() -> Self {
        Self {
            github_enabled: false,
            arxiv_enabled: true,
            github: GitHubParser::new(),
            huggingface: HuggingFaceConfig::default(),
            bittorrent: BitTorrentConfig::default(),
        }
    }
}

impl ParserChainConfig {
    /// 归一化持久化配置：非法站点选择回落到默认（对齐上游设置页校验器）。
    pub fn normalized(&self) -> Self {
        let mut github = self.github.clone();
        if github.selected_site == GITHUB_CUSTOM_SITE_KEY {
            let custom = to_proxy_site(&github.custom_site);
            if validate_proxy_site(&custom) {
                github.custom_site = custom;
            } else {
                github.selected_site = AUTO_SITE_KEY.to_string();
                github.custom_site = String::new();
            }
        } else {
            if !GITHUB_PROXY_SITES.contains(&github.selected_site.as_str()) {
                github.selected_site = AUTO_SITE_KEY.to_string();
            }
            github.custom_site = String::new();
        }
        let mut huggingface = self.huggingface.clone();
        huggingface.custom_site = correct_mirror_site(&huggingface.custom_site);
        if huggingface.selected_site == HF_CUSTOM_SITE_KEY {
            if huggingface.custom_site.is_empty() {
                huggingface.selected_site = MIRROR_SITES[0].to_string();
            }
        } else if !MIRROR_SITES.contains(&huggingface.selected_site.as_str()) {
            huggingface.selected_site = MIRROR_SITES[0].to_string();
        }
        huggingface.access_token = huggingface.access_token.trim().to_string();
        let bittorrent = self.bittorrent.normalized();
        Self {
            github_enabled: self.github_enabled,
            arxiv_enabled: self.arxiv_enabled,
            github,
            huggingface,
            bittorrent,
        }
    }

    /// 对应上游 `matchParser(parser, options)`（`ValueError` 已由各 `match` 内部折算为 false）。
    pub fn matches(&self, parser: GhostParserId, options: &TaskOptions) -> bool {
        match parser {
            GhostParserId::WrappedLink => WrappedLinkParser::new().match_options(options),
            GhostParserId::Ed2k => Ed2kParser::new().match_options(options),
            // 上游 `BilibiliParser.match`：`api.` 主机跳过，其余 bilibili.com/b23.tv 等命中。
            GhostParserId::Bili => BilibiliParser::new().match_options(options),
            // 上游 `isinstance(options, MergeTaskOptions)`：普通 URL 任务不会命中。
            GhostParserId::Merge => false,
            GhostParserId::YtDlp => YtDlpParser::new(super::yt_dlp_pack::default_yt_dlp_runtime())
                .match_options(options),
            GhostParserId::GitHub => self.github_enabled && self.github.match_url(options),
            GhostParserId::Arxiv => {
                self.arxiv_enabled && ArxivParser::new().match_url(&options.url)
            }
            GhostParserId::M3U8 => match_m3u8_options(options, options.is_probed()),
            GhostParserId::Bittorrent => {
                TorrentParser::new(self.bittorrent.clone()).match_options(options)
            }
            GhostParserId::HuggingFace => {
                HuggingFaceParser::new(self.huggingface.clone()).match_options(options)
            }
            GhostParserId::Ftp => FtpParser::new().match_options(options),
            GhostParserId::Zip => ZipParser.match_options(options),
            GhostParserId::Video => VideoParser.match_options(options),
            GhostParserId::Http => HttpParser::new().match_url(&options.url),
        }
    }
}

/// 对应 `_parse` 的 `matched = [parser for parser in self._parsers if matchParser(parser, options)]`。
pub fn matched_parsers(options: &TaskOptions, config: &ParserChainConfig) -> Vec<GhostParserId> {
    PARSER_CHAIN_ORDER
        .iter()
        .copied()
        .filter(|parser| config.matches(*parser, options))
        .collect()
}

/// 对应 `_parse` 的分发计划：返回按顺序尝试的解析器列表。
/// 空列表表示「不支持该链接」。
pub fn plan_parse(options: &TaskOptions, config: &ParserChainConfig) -> Vec<GhostParserId> {
    let matched = matched_parsers(options, config);
    if matched.is_empty() {
        return matched;
    }
    if !options.is_probed() {
        return vec![matched[0]];
    }
    matched
}

/// 解析设置页传入的 JSON；缺省字段走默认值，站点配置按上游校验器归一化。
pub fn parse_parser_chain_config_json(text: &str) -> Result<ParserChainConfig, serde_json::Error> {
    serde_json::from_str::<ParserChainConfig>(text).map(|config| config.normalized())
}

pub fn parser_chain_config_to_json(config: &ParserChainConfig) -> String {
    serde_json::to_string(&config.clone().normalized()).unwrap_or_else(|_| "{}".to_string())
}

/// 读取持久化配置文件；文件缺失或损坏时回落默认配置。
pub fn read_parser_chain_config_file(path: &Path) -> ParserChainConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_parser_chain_config_json(&text).ok())
        .unwrap_or_default()
}

/// 原子写回配置；Windows 上 rename 不能覆盖已有文件，先删旧文件再换入。
pub fn write_parser_chain_config_file(
    path: &Path,
    config: &ParserChainConfig,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, parser_chain_config_to_json(config))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static CHAIN_CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static CHAIN_CONFIG: OnceLock<Mutex<ParserChainConfig>> = OnceLock::new();

fn chain_config_path_slot() -> &'static Mutex<Option<PathBuf>> {
    CHAIN_CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn chain_config_slot() -> &'static Mutex<ParserChainConfig> {
    CHAIN_CONFIG.get_or_init(|| Mutex::new(ParserChainConfig::default()))
}

/// 由 `qw_init` 在数据库旁初始化配置存储路径，并立即加载已有设置。
pub fn set_parser_chain_store_path(path: PathBuf) {
    let loaded = read_parser_chain_config_file(&path);
    if let Ok(mut slot) = chain_config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = chain_config_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_parser_chain_config() -> ParserChainConfig {
    chain_config_slot()
        .lock()
        .map(|value| value.clone().normalized())
        .unwrap_or_default()
}

pub fn update_parser_chain_config(config: ParserChainConfig) -> Result<ParserChainConfig, String> {
    let normalized = config.normalized();
    let path = chain_config_path_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_parser_chain_config_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = chain_config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ghost::ffmpeg::MergeParser;
    use crate::engines::ghost::task::RemoteFile;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn options(url: &str) -> TaskOptions {
        TaskOptions {
            url: url.to_string(),
            output_folder: PathBuf::from("/tmp"),
            headers: HashMap::new(),
            client_profile: "auto".to_string(),
            user_agent: String::new(),
            source_user_agent: String::new(),
            subworker_count: 8,
            file: None,
        }
    }

    fn probed(url: &str, name: &str, size: u64, range: bool, content_type: &str) -> TaskOptions {
        let mut value = options(url);
        value.file = Some(RemoteFile::new(name, size, range, "", content_type));
        value
    }

    #[test]
    fn chain_order_is_sorted_and_matches_upstream_priorities() {
        let priorities: Vec<i32> = PARSER_CHAIN_ORDER
            .iter()
            .map(|parser| parser.priority())
            .collect();
        assert!(priorities.windows(2).all(|pair| pair[0] <= pair[1]));
        // 与上游各 pack.py 的 priority 常量一致。
        assert_eq!(WrappedLinkParser::PRIORITY, 10);
        assert_eq!(Ed2kParser::PRIORITY, 45);
        assert_eq!(BilibiliParser::PRIORITY, 50);
        assert_eq!(MergeParser::PRIORITY, 60);
        assert_eq!(YtDlpParser::PRIORITY, 70);
        assert_eq!(GitHubParser::PRIORITY, 75);
        assert_eq!(ArxivParser::PRIORITY, 80);
        assert_eq!(super::super::m3u8_pack::M3U8_PARSER_PRIORITY, 80);
        assert_eq!(TorrentParser::PRIORITY, 85);
        assert_eq!(HuggingFaceParser::PRIORITY, 85);
        assert_eq!(FtpParser::PRIORITY, 95);
        assert_eq!(ZipParser::PRIORITY, 96);
        assert_eq!(VideoParser::PRIORITY, 97);
        assert_eq!(HttpParser::PRIORITY, 100);
    }

    #[test]
    fn same_priority_keeps_upstream_registration_order() {
        // 80：arxiv 与 m3u8 并列，上游 arxiv 先注册；85：bittorrent 先于 huggingface。
        let index = |id: GhostParserId| {
            PARSER_CHAIN_ORDER
                .iter()
                .position(|value| *value == id)
                .unwrap()
        };
        assert!(index(GhostParserId::Arxiv) < index(GhostParserId::M3U8));
        assert!(index(GhostParserId::Bittorrent) < index(GhostParserId::HuggingFace));
    }

    #[test]
    fn plain_http_url_only_matches_http_parser() {
        let config = ParserChainConfig::default();
        let value = options("https://example.com/files/data.bin");
        assert_eq!(matched_parsers(&value, &config), vec![GhostParserId::Http]);
        // 未 probe：只尝试第一个。
        assert_eq!(plan_parse(&value, &config), vec![GhostParserId::Http]);
    }

    #[test]
    fn manifest_url_picks_m3u8_before_http() {
        let config = ParserChainConfig::default();
        let value = options("https://example.com/live/stream.m3u8?token=1");
        assert_eq!(
            matched_parsers(&value, &config),
            vec![GhostParserId::M3U8, GhostParserId::Http]
        );
        // 未 probe 只跑 matched[0]（m3u8 不依赖探测）。
        assert_eq!(plan_parse(&value, &config), vec![GhostParserId::M3U8]);
    }

    #[test]
    fn probed_manifest_mime_dispatches_to_m3u8_then_http_fallback() {
        let config = ParserChainConfig::default();
        let value = probed(
            "https://example.com/download?id=1",
            "index",
            4096,
            true,
            "application/vnd.apple.mpegurl",
        );
        assert_eq!(
            matched_parsers(&value, &config),
            vec![GhostParserId::M3U8, GhostParserId::Http]
        );
        // 已 probe：按顺序尝试，http 兜底。
        assert_eq!(
            plan_parse(&value, &config),
            vec![GhostParserId::M3U8, GhostParserId::Http]
        );
    }

    #[test]
    fn probed_zip_and_video_match_by_suffix_or_mime() {
        let config = ParserChainConfig::default();
        let zip = probed(
            "https://example.com/download?id=2",
            "archive.zip",
            1024,
            true,
            "application/octet-stream",
        );
        assert_eq!(
            plan_parse(&zip, &config),
            vec![GhostParserId::Zip, GhostParserId::Http]
        );
        let video = probed(
            "https://example.com/download?id=3",
            "movie.mp4",
            1024,
            true,
            "video/mp4",
        );
        assert_eq!(
            plan_parse(&video, &config),
            vec![GhostParserId::Video, GhostParserId::Http]
        );
        // 不支持 Range 的 zip 只按普通文件下载。
        let no_range = probed(
            "https://example.com/download?id=4",
            "archive.zip",
            1024,
            false,
            "application/zip",
        );
        assert_eq!(plan_parse(&no_range, &config), vec![GhostParserId::Http]);
    }

    #[test]
    fn ftp_and_wrapped_links_match_their_own_parsers_only() {
        let config = ParserChainConfig::default();
        let ftp = options("ftp://user@example.com/pub/file.bin");
        assert_eq!(matched_parsers(&ftp, &config), vec![GhostParserId::Ftp]);
        let wrapped = options("thunder://QUFodHRwOi8vZXhhbXBsZS5jb20vYS56aXBaWg==");
        assert_eq!(
            matched_parsers(&wrapped, &config),
            vec![GhostParserId::WrappedLink]
        );
    }

    #[test]
    fn github_parser_requires_enabled_flag_and_unprobed_options() {
        let value = options(
            "https://github.com/QW351784/QWDownloadManager/releases/download/v1.0.0/app.zip",
        );
        let disabled = ParserChainConfig::default();
        assert!(!disabled.github_enabled);
        assert_eq!(
            matched_parsers(&value, &disabled),
            vec![GhostParserId::Http]
        );
        let enabled = ParserChainConfig {
            github_enabled: true,
            ..ParserChainConfig::default()
        };
        assert_eq!(
            matched_parsers(&value, &enabled),
            vec![GhostParserId::GitHub, GhostParserId::Http]
        );
        assert_eq!(plan_parse(&value, &enabled), vec![GhostParserId::GitHub]);
        // 已 probe 后 GitHub 解析器不再匹配（not options.isProbed）。
        let mut probed_value = value.clone();
        probed_value.file = Some(RemoteFile::new("app.zip", 100, true, "", ""));
        assert_eq!(
            matched_parsers(&probed_value, &enabled),
            vec![GhostParserId::Zip, GhostParserId::Http]
        );
    }

    #[test]
    fn arxiv_and_huggingface_follow_upstream_defaults() {
        let config = ParserChainConfig::default();
        assert!(config.arxiv_enabled);
        let arxiv = options("https://arxiv.org/abs/2401.00001");
        assert_eq!(
            matched_parsers(&arxiv, &config),
            vec![GhostParserId::Arxiv, GhostParserId::Http]
        );
        let disabled = ParserChainConfig {
            arxiv_enabled: false,
            ..ParserChainConfig::default()
        };
        assert_eq!(
            matched_parsers(&arxiv, &disabled),
            vec![GhostParserId::Http]
        );
        // huggingface.co/papers 同时命中 arxiv 与 huggingface，arxiv 优先。
        let paper = options("https://huggingface.co/papers/2401.00001");
        assert_eq!(
            matched_parsers(&paper, &config),
            vec![
                GhostParserId::Arxiv,
                GhostParserId::HuggingFace,
                GhostParserId::Http
            ]
        );
        let model = options("https://huggingface.co/org/model/resolve/main/config.json");
        assert_eq!(
            matched_parsers(&model, &config),
            vec![GhostParserId::HuggingFace, GhostParserId::Http]
        );
    }

    #[test]
    fn bilibili_links_match_bili_before_http_but_skip_api_hosts() {
        let config = ParserChainConfig::default();
        let page = options("https://www.bilibili.com/video/BV1eugW6DEYT/");
        assert_eq!(
            matched_parsers(&page, &config),
            vec![GhostParserId::Bili, GhostParserId::Http]
        );
        // 未 probe 只尝试第一个（bili 执行层尚未接入时将回落后续解析器）。
        assert_eq!(plan_parse(&page, &config), vec![GhostParserId::Bili]);
        let short = options("https://b23.tv/eRp4567");
        assert_eq!(
            matched_parsers(&short, &config),
            vec![GhostParserId::Bili, GhostParserId::Http]
        );
        let api = options("https://api.live.bilibili.com/xlive/play-gateway/master/url?cid=1");
        assert_eq!(matched_parsers(&api, &config), vec![GhostParserId::Http]);
    }

    #[test]
    fn ed2k_youtube_and_bittorrent_slots_dispatch_in_priority_order() {
        let config = ParserChainConfig::default();
        let ed2k = options("ed2k://|file|demo.bin|10|0123456789ABCDEF0123456789ABCDEF|/");
        assert_eq!(matched_parsers(&ed2k, &config), vec![GhostParserId::Ed2k]);
        let youtube = options("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(
            matched_parsers(&youtube, &config),
            vec![GhostParserId::YtDlp, GhostParserId::Http]
        );
        assert_eq!(plan_parse(&youtube, &config), vec![GhostParserId::YtDlp]);
        let magnet = options("magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567");
        assert_eq!(
            matched_parsers(&magnet, &config),
            vec![GhostParserId::Bittorrent]
        );
        let torrent = probed(
            "https://example.com/file",
            "a.torrent",
            1000,
            true,
            "application/x-bittorrent",
        );
        assert_eq!(
            matched_parsers(&torrent, &config),
            vec![GhostParserId::Bittorrent, GhostParserId::Http]
        );
        let disabled = ParserChainConfig {
            bittorrent: BitTorrentConfig {
                should_parse_online_torrent: false,
                ..BitTorrentConfig::default()
            },
            ..config
        };
        assert_eq!(
            matched_parsers(&torrent, &disabled),
            vec![GhostParserId::Http]
        );
    }

    #[test]
    fn unknown_scheme_is_unsupported() {
        let config = ParserChainConfig::default();
        let value = options("gopher://example.com/file");
        assert!(matched_parsers(&value, &config).is_empty());
        assert!(plan_parse(&value, &config).is_empty());
    }
}
