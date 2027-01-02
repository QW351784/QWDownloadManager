import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_acrylic/flutter_acrylic.dart';
import 'package:path_provider/path_provider.dart';
import 'package:window_manager/legacy.dart';

import 'bridge.dart';
import 'glass_shader.dart';
import 'pages.dart';
import 'setup_app.dart';
import 'state.dart';
import 'theme.dart';
import 'theme_transition.dart';
import 'update_util.dart';
import 'window_fx.dart';

String _argValue(List<String> args, String prefix) {
  for (final a in args) {
    if (a.startsWith(prefix)) return a.substring(prefix.length);
  }
  return '';
}

Future<void> main(List<String> args) async {
  WidgetsFlutterBinding.ensureInitialized();
  // 偏好读取与 Windows 玻璃 shader 编译互不依赖，并行启动省一截首帧等待。
  await Future.wait<void>([
    Ui.load(),
    if (Platform.isWindows) GlassShader.load(),
  ]);

  // 同一份二进制按参数 / 文件名分流：安装向导、卸载向导、主程序。
  if (Platform.isWindows) {
    final exeName = Platform.resolvedExecutable
        .split(Platform.pathSeparator)
        .last
        .toLowerCase();
    final setup = args.contains('--setup') || exeName.contains('setup');
    final uninstall = args.contains('--uninstall') || exeName.contains('uninstall');
    if (setup || uninstall) {
      final silent = args.contains('--silent');
      final dirArg = _argValue(args, '--dir=');
      await windowManager.ensureInitialized();
      const opts = WindowOptions(
        size: Size(900, 620),
        minimumSize: Size(880, 600),
        center: true,
        title: 'QW 多线程下载管理器',
        backgroundColor: Colors.transparent,
        titleBarStyle: TitleBarStyle.hidden,
      );
      await windowManager.waitUntilReadyToShow(opts, () async {
        if (silent) {
          await windowManager.hide();
        } else {
          await windowManager.show();
          await windowManager.focus();
        }
      });
      await windowManager.setResizable(false);
      await windowManager.setMaximizable(false);
      // 无边框后再裁 HWND region；顺序不能反，setAsFrameless 会重设样式。
      try {
        await windowManager.setAsFrameless();
        await windowManager.setHasShadow(false);
        QwBridge.instance.roundWindow(34);
      } catch (_) {}
      runApp(SetupApp(
        uninstall: uninstall,
        silent: silent,
        initialDir: dirArg.isEmpty ? null : dirArg,
        assetTime: _argValue(args, '--asset-time='),
      ));
      return;
    }
  }

  final support = await getApplicationSupportDirectory();
  final downloads = await getDownloadsDirectory() ?? support;
  final dbDir = Directory('${support.path}/QWDownloadManager')..createSync(recursive: true);
  QwBridge.instance.init('${dbDir.path}/tasks.db', downloads.path);
  if (Ui.downloadDir.value.isEmpty) Ui.downloadDir.value = downloads.path;
  QwBridge.instance.setLimit(Ui.speedLimit.value);
  QwBridge.instance.setMaxConcurrentDownloads(Ui.maxConcurrentDownloads.value);
  // 注册表是唯一事实来源：用户在系统设置里删掉启动项后，这里要跟着回落。
  Ui.autostart.value = QwBridge.instance.autostartGet();
  Ui.autoUpdate.value = QwBridge.instance.autoupdateGet();

  if (Platform.isWindows) {
    await windowManager.ensureInitialized();
    await Window.initialize();
    const opts = WindowOptions(
      size: Size(1180, 780),
      minimumSize: Size(1000, 660),
      center: true,
      title: 'QW 多线程下载管理器',
      backgroundColor: Colors.transparent,
      titleBarStyle: TitleBarStyle.hidden,
    );
    await windowManager.waitUntilReadyToShow(opts, () async {
      await windowManager.show();
      await windowManager.focus();
      try {
        await windowManager.setAsFrameless();
        await windowManager.setHasShadow(false);
        QwBridge.instance.roundWindow(34);
      } catch (_) {}
    });
    // 关闭窗口先走 MainShell.onWindowClose，密码保护开启时在这里验一次。
    await windowManager.setPreventClose(true);
    final systemDark = WidgetsBinding.instance.platformDispatcher.platformBrightness == Brightness.dark;
    final dark = Ui.themeMode.value == ThemeMode.dark || (Ui.themeMode.value == ThemeMode.system && systemDark);
    await applyMaterial(Ui.material.value, dark: dark);
  }

  runApp(const QwApp());
  if (Platform.isWindows) {
    WidgetsBinding.instance.addPostFrameCallback((_) => QwBridge.instance.roundWindow(34));
  }
  if (Platform.isWindows && Ui.autoUpdate.value) {
    WidgetsBinding.instance.addPostFrameCallback((_) => autoUpdateCheck());
  }
}

/// 启动后后台检查一次。发现新版本（含同版本重发）就静默下载安装包，
/// 拉起安装器 `--silent` 覆盖升级，安装器写回发布时间基线。
Future<void> autoUpdateCheck() async {
  try {
    final cur = QwBridge.instance.version();
    final r = await UpdateUtil.check(cur);
    if (r['success'] != true || r['data'] is! Map) return;
    final d = Map<String, dynamic>.from(r['data'] as Map);
    if (!await UpdateUtil.shouldUpdate(d, cur)) return;

    final url = d['download_url']?.toString() ?? '';
    if (url.isEmpty) return;
    final tmp = Directory.systemTemp.createTempSync('qw-update-').path;
    final dst = '${tmp}${Platform.pathSeparator}QWDownloadManager-Setup.exe';
    final bad = await UpdateUtil.downloadAndVerify(url, dst, d);
    if (bad != null || !File(dst).existsSync()) return;

    final appDir = File(Platform.resolvedExecutable).parent.path;
    final stamp = d['download_updated_at']?.toString().isNotEmpty == true
        ? d['download_updated_at'].toString()
        : (d['published_at']?.toString() ?? '');
    await Process.start(dst, ['--setup', '--silent', '--dir=$appDir', '--asset-time=$stamp'],
        mode: ProcessStartMode.detached);
    await Future<void>.delayed(const Duration(seconds: 2));
    exit(0);
  } catch (_) {
    // 自动更新失败不打扰正常下载，下次启动再试。
  }
}

class QwApp extends StatelessWidget {
  const QwApp({super.key});

  @override
  Widget build(BuildContext context) {
    return ValueListenableBuilder<ThemeMode>(
      valueListenable: Ui.themeMode,
      builder: (c, mode, _) => MaterialApp(
        title: 'QW 多线程下载管理器',
        debugShowCheckedModeBanner: false,
        theme: AppTheme.light(),
        darkTheme: AppTheme.dark(),
        themeMode: mode,
        // 明暗切换：柔和缓动 + 日月食光波与主题文案动画（与管家 1.4 同款）。
        themeAnimationDuration: const Duration(milliseconds: 520),
        themeAnimationCurve: Curves.easeInOutCubic,
        builder: (ctx, child) => DefaultTextStyle.merge(
          style: const TextStyle(
            decoration: TextDecoration.none,
            decorationColor: Colors.transparent,
          ),
          child: ThemeTransitionVeil(
            child: child ?? const SizedBox.shrink(),
          ),
        ),
        home: const MainShell(),
      ),
    );
  }
}
