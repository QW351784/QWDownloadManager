import 'dart:io';

import 'package:flutter_acrylic/flutter_acrylic.dart';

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
}
