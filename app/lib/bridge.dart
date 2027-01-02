import 'dart:convert';
import 'dart:ffi';
import 'dart:io';
import 'dart:isolate';

import 'package:ffi/ffi.dart';

typedef _InitC = Int32 Function(Pointer<Utf8>, Pointer<Utf8>);
typedef _InitD = int Function(Pointer<Utf8>, Pointer<Utf8>);
typedef _StrC = Pointer<Utf8> Function();
typedef _StrD = Pointer<Utf8> Function();
typedef _FreeC = Void Function(Pointer<Utf8>);
typedef _FreeD = void Function(Pointer<Utf8>);
typedef _AddC = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, Int32, Pointer<Utf8>, Pointer<Utf8>);
typedef _AddD = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, int, Pointer<Utf8>, Pointer<Utf8>);
typedef _AddQueuedC = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, Int32, Pointer<Utf8>, Pointer<Utf8>, Int64);
typedef _AddQueuedD = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, int, Pointer<Utf8>, Pointer<Utf8>, int);
typedef _IdC = Void Function(Int64);
typedef _IdD = void Function(int);
typedef _CancelC = Void Function(Int64, Int32);
typedef _CancelD = void Function(int, int);
typedef _LimitC = Void Function(Uint64);
typedef _LimitD = void Function(int);
typedef _I64C = Void Function(Int64);
typedef _I64D = void Function(int);
typedef _AutoSetC = Pointer<Utf8> Function(Int32);
typedef _AutoSetD = Pointer<Utf8> Function(int);
typedef _Str1C = Pointer<Utf8> Function(Pointer<Utf8>);
typedef _Str1D = Pointer<Utf8> Function(Pointer<Utf8>);
typedef _Str2C = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>);
typedef _Str2D = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>);
typedef _YunxAddC = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, Int32, Pointer<Utf8>);
typedef _YunxAddD = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, int, Pointer<Utf8>);
typedef _Str3C = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>);
typedef _Str3D = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>);
typedef _Str4C = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>);
typedef _Str4D = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>);
typedef _IdPtrC = Pointer<Utf8> Function(Int64);
typedef _IdPtrD = Pointer<Utf8> Function(int);
typedef _IdStrC = Pointer<Utf8> Function(Int64, Pointer<Utf8>);
typedef _IdStrD = Pointer<Utf8> Function(int, Pointer<Utf8>);
typedef _IdStr2C = Pointer<Utf8> Function(Int64, Pointer<Utf8>, Pointer<Utf8>);
typedef _IdStr2D = Pointer<Utf8> Function(int, Pointer<Utf8>, Pointer<Utf8>);
typedef _Int0C = Int32 Function();
typedef _Int0D = int Function();
typedef _M3u8AddC = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, Int32, Pointer<Utf8>);
typedef _M3u8AddD = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, int, Pointer<Utf8>);
typedef _M3u8AddQueuedC = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, Int32, Pointer<Utf8>, Int64);
typedef _M3u8AddQueuedD = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, int, Pointer<Utf8>, int);
typedef _XdmAddC = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, Int32, Pointer<Utf8>, Pointer<Utf8>);
typedef _XdmAddD = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, int, Pointer<Utf8>, Pointer<Utf8>);
typedef _XdmAddQueuedC = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, Int32, Pointer<Utf8>, Pointer<Utf8>, Int64);
typedef _XdmAddQueuedD = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Pointer<Utf8>, int, Pointer<Utf8>, Pointer<Utf8>, int);
typedef _StrIntC = Pointer<Utf8> Function(Pointer<Utf8>, Int32);
typedef _StrIntD = Pointer<Utf8> Function(Pointer<Utf8>, int);
typedef _Str2IntC = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Int32);
typedef _Str2IntD = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, int);
typedef _RegionC = Int32 Function(Int32);
typedef _RegionD = int Function(int);
typedef _RegionClearC = Int32 Function();
typedef _RegionClearD = int Function();

class TaskItem {
  final int id;
  final String url;
  final String dir;
  final String name;
  final int conns;
  final String kind;
  final String engine;
  final String engineTaskId;
  final int total;
  final int done;
  final int speed;
  final int eta;
  final String status;
  final int statusCode;
  final String error;
  final bool hasOptions;
  final List<SegmentItem> segments;

  const TaskItem({
    required this.id, required this.url, required this.dir, required this.name,
    required this.conns, required this.kind, required this.engine, this.engineTaskId = '',
    required this.total, required this.done,
    required this.speed, required this.eta, required this.status,
    required this.statusCode, required this.error, required this.hasOptions,
    required this.segments,
  });

  double get progress => total <= 0 ? 0 : (done / total).clamp(0.0, 1.0);
  bool get running => statusCode == 1;

  /// 只比较界面会渲染的字段，轮询拿到完全相同的快照时可跳过 setState。
  bool sameAs(TaskItem o) {
    if (identical(this, o)) return true;
    if (id != o.id ||
        name != o.name ||
        engineTaskId != o.engineTaskId ||
        total != o.total ||
        done != o.done ||
        speed != o.speed ||
        eta != o.eta ||
        statusCode != o.statusCode ||
        status != o.status ||
        error != o.error ||
        hasOptions != o.hasOptions ||
        segments.length != o.segments.length) {
      return false;
    }
    for (var i = 0; i < segments.length; i++) {
      final a = segments[i];
      final b = o.segments[i];
      if (a.start != b.start ||
          a.end != b.end ||
          a.written != b.written ||
          a.done != b.done) {
        return false;
      }
    }
    return true;
  }
  bool get paused => statusCode == 2;
  bool get doneAll => statusCode == 3;

  factory TaskItem.fromJson(Map<String, dynamic> j) => TaskItem(
        id: (j['id'] as num?)?.toInt() ?? 0,
        url: j['url'] as String? ?? '',
        dir: j['dir'] as String? ?? '',
        name: j['name'] as String? ?? '',
        conns: (j['conns'] as num?)?.toInt() ?? 8,
        kind: j['kind'] as String? ?? 'http',
        engine: j['engine'] as String? ?? 'builtin',
        engineTaskId: j['engineTaskId'] as String? ?? '',
        total: (j['total'] as num?)?.toInt() ?? 0,
        done: (j['done'] as num?)?.toInt() ?? 0,
        speed: (j['speed'] as num?)?.toInt() ?? 0,
        eta: (j['eta'] as num?)?.toInt() ?? 0,
        status: j['status'] as String? ?? '',
        statusCode: (j['statusCode'] as num?)?.toInt() ?? 0,
        error: j['error'] as String? ?? '',
        hasOptions: j['hasOptions'] as bool? ?? false,
        segments: ((j['segments'] as List?) ?? [])
            .map((e) => SegmentItem.fromJson(e as Map<String, dynamic>))
            .toList(),
      );
}

class SegmentItem {
  final int start;
  final int end;
  final int written;
  final bool done;
  const SegmentItem({required this.start, required this.end, required this.written, required this.done});
  factory SegmentItem.fromJson(Map<String, dynamic> j) => SegmentItem(
        start: (j['start'] as num?)?.toInt() ?? 0,
        end: (j['end'] as num?)?.toInt() ?? 0,
        written: (j['written'] as num?)?.toInt() ?? 0,
        done: j['done'] as bool? ?? false,
      );
}

class QueueInfo {
  final int id;
  final String name;
  final int maxConcurrent;
  final List<int> queueItems;
  final bool isActive;
  final List<int> active;
  final bool stopQueueOnEmpty;
  final bool booted;
  final Map<String, dynamic> scheduledTimes;
  final int nextStartMs;
  final int nextStopMs;

  const QueueInfo({
    required this.id,
    required this.name,
    required this.maxConcurrent,
    required this.queueItems,
    required this.isActive,
    required this.active,
    required this.stopQueueOnEmpty,
    required this.booted,
    required this.scheduledTimes,
    required this.nextStartMs,
    required this.nextStopMs,
  });

  bool get isMain => id == 0;
  bool get unlimited => maxConcurrent >= 1000000;
  List<String> get daysOfWeek =>
      ((scheduledTimes['daysOfWeek'] as List?) ?? const [])
          .map((e) => e.toString())
          .toList();
  String get startTime => scheduledTimes['startTime']?.toString() ?? '02:30:00';
  String get endTime => scheduledTimes['endTime']?.toString() ?? '07:30:00';
  bool get enabledStartTime => scheduledTimes['enabledStartTime'] == true;
  bool get enabledEndTime => scheduledTimes['enabledEndTime'] == true;

  factory QueueInfo.fromJson(Map<String, dynamic> j) => QueueInfo(
        id: (j['id'] as num?)?.toInt() ?? 0,
        name: j['name'] as String? ?? '',
        maxConcurrent: (j['maxConcurrent'] as num?)?.toInt() ?? 2,
        queueItems: ((j['queueItems'] as List?) ?? const [])
            .map((e) => (e as num).toInt())
            .toList(),
        isActive: j['isActive'] == true,
        active: ((j['active'] as List?) ?? const [])
            .map((e) => (e as num).toInt())
            .toList(),
        stopQueueOnEmpty: j['stopQueueOnEmpty'] == true,
        booted: j['booted'] == true,
        scheduledTimes: (j['scheduledTimes'] is Map)
            ? (j['scheduledTimes'] as Map).cast<String, dynamic>()
            : <String, dynamic>{},
        nextStartMs: (j['nextStartMs'] as num?)?.toInt() ?? 0,
        nextStopMs: (j['nextStopMs'] as num?)?.toInt() ?? 0,
      );
}

class QueueEventInfo {
  final String type;
  final int queueId;
  final bool wasActive;

  const QueueEventInfo({
    required this.type,
    required this.queueId,
    required this.wasActive,
  });

  bool get startTimeReached => type == 'onQueueStartTimeReached';
  bool get endTimeReached => type == 'queueEndTimeReached';
  bool get becameEmpty => type == 'onQueueBecomesEmpty';

  factory QueueEventInfo.fromJson(Map<String, dynamic> j) => QueueEventInfo(
        type: j['type'] as String? ?? '',
        queueId: (j['queueId'] as num?)?.toInt() ?? 0,
        wasActive: j['wasActive'] == true,
      );
}

class QwBridge {
  QwBridge._();
  static final QwBridge instance = QwBridge._();
  DynamicLibrary? _lib;
  bool ready = false;

  _InitD? _init;
  _StrD? _list;
  _AddD? _add;
  _AddQueuedD? _addQueued;
  _IdD? _start;
  _IdD? _pause;
  _IdD? _resume;
  _CancelD? _cancel;
  _IdD? _remove;
  _IdStrD? _relinkTask;
  _IdStrD? _checksumStart;
  _IdPtrD? _checksumCancel;
  _IdPtrD? _checksumStatus;
  _LimitD? _limit;
  _I64D? _maxConcurrentDownloads;
  _StrD? _clipboard;
  _FreeD? _free;
  _StrD? _version;
  _StrD? _engines;
  _StrD? _autostartGet;
  _AutoSetD? _autostartSet;
  _StrD? _passwordState;
  _Str1D? _passwordSet;
  _Str1D? _passwordVerify;
  _StrD? _passwordClear;
  _Str2D? _checkUpdate;
  _Str2D? _downloadUpdate;
  _StrD? _autoupdateGet;
  _AutoSetD? _autoupdateSet;
  _StrD? _m3u8ConfigGet;
  _Str1D? _m3u8ConfigSet;
  _StrD? _parserChainConfigGet;
  _Str1D? _parserChainConfigSet;
  _StrD? _identityPresetsGet;
  _Str1D? _identityPresetsSet;
  _StrD? _headersPresetsGet;
  _Str1D? _headersPresetsSet;
  _StrD? _generalConfigGet;
  _Str1D? _generalConfigSet;
  _StrD? _categoryConfigGet;
  _Str1D? _categoryConfigSet;
  _StrD? _biliConfigGet;
  _Str1D? _biliConfigSet;
  _StrD? _btConfigGet;
  _Str1D? _btConfigSet;
  _StrD? _ed2kConfigGet;
  _Str1D? _ed2kConfigSet;
  _StrD? _ytDlpConfigGet;
  _Str1D? _ytDlpConfigSet;
  _Str1D? _ytDlpInspectStart;
  _StrD? _ytDlpInspectPoll;
  _StrD? _m3u8RuntimeStatus;
  _StrD? _m3u8Install;
  _StrD? _m3u8InstallStatus;
  _StrD? _ffmpegConfigGet;
  _Str1D? _ffmpegConfigSet;
  _StrD? _ffmpegRuntimeStatus;
  _StrD? _jdFfmpegSetupGet;
  _Str1D? _jdFfmpegSetupSet;
  _StrD? _motrixSettingsGet;
  _Str1D? _motrixSettingsSet;
  _StrD? _motrixTrackerSettingsGet;
  _Str1D? _motrixTrackerSettingsSet;
  _StrD? _motrixTrackerStateGet;
  _StrD? _motrixTrackerSyncNow;
  _StrD? _motrixTrackerRecover;
  _IdPtrD? _motrixTaskTrackerStateGet;
  _IdStrD? _motrixTaskTrackerPlan;
  _IdStr2D? _motrixTaskTrackerApply;
  _IdStr2D? _motrixTaskTrackerEdit;
  _IdPtrD? _xdmPreviewLink;
  _IdD? _xdmPreviewClose;
  _Int0D? _xdmPreviewServerPort;
  _StrD? _ffmpegInstall;
  _StrD? _ffmpegInstallStatus;
  _Str3D? _m3u8InspectStart;
  _StrD? _m3u8InspectPoll;
  _M3u8AddD? _m3u8AddTask;
  _M3u8AddQueuedD? _m3u8AddTaskQueued;
  _IdPtrD? _m3u8TaskInspectStart;
  _IdPtrD? _m3u8TaskOptionsGet;
  _IdStrD? _m3u8TaskOptionsSet;
  _Str3D? _biliInspectStart;
  _StrD? _biliInspectPoll;
  _IdPtrD? _biliTaskInspectStart;
  _IdPtrD? _biliTaskOptionsGet;
  _IdStrD? _biliTaskOptionsSet;
  _StrD? _queueList;
  _StrD? _queueTakeEvents;
  _Str1D? _queueAdd;
  _IdPtrD? _queueDelete;
  _IdPtrD? _queueStart;
  _IdPtrD? _queueStop;
  _IdStrD? _queueUpdate;
  // 云析（YunX）合入绑定
  _StrC? _yunxCatalog;
  _Str1D? _yunxDetect;
  _Str1D? _yunxParse;
  _YunxAddD? _yunxAddDownload;
  _Str3D? _yunxHistoryList;
  _Str1D? _yunxHistoryDelete;
  _StrD? _yunxHistoryClear;
  _StrD? _yunxBookmarksList;
  _Str1D? _yunxBookmarkSave;
  _IdStrD? _yunxBookmarkTogglePin;
  _IdPtrD? _yunxBookmarkDelete;
  _Str1D? _yunxAccountsList;
  _Str1D? _yunxAccountSave;
  _Str1D? _yunxAccountRemove;
  _Str1D? _yunxAccountSetPrimary;
  _Str1D? _yunxNormalizeName;
  _Str1D? _yunxSanitizeName;
  _Str4D? _yunxDownloadHeaders;
  _Str4D? _yunxNamingPreview;
  _Str1D? _xdmInspectStart;
  _StrD? _xdmInspectPoll;
  _XdmAddD? _xdmAddTask;
  _XdmAddQueuedD? _xdmAddTaskQueued;
  _StrD? _idmConfigGet;
  _Str1D? _idmConfigSet;
  _StrD? _idmCompatInfo;
  _XdmAddD? _idmAddTask;
  _XdmAddQueuedD? _idmAddTaskQueued;
  _Str1D? _idmCliPreview;
  _Str1D? _idmCli;
  _Str1D? _idmBrowserMessage;
  _Str1D? _idmBrowserParse;
  _StrIntD? _idmPageLinks;
  _StrIntD? _idmClipboardScan;
  _StrD? _idmClipboardReset;
  _Str1D? _idmEf2Parse;
  _Str2IntD? _idmEf2Import;
  _Str2IntD? _idmEf2ImportFile;
  _Str1D? _idmEf2Export;
  _Str2D? _idmEf2ExportFile;

  void _bind(DynamicLibrary lib) {
    _init = lib.lookupFunction<_InitC, _InitD>('qw_init');
    _list = lib.lookupFunction<_StrC, _StrD>('qw_list_tasks');
    _add = lib.lookupFunction<_AddC, _AddD>('qw_add_task');
    _addQueued = lib.lookupFunction<_AddQueuedC, _AddQueuedD>('qw_add_task_queued');
    _start = lib.lookupFunction<_IdC, _IdD>('qw_start_task');
    _pause = lib.lookupFunction<_IdC, _IdD>('qw_pause_task');
    _resume = lib.lookupFunction<_IdC, _IdD>('qw_resume_task');
    _cancel = lib.lookupFunction<_CancelC, _CancelD>('qw_cancel_task');
    _remove = lib.lookupFunction<_IdC, _IdD>('qw_remove_task');
    _relinkTask = lib.lookupFunction<_IdStrC, _IdStrD>('qw_relink_task');
    _checksumStart = lib.lookupFunction<_IdStrC, _IdStrD>('qw_ghost_task_checksum_start');
    _checksumCancel = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_ghost_task_checksum_cancel');
    _checksumStatus = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_ghost_task_checksum_status');
    _limit = lib.lookupFunction<_LimitC, _LimitD>('qw_set_speed_limit');
    _maxConcurrentDownloads = lib.lookupFunction<_I64C, _I64D>('qw_set_max_concurrent_downloads');
    _clipboard = lib.lookupFunction<_StrC, _StrD>('qw_clipboard_text');
    _free = lib.lookupFunction<_FreeC, _FreeD>('qw_free_string');
    _version = lib.lookupFunction<_StrC, _StrD>('qw_version');
    _engines = lib.lookupFunction<_StrC, _StrD>('qw_engines');
    _autostartGet = lib.lookupFunction<_StrC, _StrD>('qw_autostart_get');
    _autostartSet = lib.lookupFunction<_AutoSetC, _AutoSetD>('qw_autostart_set');
    _passwordState = lib.lookupFunction<_StrC, _StrD>('qw_password_state');
    _passwordSet = lib.lookupFunction<_Str1C, _Str1D>('qw_password_set');
    _passwordVerify = lib.lookupFunction<_Str1C, _Str1D>('qw_password_verify');
    _passwordClear = lib.lookupFunction<_StrC, _StrD>('qw_password_clear');
    _checkUpdate = lib.lookupFunction<_Str2C, _Str2D>('qw_check_update');
    _downloadUpdate = lib.lookupFunction<_Str2C, _Str2D>('qw_download_update');
    _autoupdateGet = lib.lookupFunction<_StrC, _StrD>('qw_autoupdate_get');
    _autoupdateSet = lib.lookupFunction<_AutoSetC, _AutoSetD>('qw_autoupdate_set');
    _m3u8ConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_m3u8_config_get');
    _m3u8ConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_m3u8_config_set');
    _parserChainConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_parser_chain_config_get');
    _parserChainConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_parser_chain_config_set');
    _identityPresetsGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_identity_presets_get');
    _identityPresetsSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_identity_presets_set');
    _headersPresetsGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_headers_presets_get');
    _headersPresetsSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_headers_presets_set');
    _generalConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_general_config_get');
    _generalConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_general_config_set');
    _categoryConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_category_config_get');
    _categoryConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_category_config_set');
    _biliConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_bili_config_get');
    _biliConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_bili_config_set');
    _btConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_bittorrent_config_get');
    _btConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_bittorrent_config_set');
    _ed2kConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_ed2k_config_get');
    _ed2kConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_ed2k_config_set');
    _ytDlpConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_yt_dlp_config_get');
    _ytDlpConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_yt_dlp_config_set');
    _ytDlpInspectStart = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_ytdlp_inspect_start');
    _ytDlpInspectPoll = lib.lookupFunction<_StrC, _StrD>('qw_ghost_ytdlp_inspect_poll');
    _m3u8RuntimeStatus = lib.lookupFunction<_StrC, _StrD>('qw_ghost_m3u8_runtime_status');
    _m3u8Install = lib.lookupFunction<_StrC, _StrD>('qw_ghost_m3u8_install');
    _m3u8InstallStatus = lib.lookupFunction<_StrC, _StrD>('qw_ghost_m3u8_install_status');
    _ffmpegConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_ghost_ffmpeg_config_get');
    _ffmpegConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_ghost_ffmpeg_config_set');
    _ffmpegRuntimeStatus = lib.lookupFunction<_StrC, _StrD>('qw_ghost_ffmpeg_runtime_status');
    _jdFfmpegSetupGet = lib.lookupFunction<_StrC, _StrD>('qw_jdownloader_ffmpeg_setup_get');
    _jdFfmpegSetupSet = lib.lookupFunction<_Str1C, _Str1D>('qw_jdownloader_ffmpeg_setup_set');
    _motrixSettingsGet = lib.lookupFunction<_StrC, _StrD>('qw_motrix_settings_get');
    _motrixSettingsSet = lib.lookupFunction<_Str1C, _Str1D>('qw_motrix_settings_set');
    _motrixTrackerSettingsGet = lib.lookupFunction<_StrC, _StrD>('qw_motrix_tracker_settings_get');
    _motrixTrackerSettingsSet = lib.lookupFunction<_Str1C, _Str1D>('qw_motrix_tracker_settings_set');
    _motrixTrackerStateGet = lib.lookupFunction<_StrC, _StrD>('qw_motrix_tracker_state_get');
    _motrixTrackerSyncNow = lib.lookupFunction<_StrC, _StrD>('qw_motrix_tracker_sync_now');
    _motrixTrackerRecover = lib.lookupFunction<_StrC, _StrD>('qw_motrix_tracker_recover');
    _motrixTaskTrackerStateGet = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_motrix_task_tracker_state_get');
    _motrixTaskTrackerPlan = lib.lookupFunction<_IdStrC, _IdStrD>('qw_motrix_task_tracker_plan');
    _motrixTaskTrackerApply = lib.lookupFunction<_IdStr2C, _IdStr2D>('qw_motrix_task_tracker_apply');
    _motrixTaskTrackerEdit = lib.lookupFunction<_IdStr2C, _IdStr2D>('qw_motrix_task_tracker_edit');
    _xdmPreviewLink = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_xdm_preview_link');
    _xdmPreviewClose = lib.lookupFunction<_IdC, _IdD>('qw_xdm_preview_close');
    _xdmPreviewServerPort = lib.lookupFunction<_Int0C, _Int0D>('qw_xdm_preview_server_port');
    _ffmpegInstall = lib.lookupFunction<_StrC, _StrD>('qw_ghost_ffmpeg_install');
    _ffmpegInstallStatus = lib.lookupFunction<_StrC, _StrD>('qw_ghost_ffmpeg_install_status');
    _m3u8InspectStart = lib.lookupFunction<_Str3C, _Str3D>('qw_ghost_m3u8_inspect_start');
    _m3u8InspectPoll = lib.lookupFunction<_StrC, _StrD>('qw_ghost_m3u8_inspect_poll');
    _m3u8AddTask = lib.lookupFunction<_M3u8AddC, _M3u8AddD>('qw_add_ghost_m3u8_task');
    _m3u8AddTaskQueued = lib.lookupFunction<_M3u8AddQueuedC, _M3u8AddQueuedD>('qw_add_ghost_m3u8_task_queued');
    _m3u8TaskInspectStart = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_ghost_m3u8_task_inspect_start');
    _m3u8TaskOptionsGet = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_ghost_m3u8_task_options_get');
    _m3u8TaskOptionsSet = lib.lookupFunction<_IdStrC, _IdStrD>('qw_ghost_m3u8_task_options_set');
    _biliInspectStart = lib.lookupFunction<_Str3C, _Str3D>('qw_ghost_bili_inspect_start');
    _biliInspectPoll = lib.lookupFunction<_StrC, _StrD>('qw_ghost_bili_inspect_poll');
    _biliTaskInspectStart = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_ghost_bili_task_inspect_start');
    _biliTaskOptionsGet = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_ghost_bili_task_options_get');
    _biliTaskOptionsSet = lib.lookupFunction<_IdStrC, _IdStrD>('qw_ghost_bili_task_options_set');
    _queueList = lib.lookupFunction<_StrC, _StrD>('qw_queue_list');
    _queueTakeEvents = lib.lookupFunction<_StrC, _StrD>('qw_queue_take_events');
    _queueAdd = lib.lookupFunction<_Str1C, _Str1D>('qw_queue_add');
    _queueDelete = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_queue_delete');
    _queueStart = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_queue_start');
    _queueStop = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_queue_stop');
    _queueUpdate = lib.lookupFunction<_IdStrC, _IdStrD>('qw_queue_update');
    _xdmInspectStart = lib.lookupFunction<_Str1C, _Str1D>('qw_xdm_stream_inspect_start');
    _xdmInspectPoll = lib.lookupFunction<_StrC, _StrD>('qw_xdm_stream_inspect_poll');
    _xdmAddTask = lib.lookupFunction<_XdmAddC, _XdmAddD>('qw_add_xdm_task');
    _xdmAddTaskQueued = lib.lookupFunction<_XdmAddQueuedC, _XdmAddQueuedD>('qw_add_xdm_task_queued');
    _idmConfigGet = lib.lookupFunction<_StrC, _StrD>('qw_idm_config_get');
    _idmConfigSet = lib.lookupFunction<_Str1C, _Str1D>('qw_idm_config_set');
    _idmCompatInfo = lib.lookupFunction<_StrC, _StrD>('qw_idm_compat_info');
    _idmAddTask = lib.lookupFunction<_XdmAddC, _XdmAddD>('qw_idm_add_task');
    _idmAddTaskQueued = lib.lookupFunction<_XdmAddQueuedC, _XdmAddQueuedD>('qw_idm_add_task_queued');
    _idmCliPreview = lib.lookupFunction<_Str1C, _Str1D>('qw_idm_cli_preview');
    _idmCli = lib.lookupFunction<_Str1C, _Str1D>('qw_idm_cli');
    _idmBrowserMessage = lib.lookupFunction<_Str1C, _Str1D>('qw_idm_browser_message');
    _idmBrowserParse = lib.lookupFunction<_Str1C, _Str1D>('qw_idm_browser_parse');
    _idmPageLinks = lib.lookupFunction<_StrIntC, _StrIntD>('qw_idm_page_links');
    _idmClipboardScan = lib.lookupFunction<_StrIntC, _StrIntD>('qw_idm_clipboard_scan');
    _idmClipboardReset = lib.lookupFunction<_StrC, _StrD>('qw_idm_clipboard_reset');
    _idmEf2Parse = lib.lookupFunction<_Str1C, _Str1D>('qw_idm_ef2_parse');
    _idmEf2Import = lib.lookupFunction<_Str2IntC, _Str2IntD>('qw_idm_ef2_import');
    _idmEf2ImportFile = lib.lookupFunction<_Str2IntC, _Str2IntD>('qw_idm_ef2_import_file');
    _idmEf2Export = lib.lookupFunction<_Str1C, _Str1D>('qw_idm_ef2_export');
    _idmEf2ExportFile = lib.lookupFunction<_Str2C, _Str2D>('qw_idm_ef2_export_file');
    _yunxCatalog = lib.lookupFunction<_StrC, _StrD>('qw_yunx_catalog');
    _yunxDetect = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_detect');
    _yunxParse = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_parse');
    _yunxAddDownload = lib.lookupFunction<_YunxAddC, _YunxAddD>('qw_yunx_add_download');
    _yunxHistoryList = lib.lookupFunction<_Str3C, _Str3D>('qw_yunx_history_list');
    _yunxHistoryDelete = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_history_delete');
    _yunxHistoryClear = lib.lookupFunction<_StrC, _StrD>('qw_yunx_history_clear');
    _yunxBookmarksList = lib.lookupFunction<_StrC, _StrD>('qw_yunx_bookmarks_list');
    _yunxBookmarkSave = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_bookmark_save');
    _yunxBookmarkTogglePin = lib.lookupFunction<_IdStrC, _IdStrD>('qw_yunx_bookmark_toggle_pin');
    _yunxBookmarkDelete = lib.lookupFunction<_IdPtrC, _IdPtrD>('qw_yunx_bookmark_delete');
    _yunxAccountsList = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_accounts_list');
    _yunxAccountSave = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_account_save');
    _yunxAccountRemove = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_account_remove');
    _yunxAccountSetPrimary = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_account_set_primary');
    _yunxNormalizeName = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_normalize_name');
    _yunxSanitizeName = lib.lookupFunction<_Str1C, _Str1D>('qw_yunx_sanitize_name');
    _yunxDownloadHeaders = lib.lookupFunction<_Str4C, _Str4D>('qw_yunx_download_headers');
    _yunxNamingPreview = lib.lookupFunction<_Str4C, _Str4D>('qw_yunx_naming_preview');
  }

  String _take(Pointer<Utf8> p) {
    if (p == nullptr) return '';
    final s = p.toDartString();
    try { _free?.call(p); } catch (_) {}
    return s;
  }

  bool open() {
    if (ready) return true;
    try {
      final exeDir = File(Platform.resolvedExecutable).parent.path;
      final name = Platform.isWindows ? 'qwget_core.dll' : 'libqwget_core.so';
      final local = File('$exeDir${Platform.pathSeparator}$name');
      _lib = local.existsSync() ? DynamicLibrary.open(local.path) : DynamicLibrary.open(name);
      _bind(_lib!);
      ready = true;
      return true;
    } catch (_) {
      ready = false;
      return false;
    }
  }

  /// 把当前进程的主窗口裁成 34px HWND region。只在 Windows 生效。
  int roundWindow(int radius) {
    if (!open()) return -1;
    try {
      final f = _lib!.lookupFunction<_RegionC, _RegionD>('round_window');
      return f(radius);
    } catch (_) {
      return -1;
    }
  }

  /// 最大化/全屏时恢复矩形窗口区域。
  int clearWindowRegion() {
    if (!open()) return -1;
    try {
      final f = _lib!.lookupFunction<_RegionClearC, _RegionClearD>('clear_window_region');
      return f();
    } catch (_) {
      return -1;
    }
  }

  int init(String dbPath, String downloadDir) {
    if (!open()) return -1;
    final a = dbPath.toNativeUtf8();
    final b = downloadDir.toNativeUtf8();
    try { return _init!(a, b); } finally { malloc.free(a); malloc.free(b); }
  }

  List<TaskItem> list() {
    if (!open()) return [];
    try {
      final raw = _take(_list!());
      final data = jsonDecode(raw);
      if (data is! List) return [];
      return data.map((e) => TaskItem.fromJson(e as Map<String, dynamic>)).toList();
    } catch (_) { return []; }
  }

  int add({required String url, required String dir, required String name, required int conns, String kind = 'http', String engine = 'builtin'}) {
    if (!open()) return 0;
    final u = url.toNativeUtf8(); final d = dir.toNativeUtf8(); final n = name.toNativeUtf8(); final k = kind.toNativeUtf8(); final e = engine.toNativeUtf8();
    try {
      final raw = _take(_add!(u, d, n, conns, k, e));
      final j = jsonDecode(raw) as Map<String, dynamic>;
      return (j['id'] as num?)?.toInt() ?? 0;
    } catch (_) { return 0; } finally {
      malloc.free(u); malloc.free(d); malloc.free(n); malloc.free(k); malloc.free(e);
    }
  }

  Map<String, dynamic> addQueued({
    required String url,
    required String dir,
    required String name,
    required int conns,
    required int queueId,
    String kind = 'http',
    String engine = 'builtin',
  }) {
    if (!open() || _addQueued == null) return {'ok': false, 'error': '未初始化'};
    final u = url.toNativeUtf8(); final d = dir.toNativeUtf8(); final n = name.toNativeUtf8();
    final k = kind.toNativeUtf8(); final e = engine.toNativeUtf8();
    try {
      final raw = _take(_addQueued!(u, d, n, conns, k, e, queueId));
      final j = jsonDecode(raw);
      return j is Map<String, dynamic> ? j : {'ok': false, 'error': '返回格式错误'};
    } catch (_) {
      return {'ok': false, 'error': '创建队列任务失败'};
    } finally {
      malloc.free(u); malloc.free(d); malloc.free(n); malloc.free(k); malloc.free(e);
    }
  }

  void start(int id) { if (open()) _start!(id); }
  void pause(int id) { if (open()) _pause!(id); }

  Map<String, dynamic> relinkTask(int id, String url) {
    if (!open() || _relinkTask == null) return {'success': false, 'message': '未初始化'};
    final u = url.toNativeUtf8();
    try {
      return _json(_relinkTask!(id, u));
    } finally {
      malloc.free(u);
    }
  }

  /// 换链需要探测新地址，放到后台 isolate 里执行，避免阻塞界面。
  Future<Map<String, dynamic>> relinkTaskAsync(int id, String url) =>
      Isolate.run(() => QwBridge.instance.relinkTask(id, url));
  void resume(int id) { if (open()) _resume!(id); }
  void cancel(int id, bool deleteFile) { if (open()) _cancel!(id, deleteFile ? 1 : 0); }
  void remove(int id) { if (open()) _remove!(id); }
  void setLimit(int kbps) { if (open()) _limit!(kbps); }
  void setMaxConcurrentDownloads(int value) { if (open()) _maxConcurrentDownloads!(value); }
  String clipboard() => open() ? _take(_clipboard!()) : '';
  String enginesJson() => _engines == null ? '' : _take(_engines!());

  bool autostartGet() {
    if (!open() || _autostartGet == null) return false;
    try {
      final j = jsonDecode(_take(_autostartGet!())) as Map<String, dynamic>;
      return j['enabled'] == true;
    } catch (_) {
      return false;
    }
  }

  bool autostartSet(bool on) {
    if (!open() || _autostartSet == null) return false;
    try {
      final j = jsonDecode(_take(_autostartSet!(on ? 1 : 0))) as Map<String, dynamic>;
      return j['success'] == true;
    } catch (_) {
      return false;
    }
  }

  Map<String, dynamic> _json(Pointer<Utf8> p) {
    try {
      final v = jsonDecode(_take(p));
      if (v is Map<String, dynamic>) return v;
    } catch (_) {}
    return {'success': false};
  }

  Map<String, dynamic> passwordState() => open() && _passwordState != null ? _json(_passwordState!()) : {'success': false};
  Map<String, dynamic> passwordClear() => open() && _passwordClear != null ? _json(_passwordClear!()) : {'success': false};

  Map<String, dynamic> passwordSet(String pwd) {
    if (!open() || _passwordSet == null) return {'success': false};
    final a = pwd.toNativeUtf8();
    try { return _json(_passwordSet!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> passwordVerify(String pwd) {
    if (!open() || _passwordVerify == null) return {'success': false};
    final a = pwd.toNativeUtf8();
    try { return _json(_passwordVerify!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> checkUpdate(String repo, String current) {
    if (!open() || _checkUpdate == null) return {'success': false};
    final a = repo.toNativeUtf8();
    final b = current.toNativeUtf8();
    try { return _json(_checkUpdate!(a, b)); } finally { malloc.free(a); malloc.free(b); }
  }

  Map<String, dynamic> downloadUpdate(String url, String dst) {
    if (!open() || _downloadUpdate == null) return {'success': false};
    final a = url.toNativeUtf8();
    final b = dst.toNativeUtf8();
    try { return _json(_downloadUpdate!(a, b)); } finally { malloc.free(a); malloc.free(b); }
  }

  bool autoupdateGet() {
    if (!open() || _autoupdateGet == null) return true;
    try {
      final j = jsonDecode(_take(_autoupdateGet!())) as Map<String, dynamic>;
      return (j['data'] as Map?)?['enabled'] != false;
    } catch (_) {
      return true;
    }
  }

  bool autoupdateSet(bool on) {
    if (!open() || _autoupdateSet == null) return false;
    try {
      final j = jsonDecode(_take(_autoupdateSet!(on ? 1 : 0))) as Map<String, dynamic>;
      return j['success'] == true;
    } catch (_) {
      return false;
    }
  }

  Map<String, dynamic> m3u8ConfigGet() =>
      open() && _m3u8ConfigGet != null ? _json(_m3u8ConfigGet!()) : {'success': false};

  Map<String, dynamic> m3u8ConfigSet(Map<String, dynamic> config) {
    if (!open() || _m3u8ConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_m3u8ConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> parserChainConfigGet() =>
      open() && _parserChainConfigGet != null ? _json(_parserChainConfigGet!()) : {'success': false};

  Map<String, dynamic> parserChainConfigSet(Map<String, dynamic> config) {
    if (!open() || _parserChainConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_parserChainConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> identityPresetsGet() =>
      open() && _identityPresetsGet != null ? _json(_identityPresetsGet!()) : {'success': false};

  Map<String, dynamic> identityPresetsSet(List<Map<String, dynamic>> presets) {
    if (!open() || _identityPresetsSet == null) return {'success': false};
    final a = jsonEncode(presets).toNativeUtf8();
    try {
      return _json(_identityPresetsSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> generalConfigGet() =>
      open() && _generalConfigGet != null ? _json(_generalConfigGet!()) : {'success': false};

  Map<String, dynamic> generalConfigSet(Map<String, dynamic> config) {
    if (!open() || _generalConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_generalConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> checksumStart(int id, String algorithm) {
    if (!open() || _checksumStart == null) return {'success': false};
    final a = algorithm.toNativeUtf8();
    try {
      return _json(_checksumStart!(id, a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> checksumCancel(int id) =>
      open() && _checksumCancel != null ? _json(_checksumCancel!(id)) : {'success': false};

  Map<String, dynamic> checksumStatus(int id) =>
      open() && _checksumStatus != null ? _json(_checksumStatus!(id)) : {'success': false};

  Map<String, dynamic> categoryConfigGet() =>
      open() && _categoryConfigGet != null ? _json(_categoryConfigGet!()) : {'success': false};

  Map<String, dynamic> categoryConfigSet(Map<String, dynamic> config) {
    if (!open() || _categoryConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_categoryConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> biliConfigGet() =>
      open() && _biliConfigGet != null ? _json(_biliConfigGet!()) : {'success': false};

  Map<String, dynamic> biliConfigSet(Map<String, dynamic> config) {
    if (!open() || _biliConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_biliConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> bittorrentConfigGet() =>
      open() && _btConfigGet != null ? _json(_btConfigGet!()) : {'success': false};

  Map<String, dynamic> bittorrentConfigSet(Map<String, dynamic> config) {
    if (!open() || _btConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_btConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> ed2kConfigGet() =>
      open() && _ed2kConfigGet != null ? _json(_ed2kConfigGet!()) : {'success': false};

  Map<String, dynamic> ed2kConfigSet(Map<String, dynamic> config) {
    if (!open() || _ed2kConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_ed2kConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> ytDlpConfigGet() =>
      open() && _ytDlpConfigGet != null ? _json(_ytDlpConfigGet!()) : {'success': false};

  Map<String, dynamic> ytDlpConfigSet(Map<String, dynamic> config) {
    if (!open() || _ytDlpConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_ytDlpConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> ytDlpInspectStart(String url) {
    if (!open() || _ytDlpInspectStart == null) return {'success': false};
    final u = url.toNativeUtf8();
    try {
      return _json(_ytDlpInspectStart!(u));
    } finally {
      malloc.free(u);
    }
  }

  Map<String, dynamic> ytDlpInspectPoll() =>
      open() && _ytDlpInspectPoll != null ? _json(_ytDlpInspectPoll!()) : {'success': false};

  Map<String, dynamic> addGhostYtDlpTask({
    required String url,
    required String dir,
    required String name,
    required int conns,
    required Map<String, dynamic> options,
    int? queueId,
  }) {
    return addGhostM3u8Task(
      url: url,
      dir: dir,
      name: name,
      conns: conns,
      options: {'ytdlp': options},
      queueId: queueId,
    );
  }

  Map<String, dynamic> headersPresetsGet() =>
      open() && _headersPresetsGet != null ? _json(_headersPresetsGet!()) : {'success': false};

  Map<String, dynamic> headersPresetsSet(Map<String, dynamic> config) {
    if (!open() || _headersPresetsSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_headersPresetsSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> m3u8RuntimeStatus() =>
      open() && _m3u8RuntimeStatus != null ? _json(_m3u8RuntimeStatus!()) : {'success': false};

  Map<String, dynamic> m3u8Install() =>
      open() && _m3u8Install != null ? _json(_m3u8Install!()) : {'success': false};

  Map<String, dynamic> m3u8InstallStatus() =>
      open() && _m3u8InstallStatus != null ? _json(_m3u8InstallStatus!()) : {'success': false};

  Map<String, dynamic> ffmpegConfigGet() =>
      open() && _ffmpegConfigGet != null ? _json(_ffmpegConfigGet!()) : {'success': false};

  Map<String, dynamic> ffmpegConfigSet(Map<String, dynamic> config) {
    if (!open() || _ffmpegConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_ffmpegConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> ffmpegRuntimeStatus() =>
      open() && _ffmpegRuntimeStatus != null ? _json(_ffmpegRuntimeStatus!()) : {'success': false};

  Map<String, dynamic> jdownloaderFfmpegSetupGet() =>
      open() && _jdFfmpegSetupGet != null ? _json(_jdFfmpegSetupGet!()) : {'success': false};

  Map<String, dynamic> jdownloaderFfmpegSetupSet(Map<String, dynamic> config) {
    if (!open() || _jdFfmpegSetupSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_jdFfmpegSetupSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> motrixSettingsGet() =>
      open() && _motrixSettingsGet != null ? _json(_motrixSettingsGet!()) : {'success': false};

  Map<String, dynamic> motrixSettingsSet(Map<String, dynamic> config) {
    if (!open() || _motrixSettingsSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_motrixSettingsSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> motrixTrackerSettingsGet() =>
      open() && _motrixTrackerSettingsGet != null
          ? _json(_motrixTrackerSettingsGet!())
          : {'success': false};

  Map<String, dynamic> motrixTrackerSettingsSet(Map<String, dynamic> config) {
    if (!open() || _motrixTrackerSettingsSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_motrixTrackerSettingsSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> motrixTrackerStateGet() =>
      open() && _motrixTrackerStateGet != null
          ? _json(_motrixTrackerStateGet!())
          : {'success': false};

  Map<String, dynamic> motrixTrackerSyncNow() =>
      open() && _motrixTrackerSyncNow != null
          ? _json(_motrixTrackerSyncNow!())
          : {'success': false};

  Map<String, dynamic> motrixTrackerRecover() =>
      open() && _motrixTrackerRecover != null
          ? _json(_motrixTrackerRecover!())
          : {'success': false};

  Map<String, dynamic> motrixTaskTrackerStateGet(int id) =>
      open() && _motrixTaskTrackerStateGet != null
          ? _json(_motrixTaskTrackerStateGet!(id))
          : {'success': false};

  Map<String, dynamic> motrixTaskTrackerPlan(int id, String gid) {
    if (!open() || _motrixTaskTrackerPlan == null) return {'success': false};
    final g = gid.toNativeUtf8();
    try {
      return _json(_motrixTaskTrackerPlan!(id, g));
    } finally {
      malloc.free(g);
    }
  }

  Map<String, dynamic> motrixTaskTrackerApply(int id, String gid, String fingerprint) {
    if (!open() || _motrixTaskTrackerApply == null) return {'success': false};
    final g = gid.toNativeUtf8();
    final f = fingerprint.toNativeUtf8();
    try {
      return _json(_motrixTaskTrackerApply!(id, g, f));
    } finally {
      malloc.free(g);
      malloc.free(f);
    }
  }

  Map<String, dynamic> motrixTaskTrackerEdit(int id, String gid, List<String> urls) {
    if (!open() || _motrixTaskTrackerEdit == null) return {'success': false};
    final g = gid.toNativeUtf8();
    final u = jsonEncode(urls).toNativeUtf8();
    try {
      return _json(_motrixTaskTrackerEdit!(id, g, u));
    } finally {
      malloc.free(g);
      malloc.free(u);
    }
  }

  Map<String, dynamic> xdmPreviewLink(int id) =>
      open() && _xdmPreviewLink != null
          ? _json(_xdmPreviewLink!(id))
          : {'ok': false, 'error': '未初始化'};

  void xdmPreviewClose(int id) {
    if (open() && _xdmPreviewClose != null) _xdmPreviewClose!(id);
  }

  int xdmPreviewServerPort() =>
      open() && _xdmPreviewServerPort != null ? _xdmPreviewServerPort!() : -1;

  Map<String, dynamic> ffmpegInstall() =>
      open() && _ffmpegInstall != null ? _json(_ffmpegInstall!()) : {'success': false};

  Map<String, dynamic> ffmpegInstallStatus() =>
      open() && _ffmpegInstallStatus != null ? _json(_ffmpegInstallStatus!()) : {'success': false};

  Map<String, dynamic> m3u8InspectStart(String url, String dir, String name) {
    if (!open() || _m3u8InspectStart == null) return {'success': false};
    final u = url.toNativeUtf8(); final d = dir.toNativeUtf8(); final n = name.toNativeUtf8();
    try {
      return _json(_m3u8InspectStart!(u, d, n));
    } finally {
      malloc.free(u); malloc.free(d); malloc.free(n);
    }
  }

  Map<String, dynamic> m3u8InspectPoll() =>
      open() && _m3u8InspectPoll != null ? _json(_m3u8InspectPoll!()) : {'success': false};

  Map<String, dynamic> addGhostM3u8Task({
    required String url,
    required String dir,
    required String name,
    required int conns,
    required Map<String, dynamic> options,
    int? queueId,
  }) {
    if (!open() || _m3u8AddTask == null) return {'ok': false, 'error': '未初始化'};
    final u = url.toNativeUtf8(); final d = dir.toNativeUtf8(); final n = name.toNativeUtf8();
    final o = jsonEncode(options).toNativeUtf8();
    try {
      final raw = queueId != null && _m3u8AddTaskQueued != null
          ? _take(_m3u8AddTaskQueued!(u, d, n, conns, o, queueId))
          : _take(_m3u8AddTask!(u, d, n, conns, o));
      final j = jsonDecode(raw);
      if (j is Map<String, dynamic>) return j;
    } catch (_) {}
    finally {
      malloc.free(u); malloc.free(d); malloc.free(n); malloc.free(o);
    }
    return {'ok': false, 'error': '调用失败'};
  }

  Map<String, dynamic> m3u8TaskInspectStart(int id) =>
      open() && _m3u8TaskInspectStart != null
          ? _json(_m3u8TaskInspectStart!(id))
          : {'success': false};

  Map<String, dynamic> m3u8TaskOptionsGet(int id) =>
      open() && _m3u8TaskOptionsGet != null
          ? _json(_m3u8TaskOptionsGet!(id))
          : {'success': false};

  Map<String, dynamic> m3u8TaskOptionsSet(int id, Map<String, dynamic> options) {
    if (!open() || _m3u8TaskOptionsSet == null) return {'success': false};
    final o = jsonEncode(options).toNativeUtf8();
    try {
      return _json(_m3u8TaskOptionsSet!(id, o));
    } finally {
      malloc.free(o);
    }
  }

  Map<String, dynamic> biliInspectStart(String url, String dir, String name) {
    if (!open() || _biliInspectStart == null) return {'success': false};
    final u = url.toNativeUtf8(); final d = dir.toNativeUtf8(); final n = name.toNativeUtf8();
    try {
      return _json(_biliInspectStart!(u, d, n));
    } finally {
      malloc.free(u); malloc.free(d); malloc.free(n);
    }
  }

  Map<String, dynamic> biliInspectPoll() =>
      open() && _biliInspectPoll != null ? _json(_biliInspectPoll!()) : {'success': false};

  Map<String, dynamic> addGhostBiliTask({
    required String url,
    required String dir,
    required String name,
    required int conns,
    required Map<String, dynamic> options,
    int? queueId,
  }) {
    return addGhostM3u8Task(
      url: url,
      dir: dir,
      name: name,
      conns: conns,
      options: {'bili': options},
      queueId: queueId,
    );
  }

  Map<String, dynamic> biliTaskInspectStart(int id) =>
      open() && _biliTaskInspectStart != null
          ? _json(_biliTaskInspectStart!(id))
          : {'success': false};

  Map<String, dynamic> biliTaskOptionsGet(int id) =>
      open() && _biliTaskOptionsGet != null
          ? _json(_biliTaskOptionsGet!(id))
          : {'success': false};

  Map<String, dynamic> biliTaskOptionsSet(int id, Map<String, dynamic> options) {
    if (!open() || _biliTaskOptionsSet == null) return {'success': false};
    final o = jsonEncode(options).toNativeUtf8();
    try {
      return _json(_biliTaskOptionsSet!(id, o));
    } finally {
      malloc.free(o);
    }
  }

  Map<String, dynamic> xdmStreamInspectStart(String url) {
    if (!open() || _xdmInspectStart == null) return {'success': false};
    final u = url.toNativeUtf8();
    try {
      return _json(_xdmInspectStart!(u));
    } finally {
      malloc.free(u);
    }
  }

  Map<String, dynamic> xdmStreamInspectPoll() =>
      open() && _xdmInspectPoll != null ? _json(_xdmInspectPoll!()) : {'success': false};

  Map<String, dynamic> addXdmTask({
    required String url,
    required String dir,
    required String name,
    required int conns,
    required String kind,
    Map<String, dynamic>? options,
    int? queueId,
  }) {
    if (!open() || _xdmAddTask == null) return {'ok': false, 'error': '未初始化'};
    final u = url.toNativeUtf8(); final d = dir.toNativeUtf8(); final n = name.toNativeUtf8();
    final k = kind.toNativeUtf8();
    final o = jsonEncode(options ?? const <String, dynamic>{}).toNativeUtf8();
    try {
      final raw = queueId != null && _xdmAddTaskQueued != null
          ? _take(_xdmAddTaskQueued!(u, d, n, conns, k, o, queueId))
          : _take(_xdmAddTask!(u, d, n, conns, k, o));
      final j = jsonDecode(raw);
      if (j is Map<String, dynamic>) return j;
    } catch (_) {}
    finally {
      malloc.free(u); malloc.free(d); malloc.free(n); malloc.free(k); malloc.free(o);
    }
    return {'ok': false, 'error': '调用失败'};
  }

  Map<String, dynamic> idmConfigGet() =>
      open() && _idmConfigGet != null ? _json(_idmConfigGet!()) : {'success': false};

  Map<String, dynamic> idmConfigSet(Map<String, dynamic> config) {
    if (!open() || _idmConfigSet == null) return {'success': false};
    final a = jsonEncode(config).toNativeUtf8();
    try {
      return _json(_idmConfigSet!(a));
    } finally {
      malloc.free(a);
    }
  }

  Map<String, dynamic> idmCompatInfo() =>
      open() && _idmCompatInfo != null ? _json(_idmCompatInfo!()) : {'success': false};

  Map<String, dynamic> addIdmTask({
    required String url,
    required String dir,
    required String name,
    required int conns,
    required String kind,
    Map<String, dynamic>? options,
    int? queueId,
  }) {
    if (!open() || _idmAddTask == null) return {'ok': false, 'error': '未初始化'};
    final u = url.toNativeUtf8();
    final d = dir.toNativeUtf8();
    final n = name.toNativeUtf8();
    final k = kind.toNativeUtf8();
    final o = jsonEncode(options ?? const <String, dynamic>{}).toNativeUtf8();
    try {
      final raw = queueId != null && _idmAddTaskQueued != null
          ? _take(_idmAddTaskQueued!(u, d, n, conns, k, o, queueId))
          : _take(_idmAddTask!(u, d, n, conns, k, o));
      final j = jsonDecode(raw);
      if (j is Map<String, dynamic>) return j;
    } catch (_) {}
    finally {
      malloc.free(u); malloc.free(d); malloc.free(n); malloc.free(k); malloc.free(o);
    }
    return {'ok': false, 'error': '调用失败'};
  }

  Map<String, dynamic> idmCliPreview(String command) {
    if (!open() || _idmCliPreview == null) return {'ok': false, 'error': '未初始化'};
    final c = command.toNativeUtf8();
    try {
      return _json(_idmCliPreview!(c));
    } finally {
      malloc.free(c);
    }
  }

  Map<String, dynamic> idmCli(String command) {
    if (!open() || _idmCli == null) return {'ok': false, 'error': '未初始化'};
    final c = command.toNativeUtf8();
    try {
      return _json(_idmCli!(c));
    } finally {
      malloc.free(c);
    }
  }

  Map<String, dynamic> idmBrowserMessage(String rawJson) {
    if (!open() || _idmBrowserMessage == null) return {'ok': false, 'error': '未初始化'};
    final r = rawJson.toNativeUtf8();
    try {
      return _json(_idmBrowserMessage!(r));
    } finally {
      malloc.free(r);
    }
  }

  Map<String, dynamic> idmBrowserParse(String rawJson) {
    if (!open() || _idmBrowserParse == null) return {'ok': false, 'error': '未初始化'};
    final r = rawJson.toNativeUtf8();
    try {
      return _json(_idmBrowserParse!(r));
    } finally {
      malloc.free(r);
    }
  }

  Map<String, dynamic> idmPageLinks(String url, {bool mediaOnly = false}) {
    if (!open() || _idmPageLinks == null) return {'ok': false, 'error': '未初始化'};
    final u = url.toNativeUtf8();
    try {
      return _json(_idmPageLinks!(u, mediaOnly ? 1 : 0));
    } finally {
      malloc.free(u);
    }
  }

  Map<String, dynamic> idmClipboardScan(String text, {bool addTasks = false}) {
    if (!open() || _idmClipboardScan == null) return {'success': false};
    final t = text.toNativeUtf8();
    try {
      return _json(_idmClipboardScan!(t, addTasks ? 1 : 0));
    } finally {
      malloc.free(t);
    }
  }

  Map<String, dynamic> idmClipboardReset() =>
      open() && _idmClipboardReset != null ? _json(_idmClipboardReset!()) : {'success': false};

  Map<String, dynamic> idmEf2Parse(String text) {
    if (!open() || _idmEf2Parse == null) return {'ok': false, 'error': '未初始化'};
    final t = text.toNativeUtf8();
    try {
      return _json(_idmEf2Parse!(t));
    } finally {
      malloc.free(t);
    }
  }

  Map<String, dynamic> idmEf2Import(String text, {String dir = '', bool autoStart = true}) {
    if (!open() || _idmEf2Import == null) return {'ok': false, 'error': '未初始化'};
    final t = text.toNativeUtf8();
    final d = dir.toNativeUtf8();
    try {
      return _json(_idmEf2Import!(t, d, autoStart ? 1 : 0));
    } finally {
      malloc.free(t); malloc.free(d);
    }
  }

  Map<String, dynamic> idmEf2ImportFile(String path, {String dir = '', bool autoStart = true}) {
    if (!open() || _idmEf2ImportFile == null) return {'ok': false, 'error': '未初始化'};
    final p = path.toNativeUtf8();
    final d = dir.toNativeUtf8();
    try {
      return _json(_idmEf2ImportFile!(p, d, autoStart ? 1 : 0));
    } finally {
      malloc.free(p); malloc.free(d);
    }
  }

  Map<String, dynamic> idmEf2Export({List<int>? ids}) {
    if (!open() || _idmEf2Export == null) return {'ok': false, 'error': '未初始化'};
    final i = (ids == null ? '' : jsonEncode(ids)).toNativeUtf8();
    try {
      return _json(_idmEf2Export!(i));
    } finally {
      malloc.free(i);
    }
  }

  Map<String, dynamic> idmEf2ExportFile(String path, {List<int>? ids}) {
    if (!open() || _idmEf2ExportFile == null) return {'ok': false, 'error': '未初始化'};
    final p = path.toNativeUtf8();
    final i = (ids == null ? '' : jsonEncode(ids)).toNativeUtf8();
    try {
      return _json(_idmEf2ExportFile!(p, i));
    } finally {
      malloc.free(p); malloc.free(i);
    }
  }

  List<QueueInfo> queueList() {
    if (!open() || _queueList == null) return [];
    try {
      final res = _json(_queueList!());
      if (res['success'] != true) return [];
      final raw = res['queues'];
      if (raw is! List) return [];
      return raw
          .whereType<Map>()
          .map((e) => QueueInfo.fromJson(e.cast<String, dynamic>()))
          .toList();
    } catch (_) {
      return [];
    }
  }

  Map<String, dynamic> queueAdd(String name) {
    if (!open() || _queueAdd == null) return {'success': false};
    final n = name.toNativeUtf8();
    try {
      return _json(_queueAdd!(n));
    } finally {
      malloc.free(n);
    }
  }

  /// 取走待投递的队列事件（上游 `QueueEvent`：定时开始/停止、队列变空）。
  List<QueueEventInfo> queueTakeEvents() {
    if (!open() || _queueTakeEvents == null) return [];
    try {
      final res = _json(_queueTakeEvents!());
      if (res['success'] != true) return [];
      final raw = res['events'];
      if (raw is! List) return [];
      return raw
          .whereType<Map>()
          .map((e) => QueueEventInfo.fromJson(e.cast<String, dynamic>()))
          .toList();
    } catch (_) {
      return [];
    }
  }

  Map<String, dynamic> queueDelete(int id) =>
      open() && _queueDelete != null ? _json(_queueDelete!(id)) : {'success': false};

  Map<String, dynamic> queueStart(int id) =>
      open() && _queueStart != null ? _json(_queueStart!(id)) : {'success': false};

  Map<String, dynamic> queueStop(int id) =>
      open() && _queueStop != null ? _json(_queueStop!(id)) : {'success': false};

  Map<String, dynamic> queueUpdate(int id, Map<String, dynamic> patch) {
    if (!open() || _queueUpdate == null) return {'success': false};
    final text = jsonEncode(patch).toNativeUtf8();
    try {
      return _json(_queueUpdate!(id, text));
    } finally {
      malloc.free(text);
    }
  }

  String version() => open() ? _take(_version!()) : '1.1.0';

  // ---------------- 云析（YunX）合入 ----------------

  Map<String, dynamic> yunxCatalog() =>
      open() && _yunxCatalog != null ? _json(_yunxCatalog!()) : {'ok': false};

  Map<String, dynamic> yunxDetect(String text) {
    if (!open() || _yunxDetect == null) return {'ok': false, 'error': '未初始化'};
    final a = text.toNativeUtf8();
    try { return _json(_yunxDetect!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> yunxParse(String text) {
    if (!open() || _yunxParse == null) return {'ok': false, 'error': '未初始化'};
    final a = text.toNativeUtf8();
    try { return _json(_yunxParse!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> yunxAddDownload(String text,
      {String dir = '', String name = '', int conns = 8, String engine = ''}) {
    if (!open() || _yunxAddDownload == null) return {'ok': false, 'error': '未初始化'};
    final a = text.toNativeUtf8();
    final b = dir.toNativeUtf8();
    final c = name.toNativeUtf8();
    final e = engine.toNativeUtf8();
    try {
      return _json(_yunxAddDownload!(a, b, c, conns, e));
    } finally {
      malloc.free(a); malloc.free(b); malloc.free(c); malloc.free(e);
    }
  }

  Map<String, dynamic> yunxHistoryList(
      {String query = '', String sourceType = '', String platform = ''}) {
    if (!open() || _yunxHistoryList == null) return {'ok': false, 'error': '未初始化'};
    final a = query.toNativeUtf8();
    final b = sourceType.toNativeUtf8();
    final c = platform.toNativeUtf8();
    try { return _json(_yunxHistoryList!(a, b, c)); } finally { malloc.free(a); malloc.free(b); malloc.free(c); }
  }

  Map<String, dynamic> yunxHistoryDelete(List<String> ids) {
    if (!open() || _yunxHistoryDelete == null) return {'ok': false, 'error': '未初始化'};
    final a = jsonEncode(ids).toNativeUtf8();
    try { return _json(_yunxHistoryDelete!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> yunxHistoryClear() =>
      open() && _yunxHistoryClear != null ? _json(_yunxHistoryClear!()) : {'ok': false, 'error': '未初始化'};

  Map<String, dynamic> yunxBookmarksList() =>
      open() && _yunxBookmarksList != null ? _json(_yunxBookmarksList!()) : {'ok': false, 'error': '未初始化'};

  Map<String, dynamic> yunxBookmarkSave(Map<String, dynamic> bookmark) {
    if (!open() || _yunxBookmarkSave == null) return {'ok': false, 'error': '未初始化'};
    final a = jsonEncode(bookmark).toNativeUtf8();
    try { return _json(_yunxBookmarkSave!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> yunxBookmarkTogglePin(int id, {String label = ''}) {
    if (!open() || _yunxBookmarkTogglePin == null) return {'ok': false, 'error': '未初始化'};
    final a = label.toNativeUtf8();
    try { return _json(_yunxBookmarkTogglePin!(id, a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> yunxBookmarkDelete(int id) =>
      open() && _yunxBookmarkDelete != null ? _json(_yunxBookmarkDelete!(id)) : {'ok': false, 'error': '未初始化'};

  Map<String, dynamic> yunxAccountsList({String platform = ''}) {
    if (!open() || _yunxAccountsList == null) return {'ok': false, 'error': '未初始化'};
    final a = platform.toNativeUtf8();
    try { return _json(_yunxAccountsList!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> yunxAccountSave(Map<String, dynamic> account) {
    if (!open() || _yunxAccountSave == null) return {'ok': false, 'error': '未初始化'};
    final a = jsonEncode(account).toNativeUtf8();
    try { return _json(_yunxAccountSave!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> yunxAccountRemove(String id) {
    if (!open() || _yunxAccountRemove == null) return {'ok': false, 'error': '未初始化'};
    final a = id.toNativeUtf8();
    try { return _json(_yunxAccountRemove!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> yunxAccountSetPrimary(String id) {
    if (!open() || _yunxAccountSetPrimary == null) return {'ok': false, 'error': '未初始化'};
    final a = id.toNativeUtf8();
    try { return _json(_yunxAccountSetPrimary!(a)); } finally { malloc.free(a); }
  }

  String yunxNormalizeName(String name) {
    if (!open() || _yunxNormalizeName == null) return name;
    final a = name.toNativeUtf8();
    try { return _take(_yunxNormalizeName!(a)); } finally { malloc.free(a); }
  }

  String yunxSanitizeName(String name) {
    if (!open() || _yunxSanitizeName == null) return name;
    final a = name.toNativeUtf8();
    try { return _take(_yunxSanitizeName!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> yunxDownloadHeaders(String platform,
      {String credential = '', String downloadUrl = '', String guestCookie = ''}) {
    if (!open() || _yunxDownloadHeaders == null) return {'ok': false, 'error': '未初始化'};
    final a = platform.toNativeUtf8();
    final b = credential.toNativeUtf8();
    final c = downloadUrl.toNativeUtf8();
    final d = guestCookie.toNativeUtf8();
    try {
      return _json(_yunxDownloadHeaders!(a, b, c, d));
    } finally {
      malloc.free(a); malloc.free(b); malloc.free(c); malloc.free(d);
    }
  }

  Map<String, dynamic> yunxNamingPreview(String platform,
      {String title = '', String author = '', String authorId = ''}) {
    if (!open() || _yunxNamingPreview == null) return {'ok': false, 'error': '未初始化'};
    final a = platform.toNativeUtf8();
    final b = title.toNativeUtf8();
    final c = author.toNativeUtf8();
    final d = authorId.toNativeUtf8();
    try {
      return _json(_yunxNamingPreview!(a, b, c, d));
    } finally {
      malloc.free(a); malloc.free(b); malloc.free(c); malloc.free(d);
    }
  }
}
