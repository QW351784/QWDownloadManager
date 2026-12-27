//! JDownloader 2 引擎移植入口：先落 hoster 插件契约与 DirectHTTP 纯逻辑。
//! 上游：https://github.com/mirror/jdownloader （GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

pub mod account;
pub mod account_cache;
pub mod account_checker;
pub mod account_controller;
pub mod account_data;
pub mod account_scheduler;
pub mod account_settings;
pub mod authentication;
pub mod bytes_map;
pub mod bytes_mapped_file;
pub mod candidate_result;
pub mod candidate_selector;
pub mod chunk;
pub mod chunk_strategy;
pub mod chunk_worker;
pub mod clean_url;
pub mod connection;
pub mod connection_throttle;
pub mod connection_validation;
pub mod connection_verifier;
pub mod contract;
pub mod deep_inspector;
pub mod direct_http;
pub mod disk_space_manager;
pub mod domain_info;
pub mod domain_rules;
pub mod download;
pub mod download_executor;
pub mod download_link_downloadable;
pub mod download_link_storable;
pub mod download_session;
pub mod download_speed_manager;
pub mod download_watchdog;
pub mod extraction_status;
pub mod ffmpeg;
pub mod ffmpeg_install;
pub mod ffmpeg_meta_data;
pub mod ffmpeg_provider;
pub mod ffmpeg_runner;
pub mod ffmpeg_setup;
pub mod ffprobe;
pub mod file_access;
pub mod file_bytes_cache;
pub mod file_path_checker;
pub mod filetype;
pub mod final_link_state;
pub mod formatter;
pub mod hash;
pub mod headers;
pub mod history_entry;
pub mod jd_crypt;
pub mod link_check;
pub mod link_crawler_rule;
pub mod link_info;
pub mod link_variant;
pub mod link_view;
pub mod linkname_cleaner;
pub mod multi_chunk;
pub mod multi_host_host;
pub mod natural_order;
pub mod ntlm;
pub mod parsed_filename;
pub mod plugin;
pub mod plugin_finder;
pub mod plugin_progress;
pub mod priority;
pub mod probe;
pub mod probe_executor;
pub mod proxy;
pub mod proxy_info_history;
pub mod single_download_controller;
pub mod size_formatter;
pub mod skip_reason;
pub mod time_formatter;
pub mod unique_alltime_id;
pub mod url_protection;
pub mod waiting_skip_reason;

pub use account::{
    get_list_of_cookie_storables, get_list_of_cookie_storables_without_anti_ddos,
    next_day_reset_offset_ms, Account, AccountError, AccountInfo, AccountProperty,
    AccountPropertyEvent, AccountType, CookieStorable, ANTI_DDOS_COOKIE_PATTERN,
    DEFAULT_ACCOUNT_TEMP_DISABLED_TIMEOUT_MS, DEFAULT_NEXT_DAY_DATE_FORMATTER,
    DEFAULT_NEXT_DAY_FAILOVER_MS, DEFAULT_REFRESH_TIMEOUT_MS, IS_MULTI_HOSTER_ACCOUNT,
    MIN_REFRESH_TIMEOUT_MS, PROPERTY_REFRESH_TIMEOUT,
};
pub use account_cache::{
    AccountCache, AccountCacheType, AccountGroupRule, CachedAccount, CachedAccountGroup,
};
pub use account_checker::{
    is_account_checker_thread, AccountCheckExecutor, AccountCheckJob, AccountChecker,
    AccountCheckerError, AccountCheckerEvent, AccountCheckerEventType,
    ControllerAccountCheckExecutor,
};
pub use account_controller::{
    check_account_up_or_downgrade, java_url_encode, reset_account_info_for_update,
    update_account_info_precheck, AccountController, AccountControllerEvent,
    AccountControllerEventType, AccountPlugin, AccountPluginFactory, AccountUpOrDowngrade,
    AccountUpdatePrecheck, HostPluginAccount, LAST_KNOWN_ACCOUNT_TYPE_PROPERTY,
    LAST_KNOWN_VALID_UNTIL_TIMESTAMP_PROPERTY, MINIMUM_EXTEND_TIME_MS,
};
pub use account_data::{json_to_property_value, property_value_to_json, AccountData};
pub use account_scheduler::{
    AccountAutoRefreshSchedule, AccountPersistenceTracker, DelayedSaveScheduler,
    ACCOUNT_AUTO_REFRESH_INITIAL_DELAY_MS, ACCOUNT_AUTO_REFRESH_INTERVAL_MS,
    ACCOUNT_DELAYED_SAVE_DELAY_MS, ACCOUNT_DELAYED_SAVE_MAX_DELAY_MS,
};
pub use account_settings::{
    AccountSettings, DEFAULT_TEMP_DISABLE_ON_ERROR_TIMEOUT_MINUTES,
    MIN_TEMP_DISABLE_ON_ERROR_TIMEOUT_MINUTES,
};
pub use authentication::{AuthenticationController, AuthenticationInfo, AuthenticationType, Login};
pub use bytes_mapped_file::{
    create_sparse_file, BytesMappedFile, BytesMappedFileCallback, BytesMappedFileError,
    BytesMappedFileManager,
};
pub use candidate_result::{
    CandidateThrowable, CandidateThrowableKind, DownloadLinkCandidateResult, StackFrame,
};
pub use candidate_selector::{
    apply_free_proxy_balance_mode, compare_candidate_results_for_cleanup, cycle_free_proxies,
    get_blocking_download_link_candidate_result, get_cached_account_permission,
    get_download_link_candidate_permission, sort_candidate_results_for_cleanup, ActiveDownload,
    CachedAccountPermission, CandidatePermissionAccount, CandidatePermissionCandidate,
    CandidatePermissionController, CandidatePermissionSession, CandidateRoundResults,
    CandidateValidationOutcome, DownloadLinkCandidate, DownloadLinkCandidateHistory,
    DownloadLinkCandidateLoadBalancer, DownloadLinkCandidatePermission, ProxyBalanceMode,
    DEFAULT_DOWNLOAD_TEMP_UNAVAILABLE_RETRY_WAITTIME_MS, DEFAULT_FREE_PROXY_BALANCE_MODE,
    DEFAULT_MAX_FORCED_DOWNLOADS, DEFAULT_MAX_SIMULTANEOUS_DOWNLOADS,
    DEFAULT_MAX_SIMULTANEOUS_DOWNLOADS_PER_HOST,
};
pub use clean_url::{browser_get_host, clean_url, is_supported_protocol};
pub use domain_info::{domain_info_cache_id, hardcoded_domain_icon_key, DomainInfo};
pub use domain_rules::{CompiledDomainRule, DomainRule, DomainRuleController, DomainRuleSet};
pub use download_watchdog::{
    find_download_link_mirrors, has_same_hash, has_same_size, is_mirror_candidate,
    CleanAfterDownloadAction, DeleteOption, DownloadSpeedRuntime, DownloadWatchDog,
    LocalFileCheckError, MirrorDetectionDecision, ReconnectResult, WatchDogConfig, WatchDogEvent,
    WatchDogEventType, WatchDogJob, WatchDogJobOutcome, WatchDogState,
};
pub use extraction_status::ExtractionStatus;
pub use ffmpeg::{
    check_ffmpeg_exit, classify_ffmpeg_failure, codec_to_container, fill_command,
    fill_command_with_platform, format_string_to_milliseconds, get_default_format_by_file_name,
    is_ffmpeg_binary_compatible, is_ffmpeg_hash_compatible, is_localhost_command_line, move_file,
    parse_audio_streams, parse_ffmpeg_duration_ms, parse_ffmpeg_progress_time_ms,
    requires_adtsto_asc, sha256_file_hex, FfmpegCommands, FfmpegErrorKind, FfmpegException,
    DEFAULT_DASH2_AAC_COMMAND, DEFAULT_DASH2_M4A_COMMAND, DEFAULT_DASH2_OGG_AUDIO_COMMAND,
    DEFAULT_DASH2_OPUS_AUDIO_COMMAND, DEFAULT_DEMUX2_AAC_COMMAND, DEFAULT_DEMUX2_M4A_COMMAND,
    DEFAULT_DEMUX2_MP3_COMMAND, DEFAULT_DEMUX_AND_CONVERT2_OGG_COMMAND,
    DEFAULT_DEMUX_GENERIC_COMMAND, DEFAULT_MUX_TO_MKV_COMMAND, DEFAULT_MUX_TO_MP4_COMMAND,
    DEFAULT_MUX_TO_WEBM_COMMAND, WINDOWS_PRE7_BLOCKED_FFMPEG_SHA256,
};
pub use ffmpeg_install::{
    get_ffmpeg_extension_name, is_file_like_upstream, resolve_bundled_binaries,
    BundledFfmpegBinaries, FfmpegExtensionPackage, FfmpegInstallArch, FfmpegInstallBinary,
    FfmpegInstallOs, FfmpegInstallPlatform,
};
pub use ffmpeg_meta_data::{FfmpegMetaData, FfmpegMetaDataEntry, FfmpegMetaDataKey};
pub use ffmpeg_provider::{
    FfmpegInstallDecision, FfmpegInstallSession, FfmpegInstallThreadSlot, FfmpegProvider,
    FFMPEG_INSTALL_CHECK,
};
pub use ffmpeg_runner::{Ffmpeg, FfmpegCommandRunner, FfmpegRunnerRef, SystemFfmpegRunner};
pub use ffmpeg_setup::{
    default_binary_path, default_binary_path_in, default_ffmpeg_binary_path,
    default_ffprobe_binary_path, resolve_binary_full_path, set_binary_path, validate_binary_path,
    FfmpegSetupConfig, FfmpegSetupError, FfmpegSetupEvent, FfmpegSetupStore, DEFAULT_BINARY_DIRS,
    DEFAULT_FFMPEG_BINARY_NAME, DEFAULT_FFPROBE_BINARY_NAME,
};
pub use ffprobe::{
    ffprobe_command_line, is_ffprobe_binary_compatible, is_ffprobe_hash_compatible,
    parse_stream_info_json, Ffprobe, FfprobeFormat, FfprobeProxy, FfprobeStream, FfprobeStreamInfo,
    FfprobeStreamTags, FfprobeTags, FFPROBE_ANALYZEDURATION_US, FFPROBE_LOGLEVEL,
    WINDOWS_PRE7_BLOCKED_FFPROBE_SHA256,
};
pub use file_access::{FileAccessManager, FileLockError, FileLockHolder};
pub use file_bytes_cache::{FileBytesCache, FileBytesCacheFlusher};
pub use final_link_state::FinalLinkState;
pub use formatter::{format_seconds, format_seconds_with_option};
pub use history_entry::{
    collect_account_info, collect_gateway_info, HistoryAccountType, HistoryEntry,
    HistoryGatewaySelector, HistoryResultKind, HistoryResultUpdate,
    DEFAULT_MAX_DOWNLOAD_LINK_HISTORY_ENTRIES,
};
pub use link_check::{
    apply_basic_link_check, apply_basic_link_check_size, apply_check_downloadable_request_size,
    apply_filename_sources, filename_from_source, handle_connection_errors,
    set_filename_from_source, throw_connection_exceptions, throw_final_connection_exception,
    ConnectionInfo, FilenameSource, FilenameSourceContext,
};
pub use link_info::{get_extension, LinkInfo, LinkInfoExtension};
pub use link_variant::{GenericVariants, LinkVariant, LinkVariantError};
pub use link_view::{
    get_display_url_with_order, get_url_by_type, DefaultDownloadLinkView, DownloadLinkView,
    UrlDisplayType,
};
pub use linkname_cleaner::{
    alleviate_path_parts, clean_filename, clean_packagename, derive_packagename_from_filename,
    LinknamePatterns,
};
pub use multi_host_host::{MultiHostHost, MultihosterHostStatus, MAX_UNAVAILABLE_TIME_MS};
pub use natural_order::{compare_right, natural_order_compare, natural_order_sort};
pub use parsed_filename::ParsedFilename;
pub use plugin_finder::PluginFinder;
pub use plugin_progress::{
    DownloadPluginProgress, FfmpegProgress, HashCheckPluginProgress, PluginDownloadStatus,
    PluginProgress, PluginProgressBase, PluginProgressRef, PluginProgressRequestor, PluginTaskID,
    SleepPluginProgress,
};
pub use priority::Priority;
pub use single_download_controller::{
    DownloadThrowable, SingleDownloadController, SingleDownloadReturnState, SingleDownloadSession,
};
pub use size_formatter::{
    format_bytes, get_best_unit, get_bigger_unit, get_size, get_size_with_kibi,
    get_size_with_options, get_smaller_unit, SizeUnit,
};
pub use skip_reason::SkipReason;
pub use time_formatter::{
    format_milli_seconds, format_time_seconds, CLOCK, HIDE_MARKER, HIDE_SECONDS,
};
pub use unique_alltime_id::UniqueAlltimeID;
pub use url_protection::UrlProtection;
pub use waiting_skip_reason::{
    ConditionalSkipReason, LinkConditionalSkipReason, ValidatableConditionalSkipReason,
    WaitWhileWaitingSkipReasonIsSet, WaitingCause, WaitingRequestor, WaitingSkipReason,
};

pub use contract::{
    current_time_millis, enough_traffic_for_account, enough_traffic_for_view, link_status,
    looks_like_valid_email_address, AccountExceptionKind, AccountTrafficView,
    AccountUnavailableException, AccountView, AvailableStatus, DownloadLink, EnoughTrafficOutcome,
    Feature, HashInfoInput, HashInfosInput, HostPlugin, HostPluginDescriptor, HostPluginRegistry,
    LinkStatus, PluginException, PropertyValue, TempProperties, TempPropertyValue,
    ENOUGH_TRAFFIC_MINIMUM_BYTES, HOST_PLUGIN_INTERFACE_VERSION, PROPERTY_CUSTOMEXTENSION,
    PROPERTY_FINALFILENAME, PROPERTY_FORCEDFILENAME, PROPERTY_HASHINFO, PROPERTY_LINKDUPEID,
    PROPERTY_MD5, PROPERTY_ORG_LINK_ID, PROPERTY_PWLIST, PROPERTY_SHA1, PROPERTY_SHA256,
    PROPERTY_VERIFIEDFILESIZE, UNKNOWN_FILE_NAME, VALUE_ID_PREMIUM_DISABLE, VALUE_ID_PREMIUM_ONLY,
    VALUE_ID_PREMIUM_TEMP_DISABLE,
};
pub use direct_http::{
    current_nano_time, DigestAlgorithm, DigestChallenge, DirectHttp, PreprocessResult,
    RateLimitDecision, RateLimitRule, DIRECTHTTP_URL_PATTERN, ENDINGS, FORCE_NOCHUNKS,
    FORCE_NORESUME, FORCE_NOVERIFIEDFILESIZE, HTTP_LINKS_URL_PATTERN, IOEXCEPTIONS, NOCHUNKS,
    NORESUME, PROPERTY_AUTO_REFERER, PROPERTY_AVOID_HEAD_REQUEST, PROPERTY_COOKIES,
    PROPERTY_CUSTOM_HOST, PROPERTY_DISABLE_PREFIX, PROPERTY_ENABLE_PREFIX, PROPERTY_HEADERS,
    PROPERTY_HTTP_PASSWORD, PROPERTY_HTTP_USERNAME, PROPERTY_LAST_REFERER, PROPERTY_MAX_CONCURRENT,
    PROPERTY_OPTION_SET, PROPERTY_RATE_LIMIT, PROPERTY_RATE_LIMIT_TLD, PROPERTY_REQUEST_TYPE,
    PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE, SSLTRUSTALL, SSLTRUSTALL_DEFAULT, TRY_ALL,
};

pub use deep_inspector::{
    is_html_content, is_other_text_content, is_plain_text_content, is_text_content,
    last_path_segment, looks_like_dash_url, looks_like_downloadable_content, looks_like_mpeg_url,
    DeepInspectConnectionInfo,
};
pub use disk_space_manager::{
    DiskSpaceChecker, DiskSpaceFileSystem, DiskSpaceHardwareType, DiskSpaceManager,
    DiskSpaceRequestor, DiskSpaceReservation, StdDiskSpaceFileSystem,
    DEFAULT_FORCED_FREE_SPACE_ON_DISK_MIB, DEFAULT_FREE_SPACE_CHECK_ENABLED,
};
pub use download::{DownloadFailureAction, DownloadPlan, DownloadResponseAction};

pub use hash::{
    get_download_hash_result, hash_check_allowed, hash_file_with_progress,
    is_crc_hashing_in_progress, is_global_hash_check_enabled, is_hash_check_enabled,
    max_concurrent_hash_checks, resolve_hash_info, set_global_hash_check_enabled,
    set_max_concurrent_hash_checks, set_trustworthy_hash_info, HashCheckLimiter, HashCheckPermit,
    HashFinalState, HashInfo, HashResult, HashType, ALLOW_HASHCHECK, DEFAULT_HASH_CHECK_ENABLED,
    DEFAULT_MAX_CONCURRENT_HASH_CHECKS,
};

pub use filetype::{compile_all_pattern, FiletypeExtension, FiletypeGroup};

pub use plugin::{
    allow_file_name_extension, apply_filename_extension, correct_or_apply_filename_extension,
    extract_file_name_from_url, file_name_from_url, get_extension_from_connection,
    get_file_name_extension_from_string, get_file_name_extension_from_url,
    get_file_name_from_disposition_header, html_only_decode, parse_disposition_header_auto,
};

pub use connection::{
    PrepareIoAction, PrepareRequestPlan, PrepareResponseAction, RequestMethod,
    OPEN_RANGE_HEADER_NAME, OPEN_RANGE_HEADER_VALUE, SESSION_AUTHORIZATION, SESSION_TRUST_HEAD,
};

pub use connection_throttle::{ConnectionWaitError, WaitForNextStartProgress, WaitingQueueItem};
pub use connection_validation::{
    chunk_validation_outcome, is_download_complete, is_file_complete, validate_connection,
    validate_file_bytes_map_view, Validation, ValidationResult,
};
pub use connection_verifier::{
    verification_host, xfilesharing_verify_downloadable_content, ConnectionVerificationInfo,
    DownloadConnectionVerifier, DownloadConnectionVerifierResolver,
    SharedConnectionVerifierResolver, XFileSharingProBasicVerifier,
};

pub use probe::{EmbeddedLinkResult, PlsProbeAction, ProbeIoErrorKind, IP_PATTERN};

pub use headers::{
    is_none_content_encoding, parse_amazon_hash, parse_request_range, parse_x_goog_hash,
    ResponseHeaders,
};

pub use probe_executor::{
    ProbeHttpResponse, ProbeTransport, ProbeTransportError, ReqwestProbeTransport,
};

pub use link_crawler_rule::{
    get_link_crawler_rule, parse_set_cookie_header, register_link_crawler_rule,
    register_link_crawler_rules_from_json, remove_link_crawler_rule,
    update_registered_rule_cookies_from_headers, LinkCrawlerRule, RuleKind, SetCookiePair,
    PROPERTY_LCR_ID,
};

pub use chunk::{
    ChunkError, ChunkRange, ChunkRangeError, ChunkResponseCheck, ChunkValidationOutcome,
};

pub use bytes_map::{BytesMapError, FileBytesMap, FileBytesMapView};

pub use download_executor::{
    get_last_modified_date, DownloadObserver, DownloadRequest, DownloadResponse,
    DownloadResponseHead, DownloadTransport, HandleFreeOutcome, NoopDownloadObserver,
    ReqwestDownloadTransport,
};
pub use download_link_downloadable::{
    check_disk_space_reservation_result, disk_space_reservation_size, hash_infos_from_filename,
    is_checksum_file_name, is_valid_hash_info, parse_checksum_lines_for_file,
    select_best_hash_info, DiskSpaceReservationResult, DownloadLinkDownloadable,
    FinalFileNameContext, PROPERTY_ALLOW_HASHCHECK,
};
pub use download_link_storable::DownloadLinkStorable;

pub use chunk_strategy::{
    ChunkStrategyError, FinishedChunk, MaxJumpContext, MaxJumpStrategy, NextChunk,
};

pub use chunk_worker::{
    chunk_request_with_range, run_http_chunk, ChunkObserver, ChunkRunOutcome, NoopChunkObserver,
    ParallelDownloadTransport,
};

pub use multi_chunk::{run_multi_chunk, MultiChunkConfig, MultiChunkOutcome};

pub use download_session::{
    CaptchaMode, DownloadSession, FilePackageHandle, IfFileExistsAction, SessionController,
    SessionNode, SessionState, StopMark, StopMarkEntry, StopMarkLinkState, StopMarkToggle,
};
pub use download_speed_manager::{
    AverageSpeedMeter, DownloadSpeedManager, ManagedThrottledConnectionHandler, Resolution,
    SpeedMeterInterface, ThrottledConnection,
};
pub use file_path_checker::{
    create_file_path, create_file_path_with_flags, create_folder_path, file_write_check,
    looks_like_too_long_windows_path_or_filename, looks_like_too_long_windows_path_segment,
    BadFilePathException, CheckFlag, PathFailureReason, DEFAULT_FILE_CHECK_FLAGS,
};
pub use ntlm::{
    create_type1_message, ntlm_hash, ntlmv2_response, parse_ntlm_challenge,
    parse_ntlm_challenge_bytes, type1_authorization_header, NtlmChallenge, NtlmClient,
    NtlmV2Response,
};
pub use proxy::{
    classify_reqwest_proxy_error, BanKind, ConnectionBan, FilterList, FilterType, HttpProxy,
    NoProxySelector, ProxyController, ProxyData, ProxyEvent, ProxyEventType, ProxyFailureKind,
    ProxySelector, ProxyType, SelectProxyByUrlHook, SelectedProxy, SelectorBase,
    SingleBasicProxySelector,
};
pub use proxy_info_history::{
    ProxyHistoryCandidate, ProxyInfoHistory, ProxyWaitingSkipReasonContainer,
};

/// 测试临时目录清理：对并行单测/杀毒扫描/网络盘造成的瞬时 ENOTEMPTY、共享冲突重试，
/// 避免仅因清理失败让已通过的单测误报失败。

/// 默认插件注册表：内置 DirectHTTP 兜底插件；专用 hoster 插件可通过 `register` 增补后交由
/// `PluginFinder`/`DownloadSession::get_plugin` 分派（对应上游 `HostPluginController` 列表）。
pub fn builtin_host_plugin_registry() -> HostPluginRegistry {
    let mut registry = HostPluginRegistry::new();
    registry.register(Box::new(DirectHttp::default()));
    registry
}

#[cfg(test)]
pub(crate) fn cleanup_test_dir(dir: &std::path::Path) {
    for _ in 0..20 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    // 最后再尝试一次；仍失败说明目录被外部进程占用，不掩盖测试主体断言结果。
    let _ = std::fs::remove_dir_all(dir);
}
