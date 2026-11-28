import 'dart:io';
import 'dart:isolate';

import 'bridge.dart';

/// 自动更新的版本/时间判断，规则和管家 1.1 一致：
/// - 版本号比当前高 → 更新
/// - 版本号相同，但 Release / 安装包是重新发布的（时间晚于本地基线）→ 也更新
class UpdateUtil {
  static const repo = 'QW351784/QWDownloadManager';

  /// 检查更新放到独立 isolate，避免 GitHub 12 秒超时把界面卡住。
  static Map<String, dynamic> _checkInIsolate((String, String) p) {
    if (!QwBridge.instance.open()) return {'success': false};
    return QwBridge.instance.checkUpdate(p.$1, p.$2);
  }

  static Map<String, dynamic> _downloadInIsolate((String, String) p) {
    if (!QwBridge.instance.open()) return {'success': false};
    return QwBridge.instance.downloadUpdate(p.$1, p.$2);
  }

  static Future<Map<String, dynamic>> check(String current) =>
      Isolate.run(() => _checkInIsolate((repo, current)));

  static Future<Map<String, dynamic>> download(String url, String dst) =>
      Isolate.run(() => _downloadInIsolate((url, dst)));

  static String get baselinePath {
    final appData = Platform.environment['APPDATA'];
    final base = appData != null && appData.trim().isNotEmpty
        ? '$appData${Platform.pathSeparator}QWDownloadManager'
        : '${Directory.systemTemp.path}${Platform.pathSeparator}QWDownloadManager';
    return '$base${Platform.pathSeparator}update_baseline.txt';
  }

  static List<int> _nums(String v) {
    final s = v.trim().toLowerCase().replaceFirst(RegExp(r'^v'), '');
    final out = <int>[];
    for (final p in s.split('.')) {
      final m = RegExp(r'^\d+').firstMatch(p);
      out.add(m == null ? 0 : int.tryParse(m.group(0)!) ?? 0);
    }
    while (out.length > 1 && out.last == 0) {
      out.removeLast();
    }
    return out;
  }

  static bool sameVersion(String a, String b) {
    final x = _nums(a);
    final y = _nums(b);
    final n = x.length > y.length ? x.length : y.length;
    for (var i = 0; i < n; i++) {
      final xi = i < x.length ? x[i] : 0;
      final yi = i < y.length ? y[i] : 0;
      if (xi != yi) return false;
    }
    return true;
  }

  static DateTime? _parse(String s) {
    final t = s.trim();
    if (t.isEmpty) return null;
    final n = int.tryParse(t);
    if (n != null) {
      if (n > 1000000000000) return DateTime.fromMillisecondsSinceEpoch(n, isUtc: true);
      return DateTime.fromMillisecondsSinceEpoch(n * 1000, isUtc: true);
    }
    return DateTime.tryParse(t)?.toUtc();
  }

  static Future<String> readBaseline() async {
    try {
      final f = File(baselinePath);
      if (await f.exists()) {
        final s = (await f.readAsString()).trim();
        if (s.isNotEmpty) return s;
      }
    } catch (_) {}
    try {
      final t = await File(Platform.resolvedExecutable).lastModified();
      return t.toUtc().toIso8601String();
    } catch (_) {
      return '';
    }
  }

  static Future<void> writeBaseline(String stamp) async {
    try {
      final f = File(baselinePath);
      await f.parent.create(recursive: true);
      await f.writeAsString(stamp.trim(), flush: true);
    } catch (_) {}
  }

  /// 是否需要升级。同版本重发靠时间比较，不再只看版本号。
  static Future<bool> shouldUpdate(Map<String, dynamic> d, String currentVersion) async {
    if (d['has_update'] == true) return true;

    final latest = d['latest']?.toString() ?? '';
    if (!sameVersion(latest, currentVersion)) return false;

    DateTime? newest;
    for (final key in ['download_updated_at', 'published_at']) {
      final t = _parse(d[key]?.toString() ?? '');
      if (t != null && (newest == null || t.isAfter(newest))) newest = t;
    }
    if (newest == null) return false;

    final base = _parse(await readBaseline());
    if (base == null) return false;
    // 留 60 秒余量，避免安装器写盘时间和发布时间只差几秒导致来回升级。
    return newest.isAfter(base.add(const Duration(seconds: 60)));
  }
}
