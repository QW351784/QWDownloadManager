import 'dart:io';

import 'package:flutter_acrylic/flutter_acrylic.dart';
import 'package:window_manager/legacy.dart';

import 'bridge.dart';

/// 把设置里的材质选项落到真实窗口上。
/// auto / mica / glass 都优先 Mica，Win10 上 Mica 不可用时自动退 Acrylic。
Future<void> applyMaterial(String m, {bool dark = true}) async {
  if (!Platform.isWindows) return;
  try {
    switch (m) {
      case 'solid':
        await Window.setEffect(effect: WindowEffect.solid);
      case 'aero':
        await Window.setEffect(effect: WindowEffect.aero, dark: dark);
      default:
        try {
          await Window.setEffect(effect: WindowEffect.mica, dark: dark);
        } catch (_) {
          await Window.setEffect(effect: WindowEffect.acrylic, dark: dark);
        }
    }
  } catch (_) {}
  // Mica / Acrylic 会重设窗口样式，把我们设的无边框覆盖掉；
  // 每次换材质后补回无边框、去阴影和 34px HWND region。
  try {
    await windowManager.setAsFrameless();
    await windowManager.setHasShadow(false);
    QwBridge.instance.roundWindow(34);
  } catch (_) {}
}
