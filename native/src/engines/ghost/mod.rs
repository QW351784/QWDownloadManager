//! Ghost Downloader 3 的 Rust 逐行移植。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3
//! 许可证：GPL-3.0；本模块按 GPL/AGPL 兼容方式移植。
//! 当前批次：任务模型、状态机、文件名处理；HTTP 分段任务随后接入。

pub mod arxiv;
pub mod bili;
pub mod bili_account;
pub mod bili_config;
pub mod bili_danmaku;
pub mod bili_exec;
pub mod bili_pack;
pub mod bili_stream;
pub mod bili_task;
pub mod bittorrent;
pub mod browser_service;
pub mod category;
pub mod checksum;
pub mod ed2k;
pub mod ffmpeg;
pub mod ffmpeg_container;
pub mod filesystem;
pub mod ftp;
pub mod general;
pub mod github;
pub mod headers;
pub mod http;
pub mod huggingface;
pub mod identity;
pub mod m3u8_android;
pub mod m3u8_cards;
pub mod m3u8_config;
pub mod m3u8_manifest;
pub mod m3u8_pack;
pub mod m3u8_proxy;
pub mod m3u8_task;
pub mod m3u8_vimeo;
pub mod pack;
pub mod parser_chain;
pub mod runner;
pub mod task;
pub mod wrapped_link;
pub mod yt_dlp;
pub mod yt_dlp_pack;
pub mod zip;

pub use arxiv::{parse_arxiv_id, ArxivId, ArxivParser, ArxivTask};
pub use bili::{
    build_favorite_pages, build_page, build_pages, build_season_pages, fetch_redirect_url,
    match_favorite_video, match_short_url, normalize_redirect_url, parse_bili_url, parse_page_spec,
    parse_qs_first, set_season_selection, set_video_selection, to_https, to_i64, url_host,
    url_path, url_query, BiliPage, BiliUrl, BilibiliParser, BILI_QUERY_KEYS, SHORT_LINK_HOSTS,
};
pub use bili_account::{
    cookie_from_qr_url, current_mixin_key, fetch_wbi_mixin_key, logout_request, params_to_query,
    parse_account_info_payload, parse_captcha_payload, parse_country_list_payload,
    parse_qr_generate_payload, parse_qr_poll_payload, parse_sms_login_payload,
    parse_sms_send_payload, parse_zone_payload, poll_qr_login, request_qr_login, set_mixin_key,
    sign_wbi_params, sign_wbi_params_at, to_cookie, to_mixin_key, BiliAccountInfo, BiliCaptcha,
    BiliCountry, BiliCountryList, BiliQrCode, BilibiliAccount, CaptchaSolution, QrPollOutcome,
    CAPTCHA_API, COOKIE_ORDER, COUNTRY_LIST_API, DEFAULT_ZONE, LOGIN_INFO_API, LOGOUT_API,
    MIXIN_KEY_ENC_TAB, QR_EXPIRED, QR_GENERATE_API, QR_GOT_URL, QR_LOGIN_FAILED, QR_LOGIN_SUCCESS,
    QR_POLL_API, QR_POLL_INTERVAL, QR_SCANNED, QR_UNSCANNED, SMS_LOGIN_API, SMS_SEND_API,
    SMS_SOURCE, ZONE_API,
};
pub use bili_config::{
    bili_config_to_json, current_bili_config, parse_bili_config_json, read_bili_config_file,
    set_bili_config_store_path, update_bili_config, write_bili_config_file, BiliConfig,
    ALTERNATIVE_QUALITY_LABELS, ALTERNATIVE_QUALITY_VALUES, DANMAKU_LABELS, DANMAKU_VALUES,
    DEFAULT_ALTERNATIVE_QUALITY, DEFAULT_AUDIO_QUALITY, DEFAULT_DANMAKU, DEFAULT_QUALITY,
    QUALITY_LABELS, QUALITY_VALUES,
};
pub use bili_danmaku::{
    build_filtered_items, build_style_overrides, fetch_danmaku, fetch_segment, parse_elem,
    parse_segment, parse_varint, pick_track, to_ass, to_ass_text, to_ass_time, to_text_width,
    to_xml, to_xml_text, DanmakuFetchOptions, DanmakuItem, SignParams, BASE_FONT_SIZE,
    DANMAKU_SEG_API, FIXED_DURATION, MAX_CONCURRENCY, MAX_PROBE_SEGMENTS, SCROLL_DURATION,
    SEGMENT_SECONDS, TRACK_MARGIN_Y, TRACK_SLOT_HEIGHT,
};
pub use bili_exec::run_bilibili_task;
pub use bili_pack::{
    fetch_api, fetch_favorite, fetch_view, parse_bili_task, FAVORITE_LIST_API, PAGELIST_API,
    SEASONS_ARCHIVES_API, VIEW_API,
};
pub use bili_stream::{
    audio_tiers, build_size, current_audio_tier, current_video_tier, extract_header, fetch_buvid,
    fetch_playurl, fetch_subtitle_srt, fetch_subtitles, match_audio, match_stream,
    open_player_client, parse_dash, parse_segment_base_end_byte, probe_size, query_subtitles,
    subtitle_choices, to_srt, to_srt_time, to_stream_url, to_subtitle_url, video_tiers,
    ALL_DASH_STREAMS, BUVID_API, CODEC_NAMES, DEFAULT_REFERER, PLAYER_API, PLAYURL_API,
};
pub use bili_task::{
    set_episode_title, set_file_name, set_page_part, set_time_ranges, stream_page,
    stream_page_position, BiliStep, BiliStepKind, BilibiliTask, DANMAKU_OPTIONS,
};
pub use bittorrent::{
    apply_bt_progress, bittorrent_config_to_json, current_bittorrent_config, decode_torrent_data,
    encode_torrent_data, fetch_tracker_texts,
    is_seeding_limit_reached as is_bt_seeding_limit_reached, local_torrent_path, merged_trackers,
    parse_bittorrent_config_json, parse_tracker_list, parse_trackers, read_bittorrent_config_file,
    run_bittorrent_task, set_bittorrent_config_store_path, to_magnet_url, to_torrent_meta,
    update_bittorrent_config, write_bittorrent_config_file, BitTorrentConfig, BittorrentTask,
    BtFile, TorrentMeta, TorrentParser, TorrentProgress,
};
pub use browser_service::{
    apply_parsed_task_fields, create_task_status_for_parse, extract_crx, generate_pair_token,
    parse_failed_events, to_int as browser_to_int, to_resource_task_options,
    to_str as browser_to_str, to_task_options as browser_to_task_options, to_task_summary,
    version_is_newer, BrowserClientSession, BrowserCommand, BrowserEvent, BrowserHandleResult,
    BrowserService, BrowserTaskOptions, CreateTaskStatus, ErrorCode, MessageType, PageTaskOptions,
    PairRequest, ResourceDownloadOptions, TaskAction, TaskSource, TaskSummaryInput,
    CANDIDATE_PORTS, LATEST_EXTENSION_VERSION, PROTOCOL_VERSION, VERSION as GHOST_APP_VERSION,
};
pub use category::{
    category_config_to_json, current_category_config, default_categories, default_category_presets,
    parse_category_config_json, read_category_config_file, set_category_config_store_path,
    update_category_config, write_category_config_file, Category, CategoryConfig,
};
pub use checksum::{match_checksum, parse_checksum, to_checksum, ALGORITHMS, COMMON_ALGORITHMS};
pub use ed2k::{
    current_ed2k_config, ed2k_config_to_json,
    is_seeding_limit_reached as is_ed2k_seeding_limit_reached, load_or_fetch_server_endpoints,
    load_server_endpoints, parse_ed2k_config_json, parse_node_list, parse_server_list,
    read_ed2k_config_file, run_ed2k_task, server_endpoints, set_ed2k_config_store_path,
    update_ed2k_config, write_ed2k_config_file, Ed2kConfig, Ed2kParser, Ed2kTask,
};
pub use ffmpeg::{
    build_asset_target, current_ffmpeg_config, fetch_range, ffmpeg_config_to_json,
    parse_ffmpeg_config_json, probe_container_index, set_ffmpeg_config_store_path,
    to_resource_path, update_ffmpeg_config, FFmpegConfig, FFmpegPack, FFmpegRelinkSource,
    FFmpegResourceStep, FFmpegRuntime, FFmpegStep, FFmpegTask, MergeParser, VideoParser,
    FFMPEG_REPO, FORMAT_BY_EXT, HEAD_PROBE_SIZE, ISOBMFF_BOX_TYPES, VIDEO_CONTENT_TYPES,
    VIDEO_EXTENSIONS,
};
pub use ffmpeg_container::{
    build_box, build_patched_moov, build_segment_range, build_time_suffix, find_moov_range,
    find_webm_index_range, parse_box_list, parse_container_index, parse_mp4_boxes, parse_webm_cues,
    parse_webm_header, ContainerIndex, Mp4Box, SegmentRange, TrackTable,
};
pub use ftp::{
    FtpConnectionInfo, FtpEncoding, FtpFile, FtpParser, FtpStep, FtpSubworker, FtpTask,
    FtpTimeouts, FTPS_DEFAULT_PORT, FTP_CONNECTION_TIMEOUT, FTP_DEFAULT_PORT, FTP_PATH_TIMEOUT,
    FTP_RETRY_DELAY, FTP_SOCKET_TIMEOUT, MAX_REASSIGN_SIZE_KB, PROXY_SCHEMES,
};
pub use general::{
    configure_ghost_client, correct_proxy, correct_recent_custom_proxy, correct_string_list,
    current_general_config, general_config_to_json, is_valid_proxy, is_valid_recent_custom_proxy,
    parse_general_config_json, read_general_config_file, resolve_name_conflict,
    set_general_config_store_path, update_general_config, write_general_config_file, GeneralConfig,
    SpeedMeter, MAX_REASSIGN_SIZE_RANGE, MAX_TASK_NUM_RANGE, PRE_BLOCK_NUM_RANGE,
    SPEED_LIMITATION_RANGE,
};
pub use github::{is_github_file_url, GitHubHttpTaskStep, GitHubParser, GitHubTask};
pub use headers::{
    base_headers, correct_headers_presets, current_headers, current_headers_preset_index,
    current_headers_presets_config, default_headers_presets, headers_presets_to_json,
    is_valid_headers, is_valid_headers_preset, parse_curl, parse_header_line, parse_headers,
    parse_headers_presets_json,
    read_headers_presets_file, set_headers_presets_store_path, update_headers_presets_config,
    write_headers_presets_file, HeadersPreset, HeadersPresetsConfig,
};
pub use http::{
    match_range, HttpSubworker, HttpTaskStep, PermanentDownloadError, RangeNotSupportedError,
};
pub use huggingface::{
    build_auth_headers, build_repo_url, correct_mirror_site, parse_huggingface_url, probe_site,
    to_auth_error, to_mirror_site, to_site_url, validate_mirror_site, HuggingFaceConfig,
    HuggingFaceFile, HuggingFaceParser, HuggingFaceStep, HuggingFaceTask,
};
pub use identity::{
    correct_client_profile, correct_identity_presets, current_identity_presets,
    default_identity_presets, extract_host, identity_presets_to_json, is_valid_identity_preset,
    match_identity_preset, parse_identity_presets_json, read_identity_presets_file,
    set_identity_presets_store_path, to_preset_options, update_identity_presets,
    write_identity_presets_file, IdentityPreset, DEFAULT_CLIENT_PROFILE,
    IDENTITY_PRESET_REQUIRED_KEYS,
};
pub use m3u8_android::{
    apply_options as apply_m3u8_options, draft_fields as m3u8_draft_fields,
    edit_fields as m3u8_edit_fields, set_control as m3u8_set_control,
    set_subtitles as m3u8_set_subtitles, set_trim as m3u8_set_trim, stop as m3u8_stop,
    task_fields as m3u8_task_fields,
};
pub use m3u8_cards::{
    subtitle_summary as m3u8_subtitle_summary, to_live_eta_text as m3u8_live_eta_text,
    to_live_size_text as m3u8_live_size_text, to_m3u8_size_text,
    to_trim_time_text as m3u8_trim_time_text,
};
pub use m3u8_config::{
    config_to_json, current_config as current_m3u8_config, install_archive, parse_config_json,
    parse_version, read_config_file, set_config_store_path, update_config as update_m3u8_config,
    write_config_file, M3U8Config, M3U8Runtime, Release, ReleaseAsset, M3U8_BINARY_NAME,
    M3U8_MIRROR_REPO, M3U8_REPO,
};
pub use m3u8_manifest::{
    is_hls_text, parse_manifest, update_manifest, AudioCandidate, DrmInfo, Manifest, MediaTrack,
    SubtitleTrack, VideoCandidate,
};
pub use m3u8_pack::{
    file_type_for, local_manifest_path, match_options as match_m3u8_options, needs_probe,
    parse_options as parse_m3u8_options, probe_manifest_file, M3U8_CAPTURED_LINKS, M3U8_PACK_ID,
    M3U8_PARSER_PRIORITY,
};
pub use m3u8_proxy::ProxyHandle as M3U8ProxyHandle;
pub use m3u8_task::{
    decode_text, find_output_file, format_cue_millis, is_valid_decryption_key,
    match_default_subtitles, parse_cue_millis, parse_diagnostic, parse_error, parse_logs,
    run_main_step, run_main_step_with_hooks, run_main_step_with_progress, run_subtitle_step,
    run_subtitle_step_with_hooks, to_hms, to_legacy_media_track, trim_subtitle, M3U8ProcessRunner,
    M3U8SubtitleStep, M3U8Task, M3U8TaskStep,
};
pub use m3u8_vimeo::{build_vimeo_files, match_vimeo_playlist, write_vimeo_files};
pub use pack::{build_step, build_task, probe, HttpParser};
pub use parser_chain::{
    current_parser_chain_config, matched_parsers, parse_parser_chain_config_json,
    parser_chain_config_to_json, plan_parse, read_parser_chain_config_file,
    set_parser_chain_store_path, update_parser_chain_config, write_parser_chain_config_file,
    GhostParserId, ParserChainConfig, PARSER_CHAIN_ORDER,
};
pub use runner::{RunHooks, RunOutcome};
pub use task::{
    MergeTaskOptions, RemoteFile, ResourceTaskOptions, Task, TaskError, TaskFile, TaskOptions,
    TaskStatus, TaskStep,
};
pub use wrapped_link::{to_inner_url, WrappedLinkParser};
pub use yt_dlp_pack::{
    apply_youtube_options_json, build_inspection as build_yt_dlp_inspection, current_yt_dlp_config,
    default_yt_dlp_runtime, extract_auth_cookie, header_cookie, parse_yt_dlp_config_json,
    read_yt_dlp_config_file, run_youtube_task, run_youtube_task_with_extractor,
    set_yt_dlp_config_store_path, update_yt_dlp_config, write_yt_dlp_config_file,
    youtube_options_json, yt_dlp_config_to_json, YouTubeFile, YouTubeTask, YtDlpConfig,
    YtDlpParser, YtDlpRuntime, AUDIO_QUALITY_LABELS, AUDIO_QUALITY_VALUES, OEMBED_URL,
    VIDEO_CODEC_LABELS, VIDEO_CODEC_VALUES, YOUTUBE_HOSTS, YTDLP_REPO,
};
pub use zip::{
    build_entries, build_zip_task, parse_central_offset, to_spans, SparseSource, SparseView,
    ZipEntry, ZipExtractStep, ZipInfo, ZipParser, ZipTask,
};
