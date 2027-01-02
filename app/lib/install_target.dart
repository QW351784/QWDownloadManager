import 'dart:io';

/// 由「推荐安装位置」推出最终安装目录。
///
/// 推荐来源有两代：
/// - 新版 Rust 直接给出 `<盘>\QWDownloadManager`；
/// - 旧 DLL 只给盘符根 `<盘>\`。
/// 所以这里要判断是否已经带 QWDownloadManager 段，避免装成 `<盘>\QWDownloadManager\QWDownloadManager`。
///
/// 卸载时一律用传入目录本身：卸载器只删「装在哪就在哪」，不再往下套子目录。
/// [separator] 只给测试用，生产环境跟随 [Platform.pathSeparator]。
String resolveInstallDir(
  String recommended, {
  bool uninstall = false,
  String? separator,
}) {
  final p = recommended.trim();
  if (p.isEmpty) return p;
  final sep = separator ?? Platform.pathSeparator;
  final lower = p.toLowerCase();
  final alreadyInstallDir = lower.endsWith('qwdownloadmanager') ||
      lower.endsWith('qwdownloadmanager\\') ||
      lower.endsWith('qwdownloadmanager/');
  if (alreadyInstallDir || uninstall) return p;
  final base = p.endsWith('\\') || p.endsWith('/') ? p : '$p$sep';
  return '${base}QWDownloadManager';
}
