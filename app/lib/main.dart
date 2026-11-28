import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_acrylic/flutter_acrylic.dart';
import 'package:path_provider/path_provider.dart';
import 'package:window_manager/legacy.dart';

import 'bridge.dart';
import 'glass_shader.dart';
import 'pages.dart';
import 'state.dart';
import 'theme.dart';
import 'window_fx.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  await Ui.load();
  if (Platform.isWindows) { await GlassShader.load(); }

  final support = await getApplicationSupportDirectory();
  final downloads = await getDownloadsDirectory() ?? support;
  final dbDir = Directory('${support.path}/QWDownloadManager')..createSync(recursive: true);
  QwBridge.instance.init('${dbDir.path}/tasks.db', downloads.path);
  if (Ui.downloadDir.value.isEmpty) Ui.downloadDir.value = downloads.path;
  QwBridge.instance.setLimit(Ui.speedLimit.value);

  if (Platform.isWindows) {
    await windowManager.ensureInitialized();
    await Window.initialize();
    const opts = WindowOptions(
      size: Size(1180, 780),
      minimumSize: Size(1000, 660),
      center: true,
      title: 'QW 多线程下载管理器',
      backgroundColor: Colors.transparent,
    );
    await windowManager.waitUntilReadyToShow(opts, () async {
      await windowManager.show();
      await windowManager.focus();
    });
    final systemDark = WidgetsBinding.instance.platformDispatcher.platformBrightness == Brightness.dark;
    final dark = Ui.themeMode.value == ThemeMode.dark || (Ui.themeMode.value == ThemeMode.system && systemDark);
    await applyMaterial(Ui.material.value, dark: dark);
  }

  runApp(const QwApp());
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
        home: const MainShell(),
      ),
    );
  }
}
