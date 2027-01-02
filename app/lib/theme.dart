import 'dart:async';
import 'dart:math' as math;
import 'dart:ui';

import 'package:flutter/foundation.dart';
// hide Image：本文件用 dart:ui 的 Image（阴影纹理缓存），不能让 material 的 Image widget 顶掉。
import 'package:flutter/material.dart' hide Image;

import 'glass_shader.dart';
import 'i18n.dart';
import 'state.dart';

/// 界面材质档
enum MatStyle { auto, mica, aero, glass, solid }

MatStyle currentMatStyle() => switch (Ui.material.value) {
      'mica' => MatStyle.mica,
      'aero' => MatStyle.aero,
      'glass' => MatStyle.glass,
      'solid' => MatStyle.solid,
      _ => MatStyle.auto,
    };

/// 苹果式连续曲率圆角（squircle）的路径
///
/// 不用 Flutter 的 ContinuousRectangleBorder：
/// 它的 getOuterPath 在大半径时控制点比例固定，画出来角部偏「方」，
/// 而且视觉半径和 BorderRadius.circular 不一致 —— 同样填 24，
/// 用它的卡片角看起来比别处小一圈，这就是「R 角一直不对」的原因。
///
/// 这里直接用三次贝塞尔，控制点系数取 0.45
/// （普通圆弧是 0.5523：系数越小，角越「鼓」、曲率过渡越长，
///  越接近 iOS 图标那种连续曲率；系数大就是普通圆角）。
/// 四角用同一个函数算，所以四个角严格一致，不会出现左下角漏成直角。
Path squirclePath(Rect r, double radius) {
  // Figma / Apple 的连续曲率圆角（corner smoothing = 0.6，iOS 图标同款）。
  // 算法直接搬 phamfoo/figma-squircle：p=(1+ξ)R 的边占位、中间留一段圆弧、
  // 两侧各用两段三次贝塞尔把曲率从 0 连续升到 1/R —— 这才是 G2 连续。
  // 之前的三次贝塞尔 c=0.45 和超椭圆 n=4.6 都只是「看起来圆」，曲率在接缝处仍是跳变，
  // 放到 4K/240Hz 屏上就是那种说不出的「角不对」。
  final w = r.width, h = r.height;
  final budget = math.min(w, h) / 2;
  var rr = math.min(radius, budget);
  if (rr <= 0.01) return Path()..addRect(r);
  const smooth = 0.6;
  final pLen = math.min((1 + smooth) * rr, budget);
  final sEff = pLen <= rr ? 0.0 : (pLen / rr - 1);

  final arcMeasure = 90 * (1 - sEff);
  final arcLen = math.sin(arcMeasure / 2 * math.pi / 180) * rr * math.sqrt(2);
  final angleAlpha = (90 - arcMeasure) / 2;
  final p3p4 = rr * math.tan(angleAlpha / 2 * math.pi / 180);
  final angleBeta = 45 * sEff;
  final cc = p3p4 * math.cos(angleBeta * math.pi / 180);
  final dd = cc * math.tan(angleBeta * math.pi / 180);
  final bb = (pLen - arcLen - cc - dd) / 3;
  final aa = 2 * bb;

  final l = r.left, t = r.top, rt = r.right, b = r.bottom;
  final path = Path()..moveTo(rt - pLen, t);

  void arc(double ex, double ey) {
    path.arcToPoint(
      Offset(ex, ey),
      radius: Radius.circular(rr),
      clockwise: true,
    );
  }

  // 右上角
  path.cubicTo(
    rt - pLen + aa,
    t,
    rt - pLen + aa + bb,
    t,
    rt - pLen + aa + bb + cc,
    t + dd,
  );
  arc(rt - pLen + aa + bb + cc + arcLen, t + dd + arcLen);
  path.cubicTo(
    rt,
    t + dd + arcLen + cc,
    rt,
    t + dd + arcLen + bb + cc,
    rt,
    t + pLen,
  );

  // 右下角
  path.lineTo(rt, b - pLen);
  path.cubicTo(
    rt,
    b - pLen + aa,
    rt,
    b - pLen + aa + bb,
    rt - dd,
    b - pLen + aa + bb + cc,
  );
  arc(rt - dd - arcLen, b - pLen + aa + bb + cc + arcLen);
  path.cubicTo(
    rt - dd - arcLen - cc,
    b,
    rt - dd - arcLen - bb - cc,
    b,
    rt - pLen,
    b,
  );

  // 左下角
  path.lineTo(l + pLen, b);
  path.cubicTo(
    l + pLen - aa,
    b,
    l + pLen - aa - bb,
    b,
    l + pLen - aa - bb - cc,
    b - dd,
  );
  arc(l + pLen - aa - bb - cc - arcLen, b - dd - arcLen);
  path.cubicTo(
    l,
    b - dd - arcLen - cc,
    l,
    b - dd - arcLen - bb - cc,
    l,
    b - pLen,
  );

  // 左上角
  path.lineTo(l, t + pLen);
  path.cubicTo(
    l,
    t + pLen - aa,
    l,
    t + pLen - aa - bb,
    l + dd,
    t + pLen - aa - bb - cc,
  );
  arc(l + dd + arcLen, t + pLen - aa - bb - cc - arcLen);
  path.cubicTo(
    l + dd + arcLen + cc,
    t,
    l + dd + arcLen + bb + cc,
    t,
    l + pLen,
    t,
  );

  path.close();
  return path;
}

/// 用 squirclePath 裁形状
class SquircleClipper extends CustomClipper<Path> {
  final double radius;
  const SquircleClipper(this.radius);

  @override
  Path getClip(Size size) => squirclePath(Offset.zero & size, radius);

  @override
  bool shouldReclip(covariant SquircleClipper old) => old.radius != radius;
}

/// 和 SquircleClipper 用同一条路径画描边，避免「裁了 squircle、边框还是直角」。
class SquircleBorderPainter extends CustomPainter {
  final Color color;
  final double radius;
  final double width;
  const SquircleBorderPainter({
    required this.color,
    required this.radius,
    this.width = 1.2,
  });

  @override
  void paint(Canvas canvas, Size size) {
    if (size.width <= width || size.height <= width) return;
    // 描边居中会有一半被 ClipPath 裁掉，所以路径向内缩半个线宽。
    final rect = Rect.fromLTWH(
      width / 2,
      width / 2,
      size.width - width,
      size.height - width,
    );
    final path = squirclePath(rect, radius);
    final paint = Paint()
      ..style = PaintingStyle.stroke
      ..strokeWidth = width
      ..color = color
      ..isAntiAlias = true;
    canvas.drawPath(path, paint);
  }

  @override
  bool shouldRepaint(covariant SquircleBorderPainter old) =>
      old.color != color || old.radius != radius || old.width != width;
}

/// 窗口最外圈的高光边。苹果窗口的观感是「外 1px 冷白高光、向内过渡」，
/// 不是一圈饱和蓝。SetWindowRgn 已经把窗口裁成 squircle，只有画在区域内侧的
/// 线才看得见，所以这里内缩 0.8、线宽 1.2，贴着裁剪边走一圈。
class WindowEdgePainter extends CustomPainter {
  final bool dark;
  final double radius;
  const WindowEdgePainter({required this.dark, this.radius = 20});

  @override
  void paint(Canvas canvas, Size size) {
    if (size.width <= 2 || size.height <= 2) return;
    final rect = Rect.fromLTWH(0.8, 0.8, size.width - 1.6, size.height - 1.6);
    final path = squirclePath(rect, radius);
    final shader = LinearGradient(
      begin: Alignment.topCenter,
      end: Alignment.bottomCenter,
      colors: dark
          ? const [Color(0x42FFFFFF), Color(0x0AFFFFFF)]
          : const [Color(0xCCFFFFFF), Color(0x33FFFFFF)],
    ).createShader(rect);
    canvas.drawPath(
      path,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.2
        ..shader = shader
        ..isAntiAlias = true,
    );
  }

  @override
  bool shouldRepaint(covariant WindowEdgePainter old) =>
      old.dark != dark || old.radius != radius;
}

/// 静态形状烘焙缓存（阴影 / 辉光 / 极光 / 光斑）。
/// 形状固定、只有位置或透明度在变的效果烘焙成纹理，重绘只做一次采样。
/// 按 1x 逻辑像素烘焙（柔光无高频细节，HiDPI 下肉眼看不出）；
/// 单边超过 [_maxSide] 等比缩小，避免大窗口下显存无上限。
class _Bake {
  static final Map<String, Image> _cache = <String, Image>{};
  static const int _max = 40;
  static const int _maxSide = 2048;

  static Image bake(
    String key,
    Size logical,
    double pad,
    void Function(Canvas c) draw,
  ) {
    final w = logical.width + pad * 2;
    final h = logical.height + pad * 2;
    final k = math.min(1.0, _maxSide / math.max(w, h));
    final iw = math.max(1, (w * k).ceil());
    final ih = math.max(1, (h * k).ceil());
    if (_cache.length >= _max) {
      for (final old in _cache.values) {
        old.dispose();
      }
      _cache.clear();
    }
    final rec = PictureRecorder();
    final c = Canvas(rec);
    c.scale(k, k);
    c.translate(pad, pad);
    draw(c);
    final Image img = rec.endRecording().toImageSync(iw, ih);
    _cache[key] = img;
    return img;
  }

  static Image? peek(String key) => _cache[key];

  /// 把烘焙纹理贴回逻辑位置：形状原点为 [at]，向外各留 [pad]。
  static void blit(
    Canvas canvas,
    Image img,
    Size logical,
    double pad,
    Offset at,
    Paint paint,
  ) {
    final dst = Rect.fromLTWH(
      at.dx - pad,
      at.dy - pad,
      logical.width + pad * 2,
      logical.height + pad * 2,
    );
    canvas.drawImageRect(
      img,
      Rect.fromLTWH(0, 0, img.width.toDouble(), img.height.toDouble()),
      dst,
      paint,
    );
  }
}

class _SquircleShadow extends CustomPainter {
  final List<BoxShadow> shadows;
  final double radius;
  const _SquircleShadow(this.shadows, this.radius);

  @override
  void paint(Canvas canvas, Size size) {
    if (shadows.isEmpty || size.isEmpty) return;
    // 阴影画到卡片外：offset 向下 + blur 外扩，pad 取各层的上界。
    var pad = 0.0;
    for (final s in shadows) {
      pad = math.max(
        pad,
        s.offset.dx.abs() + s.offset.dy.abs() + s.spreadRadius.abs() + s.blurRadius,
      );
    }
    if (pad <= 0) return;
    final key = '$pad|${size.width}|${size.height}|$radius|${shadows.join(',')}';
    var img = _Bake.peek(key);
    if (img == null) {
      final base = Offset.zero & size;
      img = _Bake.bake(key, size, pad, (c) {
        for (final s in shadows) {
          final rect = base.inflate(s.spreadRadius).shift(s.offset);
          final paint = Paint()..color = s.color;
          if (s.blurRadius > 0) {
            paint.maskFilter = MaskFilter.blur(BlurStyle.normal, s.blurRadius / 2);
          }
          c.drawPath(squirclePath(rect, radius), paint);
        }
      });
    }
    _Bake.blit(canvas, img, size, pad, Offset.zero, Paint());
  }

  @override
  bool shouldRepaint(covariant _SquircleShadow old) =>
      old.radius != radius || old.shadows != shadows;
}

/// iOS 27 液态玻璃 + 澎湃 OS 4 布局 + Win11 云母 / Win7 Aero 混搭
class AppTheme {
  /// 动态取色的种子：启动时从系统强调色读，读不到就用品牌蓝。
  static Color seed = const Color(0xFF2F7BFF);
  static const Color fallbackSeed = Color(0xFF2F7BFF);

  static void setSeed(Color c) => seed = c;

  static ThemeData light() => _base(Brightness.light, seed);
  static ThemeData dark() => _base(Brightness.dark, seed);

  static ThemeData _base(Brightness b, Color seed) {
    final isDark = b == Brightness.dark;
    return ThemeData(
      useMaterial3: true,
      brightness: b,
      colorSchemeSeed: seed,
      // 不能是 transparent：Scaffold、Dialog 的默认底色都从这里取，
      // 写成透明以后，凡是没自己画底色的页面（OOBE、安装向导）一律透出桌面。
      scaffoldBackgroundColor:
          isDark ? const Color(0xFF14171D) : const Color(0xFFF4F7FB),
      fontFamily: Ui.fontPath.value.isNotEmpty ? 'QwCustomFont' : 'NotoSansSC',
      // 只挂一个 NotoSansSC 太单薄：这个子集字体不含 emoji、部分数学符号和生僻标点，
      // 遇到就走 .notdef（豆腐块）或者引擎的缺字形回退 —— 用户看到的就是文字下面
      // 的怪线条。补上系统自带的中英文字体做兜底。
      fontFamilyFallback: const [
        'Microsoft YaHei',
        'Microsoft YaHei UI',
        'Segoe UI',
        'Noto Sans CJK SC',
        'Arial',
      ],
      textTheme: _cleanTextTheme(
        ThemeData(brightness: b).textTheme.apply(
          fontFamilyFallback: const ['Microsoft YaHei', 'Segoe UI', 'Arial'],
          bodyColor: isDark ? Colors.white : const Color(0xFF14171C),
          displayColor: isDark ? Colors.white : const Color(0xFF14171C),
          // 全局兜底：任何继承下来的下划线（含双线）统统清掉。
          decoration: TextDecoration.none,
        ),
        isDark,
      ),
    );
  }

  /// 把 TextTheme 里每一个样式的装饰都清干净。
  /// 只靠 .apply(decoration: none) 有一层隐患：Material 的 Typography 在合并时
  /// 可能把 decorationStyle / decorationColor 带回来，于是「双黄线」又出现。
  /// 这里逐个 copyWith，把三件套一起压成 none / transparent / solid。
  static TextTheme _cleanTextTheme(TextTheme t, bool isDark) {
    TextStyle? f(TextStyle? s) => s?.copyWith(
          decoration: TextDecoration.none,
          decorationColor: Colors.transparent,
          decorationStyle: TextDecorationStyle.solid,
          // 柔边：极轻的同色阴影把字形外缘化开一点，不是投影。
          shadows: [
            Shadow(
              color: Colors.black.withOpacity(isDark ? 0.45 : 0.10),
              blurRadius: 3.0,
              offset: const Offset(0, 1),
            ),
          ],
        );
    return TextTheme(
      displayLarge: f(t.displayLarge),
      displayMedium: f(t.displayMedium),
      displaySmall: f(t.displaySmall),
      headlineLarge: f(t.headlineLarge),
      headlineMedium: f(t.headlineMedium),
      headlineSmall: f(t.headlineSmall),
      titleLarge: f(t.titleLarge),
      titleMedium: f(t.titleMedium),
      titleSmall: f(t.titleSmall),
      bodyLarge: f(t.bodyLarge),
      bodyMedium: f(t.bodyMedium),
      bodySmall: f(t.bodySmall),
      labelLarge: f(t.labelLarge),
      labelMedium: f(t.labelMedium),
      labelSmall: f(t.labelSmall),
    );
  }

  static BoxDecoration background(Brightness b) {
    final isDark = b == Brightness.dark;
    final s = currentMatStyle();

    // auto 档实际上是「省 GPU 模式」：窗口走 WindowEffect.solid，没有系统材质托底。
    // 之前这里还按「底下有 Mica」的假设只叠 0.30 透明度，结果窗口底色一透到底，
    // 整窗看起来就是透明的。auto 必须自己画不透明底。
    if (s == MatStyle.auto) {
      return BoxDecoration(
        color: isDark ? const Color(0xFF14171D) : const Color(0xFFF4F7FB),
      );
    }

    // mica：真的有系统 Mica 在下面，这里只叠一层很淡的色调
    if (s == MatStyle.mica) {
      return BoxDecoration(
        gradient: LinearGradient(
          begin: Alignment.topLeft,
          end: Alignment.bottomRight,
          colors: isDark
              ? [
                  const Color(0xFF141821).withOpacity(0.30),
                  const Color(0xFF0F1218).withOpacity(0.38),
                  const Color(0xFF171C26).withOpacity(0.26),
                ]
              : [
                  const Color(0xFFF7FBFF).withOpacity(0.38),
                  const Color(0xFFFDFEFF).withOpacity(0.28),
                  const Color(0xFFEAF2FF).withOpacity(0.34),
                ],
        ),
      );
    }

    // Aero：Win7 那种更透、更蓝的薄雾玻璃
    if (s == MatStyle.aero) {
      return BoxDecoration(
        gradient: LinearGradient(
          begin: Alignment.topLeft,
          end: Alignment.bottomRight,
          colors: isDark
              ? [
                  const Color(0xFF07101E).withOpacity(0.66),
                  const Color(0xFF123055).withOpacity(0.52),
                  const Color(0xFF0A1A2E).withOpacity(0.60),
                ]
              : [
                  const Color(0xFFE8F4FF).withOpacity(0.66),
                  const Color(0xFFB9DAFF).withOpacity(0.50),
                  const Color(0xFFDCEEFF).withOpacity(0.60),
                ],
        ),
      );
    }

    if (s == MatStyle.solid) {
      return BoxDecoration(
        color: isDark ? const Color(0xFF15181F) : const Color(0xFFF6F8FC),
      );
    }

    // 液态玻璃：原来那套不透明渐变，给玻璃控件当折射底
    return BoxDecoration(
      gradient: LinearGradient(
        begin: Alignment.topLeft,
        end: Alignment.bottomRight,
        colors: isDark
            ? const [Color(0xFF141821), Color(0xFF0F1218), Color(0xFF171C26)]
            : const [Color(0xFFF2F7FF), Color(0xFFFBFDFF), Color(0xFFE9F2FF)],
      ),
    );
  }

  static Color blobTop(Brightness b) => b == Brightness.dark
      ? Color.lerp(seed, Colors.black, 0.35)!.withOpacity(0.22)
      : Color.lerp(seed, Colors.white, 0.55)!.withOpacity(0.42);

  static Color blobBottom(Brightness b) => b == Brightness.dark
      ? Color.lerp(seed, Colors.black, 0.55)!.withOpacity(0.18)
      : Color.lerp(seed, Colors.white, 0.75)!.withOpacity(0.48);
}

/// 液态玻璃容器：关闭液态玻璃时退化为纯色卡片，不做模糊/折射
class LiquidGlass extends StatelessWidget {
  final Widget child;
  final double? width;
  final double? height;
  final EdgeInsetsGeometry padding;
  final double radius;
  final bool forceGlass;
  final VoidCallback? onTap;

  /// 这张卡是否自己做模糊。安装向导那种「外层一张大玻璃」，
  /// 内层卡片要传 false，否则每张卡一层全屏采样，GPU 直接翻倍。
  final bool blur;

  /// 覆盖默认填充用的渐变（按钮这类需要品牌色，但又要保留玻璃模糊与折射）
  final Gradient? gradient;

  const LiquidGlass({
    super.key,
    required this.child,
    this.width,
    this.height,
    this.padding = const EdgeInsets.all(18),
    this.radius = 24,
    this.forceGlass = false,
    this.onTap,
    this.gradient,
    this.blur = true,
  });

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    final scheme = Theme.of(context).colorScheme;
    final s = currentMatStyle();
    // auto（智能搭配）= 半透明玻璃面 + 系统 Mica 底。
    // 它不走 BackdropFilter（模糊交给 DWM），但必须保留边缘折射和扫光带，
    // 否则卡片会变成「哑光实色卡」—— 用户要的正是那几道灯带。
    // forceGlass 给安装/卸载向导用：那边没有材质设置页，必须无条件走玻璃
    final glassLike = s == MatStyle.glass || forceGlass;
    // 智能搭配 = 液态玻璃的观感 + 系统级云母/Aero 的底：
    // 窗口交给 DWM 合成（Mica/Acrylic），卡片只贴半透明玻璃面，
    // 不再对每张卡片做 BackdropFilter —— 既保留玻璃层次，又不让 GPU 翻倍。
    final autoLike = s == MatStyle.auto;
    final aeroLike = s == MatStyle.aero;
    final micaLike = s == MatStyle.mica;
    final solidLike = s == MatStyle.solid;

    // 液态玻璃开关只管玻璃档；云母和 Aero 是系统材质，不受它影响。
    // auto 也算「玻璃观感」：只开折射/光追灯带，不开逐卡 BackdropFilter。
    final glass = (glassLike || autoLike) && (forceGlass || Ui.glass.value);
    // auto 的模糊由窗口 Mica/Acrylic 提供，卡片不再各自 BackdropFilter；
    // 但安装/卸载向导是 forceGlass（全局材质可能是 auto），那边必须出玻璃。
    // 云母档不再叠 BackdropFilter：DWM 已经做了整窗 Mica，
    // 再给每张卡做一次模糊就是重复合成，用户看到的是「玻璃和云母打两层」。
    // 逐卡 BackdropFilter 是 GPU 大头：默认 QM 玻璃只保留半透明渐变 +
    // 高光/描边，不再让每张卡片各做一次全屏模糊采样。只有安装/卸载
    // 向导的 forceGlass 才开真正模糊，保证关键流程的玻璃观感。
    final blurOn = blur && forceGlass && Ui.realtimeBlur.value;

    // iPhone 式 R 角：四角统一走 squirclePath。
    // 不用 ContinuousRectangleBorder —— 它在大半径下角部偏方，
    // 视觉半径比 BorderRadius.circular 小一圈，四角还可能漏一条边，
    // 这正是「R 角一直不对」的根源。
    final clipper = SquircleClipper(radius);

    // 各档的填充、渐变与阴影
    Color? fill;
    Gradient? grad;
    List<BoxShadow> shadows;

    if (solidLike) {
      fill = isDark ? const Color(0xFF1B2029) : Colors.white;
      shadows = [
        BoxShadow(
          color: Colors.black.withOpacity(isDark ? 0.30 : 0.08),
          blurRadius: 18,
          offset: const Offset(0, 6),
        ),
      ];
    } else if (autoLike) {
      // 智能搭配：半透明玻璃面（能透出窗口的 Mica/Acrylic），顶部一道冷白高光，
      // 不做模糊、不做折射 —— 观感是玻璃，开销接近实色。
      grad = LinearGradient(
        begin: Alignment.topLeft,
        end: Alignment.bottomRight,
        colors: isDark
            ? [
                Colors.white.withOpacity(0.10),
                const Color(0xFF1A2230).withOpacity(0.46),
              ]
            : [
                Colors.white.withOpacity(0.72),
                const Color(0xFFE8F1FF).withOpacity(0.42),
              ],
        stops: const [0.0, 1.0],
      );
      shadows = [
        BoxShadow(
          color: Colors.black.withOpacity(isDark ? 0.28 : 0.07),
          blurRadius: 16,
          offset: const Offset(0, 5),
        ),
      ];
    } else if (aeroLike) {
      // Win7 Aero：顶部一道强白高光，中段蓝色雾面，底部收暗
      grad = LinearGradient(
        begin: Alignment.topCenter,
        end: Alignment.bottomCenter,
        colors: isDark
            ? [
                Colors.white.withOpacity(0.16),
                const Color(0xFF0E2440).withOpacity(0.34),
                Colors.white.withOpacity(0.05),
              ]
            : [
                Colors.white.withOpacity(0.94),
                const Color(0xFFD6EAFF).withOpacity(0.54),
                Colors.white.withOpacity(0.66),
              ],
        stops: const [0.0, 0.52, 1.0],
      );
      shadows = [
        BoxShadow(
          color: Colors.black.withOpacity(isDark ? 0.34 : 0.10),
          blurRadius: 26,
          offset: const Offset(0, 10),
        ),
        BoxShadow(
          color: Colors.white.withOpacity(isDark ? 0.10 : 0.85),
          blurRadius: 10,
          offset: const Offset(0, -4),
        ),
      ];
    } else if (micaLike) {
      // 云母：中性偏冷的半透明面，不折射、不抢背景
      grad = LinearGradient(
        begin: Alignment.topLeft,
        end: Alignment.bottomRight,
        colors: isDark
            ? [
                const Color(0xFF232933).withOpacity(0.74),
                const Color(0xFF1A1F28).withOpacity(0.66),
              ]
            : [
                Colors.white.withOpacity(0.80),
                const Color(0xFFF1F5FB).withOpacity(0.66),
              ],
      );
      shadows = [
        BoxShadow(
          color: Colors.black.withOpacity(isDark ? 0.22 : 0.06),
          blurRadius: 16,
          offset: const Offset(0, 5),
        ),
      ];
    } else {
      fill = glass
          ? null
          : (isDark ? const Color(0xFF1B2029) : Colors.white.withOpacity(0.92));
      // 玻璃档的填充必须够透，否则 BackdropFilter 模糊了背景也透不出来 —
      // 之前是 0.92 / 0.55 / 0.60 三层白，叠完等于一张白纸，所以才「质感差」。
      // 现在压到 0.62 / 0.24 / 0.30，背景的彩色光斑能透上来，
      // 亮的层次靠的是边缘反射，不是靠把面填白。
      grad = glass
          ? LinearGradient(
              begin: Alignment.topLeft,
              end: Alignment.bottomRight,
              // 再压一档：玻璃的「质感」来自背景被折射出来的层次，
              // 面填得越白越像塑料。0.34/0.14 让模糊后的背景能透上来，
              // 亮部交给下面 _Refraction 的边缘反射去做。
              // 三家的长处拼一张面：
              //  · 酷安：整面够透，靠边线立住轮廓，不靠白底
              //  · MD3 Music 6.5：用主题色做一层很淡的色调罩（tonal tint），
              //    暗色下偏蓝紫、亮色下偏奶蓝，随种子色走
              //  · 小米柔光玻璃：右上角压一层奶白柔光，边界发虚而不是发亮
              colors: isDark
                  ? [
                      Colors.white.withOpacity(0.26),
                      scheme.primary.withOpacity(0.10),
                      const Color(0xFF2A3550).withOpacity(0.30),
                    ]
                  : [
                      Colors.white.withOpacity(0.52),
                      scheme.primary.withOpacity(0.06),
                      const Color(0xFFF3F7FF).withOpacity(0.36),
                    ],
              stops: const [0.0, 0.58, 1.0],
            )
          : null;
      // 玻璃档阴影分三层，全部中性灰，不掺蓝：
      //   ① 接触阴影：很小很近，给「贴住背景」的落地感
      //   ② 中距离：主体投影
      //   ③ 环境遮蔽：大而散，模拟周围环境的暗部
      // 以前是「一层彩色大阴影」，玻璃才会显得像塑料板浮在半空。
      shadows = glass
          ? (isDark
              ? [
                  BoxShadow(
                    color: Colors.black.withOpacity(0.20),
                    blurRadius: 3,
                    offset: const Offset(0, 1),
                  ),
                  BoxShadow(
                    color: Colors.black.withOpacity(0.15),
                    blurRadius: 14,
                    offset: const Offset(0, 6),
                  ),
                  BoxShadow(
                    color: Colors.black.withOpacity(0.12),
                    blurRadius: 38,
                    offset: const Offset(0, 16),
                  ),
                  BoxShadow(
                    color: scheme.primary.withOpacity(0.16),
                    blurRadius: 30,
                    spreadRadius: -2,
                  ),
                ]
              : [
                  BoxShadow(
                    color: Colors.black.withOpacity(0.05),
                    blurRadius: 3,
                    offset: const Offset(0, 1),
                  ),
                  BoxShadow(
                    color: Colors.black.withOpacity(0.06),
                    blurRadius: 14,
                    offset: const Offset(0, 6),
                  ),
                  BoxShadow(
                    color: Colors.black.withOpacity(0.05),
                    blurRadius: 38,
                    offset: const Offset(0, 16),
                  ),
                  // 小米柔光：不是投影，是卡片自己在发光，边界糊开
                  BoxShadow(
                    color: scheme.primary.withOpacity(0.10),
                    blurRadius: 26,
                    spreadRadius: -2,
                  ),
                ])
          : [
              BoxShadow(
                color: Colors.black.withOpacity(isDark ? 0.30 : 0.08),
                blurRadius: 18,
                offset: const Offset(0, 6),
              ),
            ];
    }

    final tint = gradient;
    // 圆角必须靠 ClipPath 裁，不能用 ShapeDecoration 直接画。
    // ShapeDecoration 对 ContinuousRectangleBorder 的四角路径支持不完整，
    // 左上 / 右上 / 右下是圆的、左下角会漏成直角 —— 截图里那个缺口就是它。
    // 阴影挂在外层（不被裁），背景挂在内层（被裁），两边都正常。
    // 阴影必须和卡片同一套 squircle 路径：以前阴影挂在无圆角的矩形 BoxDecoration 上，
    // 卡片是圆角、影子是直角，四个角就会露出「方的影子边」——你说的 R 角不完美，
    // 一半是这里来的。
    Widget box = CustomPaint(
      painter: _SquircleShadow(shadows, radius),
      child: ClipPath(
        clipper: clipper,
        child: Container(
          padding: padding,
          decoration: BoxDecoration(
            color: tint != null ? null : fill,
            gradient: tint ?? grad,
            // 酷安的轮廓感：0.9px 高光边，上亮下淡，比加白底更像玻璃
            border: glass
                ? Border.all(
                    width: 0.9,
                    color: isDark
                        ? Colors.white.withOpacity(0.16)
                        : Colors.white.withOpacity(0.72),
                  )
                : null,
          ),
          child: child,
        ),
      ),
    );

    // 折射和光追都只挂在液态玻璃档；云母 / Aero / 纯色不做
    // 折射/光追也只是安装向导这类 forceGlass 大玻璃才开；
    // 主界面几十张卡片各挂一层折射/光追，GPU 会被整窗合成拖到 10%+。
    final wantRefraction = forceGlass && Ui.refraction.value;
    final wantRay = forceGlass && Ui.isOn('raytrace');
    final heavy = blurOn || wantRefraction || wantRay;

    // 关键性能闸门：只有“大块玻璃”才允许 BackdropFilter / 折射 / 光追。
    // 设置页一行一个 LiquidGlass 的做法会让几十个小卡片各开一层全屏采样，
    // 这是 Win11 上 GPU 高占用最直接的原因。小卡片保留渐变 + 描边，
    // 肉眼几乎看不出差别，但一屏能少掉几十个 painter。
    Widget decorated = box;
    if (heavy) {
      decorated = LayoutBuilder(
        builder: (context, constraints) {
          // 宽度必须够大；高度在 Column 里通常是 unbounded，不能因此误判成小卡片。
          // 有明确高度时再要求 >=130，避免设置页那种一行一个的短条也挂重特效。
          final wide =
              constraints.hasBoundedWidth && constraints.maxWidth >= 300;
          final tallEnough =
              !constraints.hasBoundedHeight || constraints.maxHeight >= 130;
          final big = wide && tallEnough;
          var b = box;
          if (blurOn && big) {
            // 液态玻璃档改走 ImageFilter.shader：中心清晰、边缘 SDF 折射 + 色散。
            // Aero/云母仍用传统 blur（它们本来就是雾面材质）。
            final shaderFilter = glass
                ? GlassShader.filter(
                    radius: radius,
                    devicePixelRatio: MediaQuery.of(context).devicePixelRatio,
                  )
                : null;
            final double sigma = aeroLike
                ? (isDark ? 22 : 28)
                : micaLike
                    ? (isDark ? 10 : 14)
                    : (isDark ? 4 : 5);
            b = ClipPath(
              clipper: clipper,
              child: BackdropFilter(
                filter: shaderFilter ??
                    ImageFilter.blur(sigmaX: sigma, sigmaY: sigma),
                child: b,
              ),
            );
          }
          if (big && (wantRefraction || wantRay)) {
            b = Stack(
              children: [
                b,
                if (wantRefraction)
                  Positioned.fill(
                    child: IgnorePointer(
                      child: ClipPath(
                        clipper: clipper,
                        child: _Refraction(radius: radius),
                      ),
                    ),
                  ),
                if (wantRay)
                  Positioned.fill(
                    child: ClipPath(
                      clipper: clipper,
                      child: _RayTrace(radius: radius),
                    ),
                  ),
              ],
            );
          }
          return b;
        },
      );
    }

    if (onTap != null) {
      return Material(
        color: Colors.transparent,
        child: InkWell(
          borderRadius: BorderRadius.circular(radius),
          onTap: onTap,
          child: decorated,
        ),
      );
    }
    return decorated;
  }
}

/// 流体按钮：澎湃 OS 4 回弹曲线
class LiquidButton extends StatefulWidget {
  final String text;
  final IconData? icon;
  final VoidCallback? onTap;
  final bool primary;

  const LiquidButton({
    super.key,
    required this.text,
    this.icon,
    this.onTap,
    this.primary = true,
  });

  @override
  State<LiquidButton> createState() => _LiquidButtonState();
}

class _LiquidButtonState extends State<LiquidButton> {
  double _scale = 1.0;

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    final enabled = widget.onTap != null;
    final primary = Theme.of(context).colorScheme.primary;

    return GestureDetector(
      onTapDown: (enabled && Ui.isOn('buttonPress'))
          ? (_) => setState(() => _scale = 0.94)
          : null,
      onTapUp: enabled
          ? (_) {
              setState(() => _scale = 1.0);
              widget.onTap!();
            }
          : null,
      onTapCancel: enabled ? () => setState(() => _scale = 1.0) : null,
      child: AnimatedScale(
        scale: _scale,
        duration: Ui.dur('buttonPress', 180),
        curve: Ui.curve('buttonPress'),
        // 按钮不再是"假玻璃"：走 LiquidGlass，跟着材质档位实时模糊 + 折射 + 光追；
        // 主按钮把动态取色后的主色渐变覆盖上去，玻璃质感还在
        child: Stack(
          clipBehavior: Clip.none,
          children: [
            // 只有主按钮才画呼吸辉光：设置页/弹窗里大量次按钮如果每个都
            // 每帧跑 MaskFilter.blur，GPU 会被这些看不见的小光斑拖死。
            if (widget.primary)
              Positioned.fill(
                child: IgnorePointer(
                  child: CustomPaint(
                    painter: _ButtonGlowPainter(color: primary),
                  ),
                ),
              ),
            LiquidGlass(
              radius: 999,
              padding: const EdgeInsets.symmetric(horizontal: 22, vertical: 13),
              forceGlass: true,
              gradient: widget.primary
                  ? LinearGradient(
                      begin: Alignment.topLeft,
                      end: Alignment.bottomRight,
                      colors: enabled
                          ? [
                              Color.lerp(primary, Colors.white, 0.28)!,
                              primary,
                              Color.lerp(primary, Colors.black, 0.24)!,
                            ]
                          : [
                              Color.lerp(primary, Colors.white, 0.48)!,
                              primary.withOpacity(0.72),
                              Color.lerp(primary, Colors.black, 0.10)!,
                            ],
                    )
                  : null,
              child: Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  if (widget.icon != null) ...[
                    Icon(
                      widget.icon,
                      size: 18,
                      color: widget.primary
                          ? Colors.white
                          : (isDark ? Colors.white : Colors.black87),
                    ),
                    const SizedBox(width: 8),
                  ],
                  Text(
                    widget.text,
                    style: TextStyle(
                      fontSize: 14.5,
                      fontWeight: FontWeight.w600,
                      color: widget.primary
                          ? Colors.white.withOpacity(enabled ? 1 : 0.6)
                          : (isDark
                              ? Colors.white.withOpacity(enabled ? 1 : 0.5)
                              : Colors.black87.withOpacity(
                                  enabled ? 1 : 0.4,
                                )),
                    ),
                  ),
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}

/// 按钮背后的呼吸辉光：只重绘，不重建按钮。
class _ButtonGlowPainter extends CustomPainter {
  _ButtonGlowPainter({required this.color})
      : super(repaint: Listenable.merge([Ui.tick, Ui.on('glow')]));
  final Color color;

  @override
  void paint(Canvas canvas, Size size) {
    if (!Ui.isOn('glow')) return;
    final t = Ui.tick.value;
    // 基础呼吸 + 声音峰值叠加：有音乐时辉光跟着跳，安静时退回慢呼吸
    final level = Ui.audio.value;
    final pulse = (0.58 + 0.42 * math.sin(t * 2.05)) * (1.0 + level * 1.6);
    final rrect = RRect.fromRectAndRadius(
      Offset.zero & size,
      Radius.circular(size.height / 2),
    );
    for (var i = 0; i < 2; i++) {
      final inflate = 1.5 + i * 2.0;
      final sigma = 10.0 + i * 6.0;
      // 模糊的可见范围约 3σ。
      final pad = inflate + sigma * 3.0;
      final key = 'glow|$pad|${size.width}|${size.height}|$i';
      var img = _Bake.peek(key);
      if (img == null) {
        img = _Bake.bake(key, size, pad, (c) {
          c.drawRRect(
            rrect.inflate(inflate),
            Paint()
              ..color = const Color(0xFFFFFFFF)
              ..maskFilter = MaskFilter.blur(BlurStyle.normal, sigma),
          );
        });
      }
      // 形状和模糊固定、只有透明度在呼吸：烘焙成白色纹理，运行时用 modulate
      // 着色并调 alpha。两次 MaskFilter.blur 换成两次纹理采样。
      _Bake.blit(
        canvas,
        img,
        size,
        pad,
        Offset.zero,
        Paint()
          ..colorFilter = ColorFilter.mode(
            color.withOpacity((0.26 - i * 0.09) * pulse),
            BlendMode.modulate,
          ),
      );
    }
  }

  @override
  bool shouldRepaint(covariant _ButtonGlowPainter old) => old.color != color;
}

/// 弥散光斑
class LiquidBlob extends StatelessWidget {
  final Color color;
  final double size;

  const LiquidBlob({super.key, required this.color, required this.size});

  @override
  Widget build(BuildContext context) {
    return IgnorePointer(
      child: Container(
        width: size,
        height: size,
        decoration: BoxDecoration(
          shape: BoxShape.circle,
          gradient: RadialGradient(colors: [color, color.withOpacity(0.0)]),
        ),
      ),
    );
  }
}

/// 粒子层：关闭时不渲染
class ParticleLayer extends StatefulWidget {
  final int count;
  const ParticleLayer({super.key, this.count = 14});
  @override
  State<ParticleLayer> createState() => _ParticleLayerState();
}

/// 鸿蒙 7「沉浸光感」粒子两种形态：
/// ① 拖动/滑动时沿指针路径留下跟随光粒（700ms 淡出）；
/// ② 点按处喷出一小撮光粒，先轻扬再像细沙下坠消散（900ms）。
/// 没有粒子时控制器停着，零重绘。
class _ParticleLayerState extends State<ParticleLayer>
    with TickerProviderStateMixin {
  late final AnimationController _c = AnimationController(
    vsync: this,
    duration: const Duration(milliseconds: 900),
  );
  // 鸿蒙式拖动光粒：记录最近 700ms 的指针点，按年龄淡出
  late final AnimationController _trailC = AnimationController(
    vsync: this,
    duration: const Duration(milliseconds: 700),
  );
  final List<(Offset, double)> _trail = [];
  int _trailSeq = 0;
  Offset _origin = Offset.zero;
  int _seq = 0;

  @override
  void initState() {
    super.initState();
    _seq = Ui.burstSeq.value;
    Ui.burstSeq.addListener(_onBurst);
    _trailSeq = Ui.trailSeq.value;
    Ui.trailSeq.addListener(_onTrail);
  }

  void _onTrail() {
    if (!mounted) return;
    if (!Ui.isOn('particles')) return;
    if (Ui.trailSeq.value == _trailSeq) return;
    _trailSeq = Ui.trailSeq.value;
    final now = DateTime.now().millisecondsSinceEpoch.toDouble();
    _trail.add((Ui.trailAt.value, now));
    // 只留 700ms 内的点，最多 40 个
    _trail.removeWhere((e) => now - e.$2 > 700);
    if (_trail.length > 40) _trail.removeAt(0);
    if (!_trailC.isAnimating) {
      _trailC.forward(from: 0);
    }
  }

  void _onBurst() {
    if (!mounted) return;
    if (!Ui.isOn('particles')) return;
    if (Ui.burstSeq.value == _seq) return;
    _seq = Ui.burstSeq.value;
    _origin = Ui.burstAt.value;
    _c.forward(from: 0);
  }

  @override
  void dispose() {
    Ui.burstSeq.removeListener(_onBurst);
    Ui.trailSeq.removeListener(_onTrail);
    _c.dispose();
    _trailC.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    if (!Ui.particles.value) return const SizedBox.shrink();
    final dark = Theme.of(context).brightness == Brightness.dark;
    return IgnorePointer(
      child: RepaintBoundary(
        child: CustomPaint(
          painter: _BurstPainter(
            _c,
            _origin,
            widget.count,
            dark,
            trailC: _trailC,
            trail: _trail,
          ),
          size: Size.infinite,
        ),
      ),
    );
  }
}

/// 单颗粒子的固定参数：出生延迟、散开方向、横向散开半径、上浮/下坠量、
/// 飘移幅度、半径、冷暖色。全部由固定种子一次抽出，动画期间不再变。
class _Particle {
  final double delay;
  final double cosA;
  final double sinA;
  final double spread;
  final double lift;
  final double fall;
  final double swayAmp;
  final double swayPhase;
  final double radius;
  final bool warm;

  const _Particle({
    required this.delay,
    required this.cosA,
    required this.sinA,
    required this.spread,
    required this.lift,
    required this.fall,
    required this.swayAmp,
    required this.swayPhase,
    required this.radius,
    required this.warm,
  });
}

class _BurstPainter extends CustomPainter {
  final Animation<double> c;
  final Offset origin;
  final int count;
  final bool dark;
  final AnimationController trailC;
  final List<(Offset, double)> trail;
  _BurstPainter(
    this.c,
    this.origin,
    this.count,
    this.dark, {
    required this.trailC,
    required this.trail,
  }) : super(repaint: Listenable.merge([c, trailC]));

  // 粒子参数只在粒子数变化时算一次。
  // 以前每帧 new Random(固定种子) 再抽 14×7 个随机数 —— 种子固定所以
  // 结果相同，但每帧重抽一遍纯属浪费，而且 Random 对象每帧新建。
  static final Map<int, List<_Particle>> _paramCache = {};

  // 两层圆各用一个 Paint，每帧只改 color，不重新 new。
  // 14 颗粒子每帧 28 个 Paint，拖动时再加最多 80 个，全是垃圾对象。
  final Paint _glowPaint = Paint()..blendMode = BlendMode.plus;
  final Paint _corePaint = Paint()..blendMode = BlendMode.plus;
  final Paint _trailGlow = Paint()..blendMode = BlendMode.plus;
  final Paint _trailCore = Paint();

  List<_Particle> _params() {
    final hit = _paramCache[count];
    if (hit != null) return hit;
    final rnd = math.Random(0x51F7 + count);
    // 抽取顺序必须和改造前逐项一致（delay → 角度 → spread → lift → fall
    // → sway → 半径）：固定种子下顺序一变，每颗粒子的落点就全变了。
    final out = List<_Particle>.generate(count, (i) {
      final delay = rnd.nextDouble() * 0.22;
      final a = rnd.nextDouble() * math.pi * 2;
      final spread = 4 + rnd.nextDouble() * 18;
      final lift = (6 + rnd.nextDouble() * 10) * 2;
      final fall = 34 + rnd.nextDouble() * 58;
      final swayAmp = 3 + rnd.nextDouble() * 4;
      final radius = 1.0 + rnd.nextDouble() * 1.9;
      return _Particle(
        delay: delay,
        cosA: math.cos(a),
        sinA: math.sin(a),
        spread: spread,
        lift: lift,
        fall: fall,
        swayAmp: swayAmp,
        swayPhase: a * 2,
        radius: radius,
        warm: i.isEven,
      );
    });
    if (_paramCache.length >= 4) _paramCache.clear();
    _paramCache[count] = out;
    return out;
  }

  /// 鸿蒙 7 拖动光粒：沿着指针路径留下细碎光点，700ms 内淡出
  void _paintTrail(Canvas canvas) {
    if (trail.isEmpty) return;
    final now = DateTime.now().millisecondsSinceEpoch.toDouble();
    for (final e in trail) {
      final age = ((now - e.$2) / 700).clamp(0.0, 1.0);
      final fade = (1 - age) * (1 - age);
      if (fade <= 0.02) continue;
      final p = e.$1;
      final jitter = math.sin(p.dx * 0.07 + p.dy * 0.05) * 2.2;
      canvas.drawCircle(
        p + Offset(jitter, jitter * 0.5),
        5.2 * (0.6 + 0.4 * (1 - age)),
        _trailGlow..color = const Color(0xFF9BDCFF).withOpacity(0.16 * fade),
      );
      canvas.drawCircle(
        p + Offset(jitter, jitter * 0.5),
        1.6,
        _trailCore..color = Colors.white.withOpacity(0.75 * fade),
      );
    }
  }

  @override
  void paint(Canvas canvas, Size size) {
    _paintTrail(canvas);
    final t = c.value;
    if (t <= 0 || t >= 1) return;
    for (final pt in _params()) {
      // 粒子消散（鸿蒙式细沙下坠）：先从指尖小范围散开、略微上浮，
      // 随后像沙子一样受重力簌簌下沉，越落越细，最后熄灭。
      final p = ((t - pt.delay) / (1 - pt.delay)).clamp(0.0, 1.0);
      if (p <= 0) continue;
      // 轻微上浮后就转为下坠
      final lift = pt.lift * p * (1 - p);
      final fall = pt.fall * p * p;
      final sway = math.sin(pt.swayPhase + p * 5) * pt.swayAmp * p;
      final pos = origin +
          Offset(
            pt.cosA * pt.spread * p + sway,
            pt.sinA * pt.spread * 0.6 * p - lift + fall,
          );
      final fade = (1 - p) * (1 - p) * (1 - p * 0.35);
      final r = pt.radius * (0.75 + 0.25 * (1 - p));
      final col = pt.warm ? const Color(0xFFFFE7C2) : const Color(0xFF8FD8FF);
      // 两层实心圆：外层柔光、内层白芯（不用 RadialGradient shader，
      // 14 颗就是 14 个 shader，Win11 核显上直接掉帧）。
      canvas.drawCircle(
        pos,
        r * 2.4,
        _glowPaint..color = col.withOpacity((dark ? 0.18 : 0.13) * fade),
      );
      canvas.drawCircle(
        pos,
        r,
        _corePaint..color = Colors.white.withOpacity(0.60 * fade),
      );
    }
  }

  @override
  bool shouldRepaint(covariant _BurstPainter old) =>
      old.origin != origin || old.dark != dark || old.count != count;
}

/// 页面标题
class PageTitle extends StatelessWidget {
  final String title;
  final String subtitle;
  final Widget? trailing;

  const PageTitle({
    super.key,
    required this.title,
    required this.subtitle,
    this.trailing,
  });

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    return Row(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                title,
                style: const TextStyle(
                  fontSize: 24,
                  fontWeight: FontWeight.w700,
                  height: 1.2,
                ),
              ),
              const SizedBox(height: 6),
              Text(
                subtitle,
                style: TextStyle(
                  fontSize: 13,
                  color: isDark
                      ? Colors.white.withOpacity(0.55)
                      : Colors.black.withOpacity(0.50),
                ),
              ),
            ],
          ),
        ),
        if (trailing != null) trailing!,
      ],
    );
  }
}

/// 数字滚动计数：值变了之后从旧值滚到新值，不是直接跳变。
///
/// 用 TweenAnimationBuilder 而非常驻 AnimationController：
/// 动画结束后它不再持有 ticker，不会像常驻控制器那样即使值没变也每帧空转。
/// 开关关掉时 duration 为 0，等于直接显示终值。
class CountUpText extends StatelessWidget {
  final int value;
  final TextStyle? style;
  final String Function(int)? format;

  const CountUpText({
    super.key,
    required this.value,
    this.style,
    this.format,
  });

  @override
  Widget build(BuildContext context) {
    final fmt = format ?? (int v) => '$v';
    return TweenAnimationBuilder<double>(
      tween: Tween<double>(begin: 0, end: value.toDouble()),
      duration: Ui.dur('cardEntrance', 700),
      // 不能用 Ui.soft（cubic-bezier 0.22,1,0.36,1）：前 20% 的时间就走完
      // 一半数字，700ms 的滚动一闪就没了。数字滚动要的是「前快后慢但看得见」，
      // easeOutQuad 在一半时间点才走到 75%，每一位数字的变化都落在眼里。
      curve: Curves.easeOutQuad,
      builder: (_, v, __) => Text(fmt(v.round()), style: style),
    );
  }
}

/// 骨架占位条：数据还没读回来时垫在数字/文字的位置，
/// 读回来之后由调用方换成真内容。比先显示「—」再跳成数字顺得多。
///
/// 只画一条带缓慢移动的高光，不做任何模糊采样 —— 骨架屏是加载期出现的东西，
/// 这时候磁盘最忙，再给每条骨架加 BackdropFilter 只会让首屏更卡。
class SkeletonBar extends StatefulWidget {
  final double width;
  final double height;
  final double radius;

  const SkeletonBar({
    super.key,
    this.width = double.infinity,
    this.height = 14,
    this.radius = 8,
  });

  @override
  State<SkeletonBar> createState() => _SkeletonBarState();
}

class _SkeletonBarState extends State<SkeletonBar>
    with SingleTickerProviderStateMixin {
  late final AnimationController _c = AnimationController(
    vsync: this,
    duration: const Duration(milliseconds: 1100),
  );

  @override
  void initState() {
    super.initState();
    if (Ui.isOn('cardEntrance') && !Ui.lowGpu.value) {
      _c.repeat();
    }
  }

  @override
  void dispose() {
    _c.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    final base = isDark
        ? Colors.white.withOpacity(0.07)
        : Colors.black.withOpacity(0.06);
    final hi = isDark
        ? Colors.white.withOpacity(0.16)
        : Colors.black.withOpacity(0.12);
    return AnimatedBuilder(
      animation: _c,
      builder: (_, __) {
        final t = _c.value;
        return Container(
          width: widget.width,
          height: widget.height,
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(widget.radius),
            // 高光带宽度 = 半个容器宽，从左侧外扫到右侧外。
            // 之前带宽写成 2 倍容器宽：统计卡里的骨架条只有 56px，
            // 带比容器还宽一倍，整条就只剩缓慢明暗变化，看不出「一道光扫过」。
            // 相对坐标里 [-1,1] 是整个容器，end-begin=1 即半宽。
            gradient: LinearGradient(
              begin: Alignment(-1 + 2 * t, 0),
              end: Alignment(2 * t, 0),
              colors: [base, hi, base],
            ),
          ),
        );
      },
    );
  }
}

/// 光影折射：边缘色散 + 沿边扫过的高光带（视觉模拟，非采样背景）
/// 折射层：色散 + 扫光 + 高光，全部跟着鼠标走（实时动态）
class _Refraction extends StatefulWidget {
  final double radius;
  const _Refraction({required this.radius});

  @override
  State<_Refraction> createState() => _RefractionState();
}

class _RefractionState extends State<_Refraction> {
  /// 指针在卡片内的局部坐标；移出卡片置空，回退到静态高光。
  /// 用 ValueNotifier 而不是 setState：鼠标移动时只重绘这一层，
  /// 不再重建整张卡片和它的文字/图标子树。
  final ValueNotifier<Offset?> _pos = ValueNotifier<Offset?>(null);

  /// 静态几何缓存在 State 上而不是 painter 上：painter 每次 build 都会
  /// 重新 new，缓存跟着一起丢；State 的生命周期跟卡片一样长。
  final _RefractionGeo _geo = _RefractionGeo();

  @override
  void dispose() {
    _pos.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    return MouseRegion(
      onHover: (e) {
        if (!Ui.isOn('refraction')) return;
        _pos.value = e.localPosition;
      },
      onExit: (_) {
        if (_pos.value != null) _pos.value = null;
      },
      child: RepaintBoundary(
        child: CustomPaint(
          painter: _RefractionPainter(
            radius: widget.radius,
            dark: isDark,
            sweep: Ui.isOn('sweep'),
            pointer: _pos,
            geo: _geo,
          ),
          size: Size.infinite,
        ),
      ),
    );
  }
}

/// 折射层的静态几何缓存。
///
/// 5 条 squircle 路径、折射带的 Path.combine 布尔运算、3 个渐变 shader
/// 全都只跟「尺寸 + 圆角 + 明暗」有关，跟鼠标位置无关。
/// 以前鼠标每动一下就整套重算一遍 —— Path.combine 是曲线求交，
/// 是这一层里最贵的 CPU 开销。缓存后指针移动只重算色散偏移方向。
class _RefractionGeo {
  Size? _size;
  double? _radius;
  bool? _dark;

  Path? path;
  Path? inner;
  Path? facet;
  Path? band;
  Shader? specular;
  Shader? body;
  Shader? bandShader;

  /// 尺寸/圆角/明暗没变就返回 false，调用方直接用缓存
  bool ensure(Size size, double radius, bool dark) {
    if (_size == size && _radius == radius && _dark == dark) return false;
    _size = size;
    _radius = radius;
    _dark = dark;
    final rect = Offset.zero & size;
    path = squirclePath(rect, radius);
    inner = squirclePath(rect.deflate(0.6), math.max(radius - 1.2, 1.0));
    facet = squirclePath(rect.deflate(0.8), math.max(radius - 0.8, 1.0));
    // 厚玻璃的折射带：外圈减内圈，形状跟外层同一条 squircle
    band = Path.combine(
      PathOperation.difference,
      squirclePath(rect.deflate(1.0), math.max(radius - 1.0, 1.0)),
      squirclePath(rect.deflate(11.0), math.max(radius - 11.0, 1.0)),
    );
    specular = LinearGradient(
      begin: Alignment.topLeft,
      end: Alignment.bottomRight,
      colors: dark
          ? [
              Colors.white.withOpacity(0.52),
              Colors.white.withOpacity(0.16),
              Colors.white.withOpacity(0.04),
              Colors.white.withOpacity(0.22),
            ]
          : [
              Colors.white.withOpacity(0.98),
              Colors.white.withOpacity(0.52),
              Colors.white.withOpacity(0.16),
              Colors.white.withOpacity(0.72),
            ],
      stops: const [0.0, 0.34, 0.66, 1.0],
    ).createShader(rect);
    body = LinearGradient(
      begin: Alignment.topCenter,
      end: Alignment.bottomCenter,
      colors: [
        Colors.white.withOpacity(dark ? 0.16 : 0.40),
        Colors.white.withOpacity(0.0),
        Colors.black.withOpacity(dark ? 0.20 : 0.07),
      ],
      stops: const [0.0, 0.46, 1.0],
    ).createShader(rect);
    bandShader = LinearGradient(
      begin: Alignment.topLeft,
      end: Alignment.bottomRight,
      colors: dark
          ? [
              Colors.white.withOpacity(0.13),
              Colors.white.withOpacity(0.02),
              Colors.white.withOpacity(0.10),
            ]
          : [
              Colors.white.withOpacity(0.30),
              Colors.white.withOpacity(0.04),
              Colors.white.withOpacity(0.16),
            ],
      stops: const [0.0, 0.52, 1.0],
    ).createShader(rect);
    return true;
  }
}

class _RefractionPainter extends CustomPainter {
  final double radius;
  final bool dark;
  final bool sweep;
  final ValueListenable<Offset?> pointer;
  final _RefractionGeo geo;

  _RefractionPainter({
    required this.radius,
    required this.dark,
    required this.sweep,
    required this.pointer,
    required this.geo,
  }) : super(repaint: Listenable.merge([pointer, if (sweep) Ui.tick]));

  @override
  void paint(Canvas canvas, Size size) {
    // 形状必须跟 LiquidGlass 外层完全一致：外层用的是 ContinuousRectangleBorder
    // （苹果式连续曲率 squircle），这里若用 RRect 普通圆角，
    // 高光描边就会跟卡片边缘对不齐，四角出现错位毛刺 —— 也就是「圆角处理不行」。
    // 跟 LiquidGlass 用同一个 squirclePath，四角和边缘才能严丝合缝
    // 静态几何走缓存：尺寸/圆角/明暗不变就不重算
    geo.ensure(size, radius, dark);
    final path = geo.path!;
    final innerPath = geo.inner!;

    // 指针位置归一化到 -1..1；没有指针就退回左上角那套静态效果
    final pointerPos = pointer.value;
    final p = pointerPos ?? Offset(size.width * 0.16, size.height * 0.10);
    final nx = size.width == 0 ? 0.0 : (p.dx / size.width - 0.5) * 2.0;
    final ny = size.height == 0 ? 0.0 : (p.dy / size.height - 0.5) * 2.0;

    // 1. 边缘色散：真玻璃的色散只在边缘极窄的一线，而且要非常淡。
    //    以前 2.0px 宽 + 0.28 透明度会看起来像「彩色描边」，那是塑料感。
    final dist = math.sqrt(nx * nx + ny * ny).clamp(0.0, 1.0).toDouble();
    final amp = 0.35 + 0.55 * dist;
    var dirX = nx;
    var dirY = ny;
    if (dirX == 0 && dirY == 0) {
      dirX = 1.0;
      dirY = 0.6;
    }
    final norm = math.sqrt(dirX * dirX + dirY * dirY);
    final ux = dirX / norm;
    final uy = dirY / norm;

    // 真玻璃的色散是一条很窄、很糊的光边，不是三色描边。
    // 三道 0.7px + 模糊 2.4 叠加后，肉眼看到的是一条暖白↔冷白渐变的光晕，
    // 只有贴近看才能分出RGB偏移，这才是折射而不是「彩色边框」。
    final offsets = [
      (const Color(0xFFFF6B6B), Offset(ux * amp * 1.6, uy * amp * 1.6)),
      (const Color(0xFF6BE3FF), Offset(-ux * amp * 1.2, -uy * amp * 1.2)),
      (const Color(0xFFFFFFFF), Offset(0, -amp * 0.4)),
    ];
    for (final (color, off) in offsets) {
      final paint = Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 0.9
        ..maskFilter = const MaskFilter.blur(BlurStyle.normal, 2.4)
        ..color = color.withOpacity(dark ? 0.09 : 0.11);
      canvas.save();
      canvas.translate(off.dx, off.dy);
      canvas.drawPath(path, paint);
      canvas.restore();
    }

    // 1.2 镜面描边：苹果液态玻璃只有「白色高光」这一道边，
    //     角度固定从左上打来，上沿最亮、两侧渐弱、下沿最暗。
    //     这里不用彩虹 SweepGradient —— 整圈彩光旋转是廉价感的最大来源，
    //     真玻璃不会自己发出彩色光，它只反射环境。
    canvas.drawPath(
      innerPath,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.0
        ..shader = geo.specular,
    );

    // 1.5 玻璃切面：边缘一圈极细白线，做出玻璃厚度。
    // 这里原来用 RRect（普通圆弧），跟外层的 squircle 对不上，
    // 四个角会出现「圆弧盖在 squircle 上」的错位毛刺 —— 也换成 squirclePath。
    canvas.drawPath(
      geo.facet!,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.2
        ..color = Colors.white.withOpacity(dark ? 0.14 : 0.55),
    );

    // 1.6 厚玻璃内高光：上沿亮、下沿压暗，iOS 27 那种立体感
    canvas.save();
    canvas.clipPath(path);
    canvas.drawRect(Offset.zero & size, Paint()..shader = geo.body);
    canvas.restore();

    // 1.7 玻璃厚度：沿边 10px 的折射带。
    // 这一圈是「厚玻璃」和「一张贴纸」的分界：光从边缘进入玻璃后
    // 会在内壁反射一次，形成一圈比中心亮、且方向可辨的窄带。
    // 用 Path 做差集，形状仍然跟外层同一条 squircle，四角不会错位。
    canvas.drawPath(geo.band!, Paint()..shader = geo.bandShader);

    // 2. 指针柔光：范围压到短边的 40% 以内，且中心透明度很低。
    //
    //    以前这里是 `r = max(w,h) * 0.52` + `drawCircle`，
    //    780 宽的卡片上等于画一个直径 800 的实心圆，透出来就是一块灰斑 ——
    //    截图里「安装选项左上那个圆」「开始安装右下那个圆」就是它。
    //    真玻璃的亮来自边缘反射，不是中间一团光。
    if (pointerPos != null) {
      final r = math.min(size.width, size.height) * 0.40;
      final glow = Paint()
        ..shader = RadialGradient(
          colors: [
            Colors.white.withOpacity(dark ? 0.07 : 0.14),
            Colors.white.withOpacity(0.0),
          ],
          stops: const [0.0, 1.0],
        ).createShader(Rect.fromCircle(center: pointerPos, radius: r));
      canvas.save();
      canvas.clipPath(path);
      canvas.drawCircle(pointerPos, r, glow);
      canvas.restore();
    }

    // 3. 折射扫光带：沿卡片边缘走一圈的窄高光，8 秒转一圈。
    //    这个开关以前是失效的 —— sweep 字段只传进来、进了 shouldRepaint，
    //    paint 里完全没用它，设置里开了和没开一模一样。
    //    做得很克制：只有一道白光、带宽带占圆周 6%、转得慢。
    //    玻璃表面干净才有质感，整圈彩光旋转是廉价感的来源，这里不用彩色。
    if (sweep) {
      final t = (Ui.tick.value / 8) % 1.0;
      final sweepShader = SweepGradient(
        colors: [
          Colors.white.withOpacity(0.0),
          Colors.white.withOpacity(dark ? 0.50 : 0.80),
          Colors.white.withOpacity(0.0),
        ],
        stops: const [0.0, 0.05, 0.10],
        transform: GradientRotation(t * 2 * math.pi - math.pi / 2),
      ).createShader(Offset.zero & size);
      canvas.drawPath(
        path,
        Paint()
          ..style = PaintingStyle.stroke
          ..strokeWidth = 2.0
          ..shader = sweepShader
          ..maskFilter = const MaskFilter.blur(BlurStyle.normal, 1.2),
      );
    }
  }

  @override
  bool shouldRepaint(covariant _RefractionPainter old) =>
      old.dark != dark || old.sweep != sweep || old.radius != radius;
}

/// 呼吸型动态光效
///
/// - 软件内：受设置开关控制，默认关闭
/// - 安装 / 卸载：`forceOn: true` 强制开启，那边没有开关
/// 光追反射层：光线打到玻璃表面后的镜面反射、多次内反射、焦散聚光、
/// 表面微观起伏高光。纯 Canvas 近似，不吃 GPU 光追硬件。
class _RayTrace extends StatelessWidget {
  final double radius;
  const _RayTrace({required this.radius});

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    // 只有大块玻璃才开光追：设置页那种列表每行都是一个 LiquidGlass，
    // 几十个 painter 一起跑会拖帧，小块直接不挂。
    return LayoutBuilder(
      builder: (ctx, c) {
        if (c.maxWidth < 420 || c.maxHeight < 200)
          return const SizedBox.shrink();
        return IgnorePointer(
          child: RepaintBoundary(
            // 全部大卡片共用 Ui.tick 一个时钟，不再每张卡各开一个
            // AnimationController + vsync。
            child: CustomPaint(
              painter: _RayTracePainter(radius: radius, dark: isDark),
              size: Size.infinite,
            ),
          ),
        );
      },
    );
  }
}

class _RayTracePainter extends CustomPainter {
  final double radius;
  final bool dark;

  _RayTracePainter({required this.radius, required this.dark})
      : super(repaint: Ui.tick);

  // 静态几何按「尺寸+圆角+明暗」缓存。
  // 卡片本身是 StatelessWidget，每次 build 都会 new 一个 painter，
  // 所以缓存只能放静态区；条目到上限就整体清空，
  // 避免尺寸不断变化的卡片把缓存撑大。
  static final Map<String, (Path, Shader)> _geo = {};

  (Path, Shader) _geoFor(Size size) {
    final key = '${size.width.toInt()}x${size.height.toInt()}:$radius:$dark';
    final hit = _geo[key];
    if (hit != null) return hit;
    if (_geo.length >= 8) _geo.clear();
    final rect = Offset.zero & size;
    final v = (
      squirclePath(rect, radius),
      LinearGradient(
        begin: Alignment.topLeft,
        end: Alignment.bottomRight,
        colors: [
          Colors.white.withOpacity(dark ? 0.16 : 0.50),
          Colors.white.withOpacity(dark ? 0.05 : 0.14),
          Colors.white.withOpacity(0.0),
        ],
        stops: const [0.0, 0.45, 1.0],
      ).createShader(rect),
    );
    _geo[key] = v;
    return v;
  }

  @override
  void paint(Canvas canvas, Size size) {
    if (size.isEmpty) return;
    final t = (Ui.tick.value / 9) % 1.0;
    // 这里只留一道边缘反射。
    //
    // 原来有 5 层：多次内反射的直线、扫过去的高光带、
    // 两颗沿椭圆游走的焦散光斑、整片细斜纹、绕边旋转的菲涅耳。
    // 你截图里的「两个圆点」就是那两颗焦散，
    // 「那点线段」是内反射的 drawLine，满屏细纹是 hatch 斜纹。
    // 苹果玻璃表面是干净的，这些只会让画面显脏，全部删掉。
    final (path, edgeShader) = _geoFor(size);
    canvas.drawPath(
      path,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.6
        ..shader = edgeShader,
    );

    // 主光束：一条斜切过玻璃的极淡高光，随 t 缓慢横移。
    // 真光追的反射是有方向、有形状的；原来只有一道静态描边，
    // 玻璃看起来就是「一块死的半透明板」。
    canvas.save();
    canvas.clipPath(path);
    final beamX = -size.width * 0.45 + size.width * 1.9 * t;
    final skew = size.height * 0.22;
    final beam = Path()
      ..moveTo(beamX, 0)
      ..lineTo(beamX + size.width * 0.13, 0)
      ..lineTo(beamX + size.width * 0.13 + skew, size.height)
      ..lineTo(beamX + skew, size.height)
      ..close();
    // 去掉 MaskFilter.blur(22)：这道光束的 shader 本身就是
    // 透明→白→透明的线性渐变，边缘已经是软的，再叠一层 sigma=22 的
    // 全屏模糊等于白烧 GPU，观感几乎没差别。
    final beamPaint = Paint()
      ..shader = LinearGradient(
        begin: Alignment.centerLeft,
        end: Alignment.centerRight,
        colors: [
          Colors.white.withOpacity(0.0),
          Colors.white.withOpacity(dark ? 0.05 : 0.11),
          Colors.white.withOpacity(0.0),
        ],
        stops: const [0.0, 0.5, 1.0],
      ).createShader(
        Rect.fromLTWH(beamX, 0, size.width * 0.13 + skew, size.height),
      );
    canvas.drawPath(beam, beamPaint);

    // 焦散：底部一道很淡的弧形聚光，位置固定在右下（模拟主光来自左上）
    final caustic = Path()
      ..addArc(
        Rect.fromCenter(
          center: Offset(size.width * 0.70, size.height * 1.04),
          width: size.width * 0.95,
          height: size.height * 0.52,
        ),
        math.pi * 1.08,
        math.pi * 0.62,
      );
    canvas.drawPath(
      caustic,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.8
        ..maskFilter = const MaskFilter.blur(BlurStyle.normal, 9)
        ..color = Colors.white.withOpacity(dark ? 0.08 : 0.16),
    );
    canvas.restore();
  }

  @override
  bool shouldRepaint(covariant _RayTracePainter old) =>
      old.dark != dark || old.radius != radius;
}

/// 水纹层：指针按下 / 划过时在玻璃上溅起同心水波，越往外越淡
class _Ripple {
  final Offset pos;
  final int startMs;
  final double strength;
  _Ripple(this.pos, this.startMs, this.strength);
}

class WaterRipple extends StatefulWidget {
  final int maxRipples;
  const WaterRipple({super.key, this.maxRipples = 10});

  @override
  State<WaterRipple> createState() => _WaterRippleState();
}

class _WaterRippleState extends State<WaterRipple> {
  final List<_Ripple> _rs = [];
  final ValueNotifier<int> _frame = ValueNotifier<int>(0);
  Timer? _timer;
  Offset? _last;

  void _spawn(Offset p, double strength) {
    final now = DateTime.now().microsecondsSinceEpoch;
    _rs.add(_Ripple(p, now, strength));
    if (_rs.length > widget.maxRipples) _rs.removeAt(0);
    _ensureTimer();
  }

  /// 只有真的有水纹时才起 30fps 定时器；波纹散完就停，
  /// 不再让全局 Ui.tick 为了一个没波纹的水纹层常驻。
  void _ensureTimer() {
    if (_timer != null) return;
    _timer = Timer.periodic(const Duration(milliseconds: 33), (_) {
      // 过期水纹在这里清，不在 paint 里清
      final now = DateTime.now().microsecondsSinceEpoch;
      _rs.removeWhere((r) => now - r.startMs > 2400000);
      if (_rs.isEmpty) {
        _timer?.cancel();
        _timer = null;
        return;
      }
      _frame.value++;
    });
  }

  @override
  void dispose() {
    _timer?.cancel();
    _frame.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    if (!Ui.isOn('water')) return const SizedBox.shrink();
    final isDark = Theme.of(context).brightness == Brightness.dark;
    return Listener(
      // translucent：收得到指针事件，但不抢下层控件的点击
      behavior: HitTestBehavior.translucent,
      onPointerDown: (e) {
        _last = e.position;
        _spawn(e.position, 1.0);
      },
      onPointerMove: (e) {
        final l = _last;
        if (l == null) {
          _last = e.position;
          return;
        }
        if ((e.position - l).distance < 34) return;
        _last = e.position;
        _spawn(e.position, 0.42);
      },
      child: IgnorePointer(
        child: RepaintBoundary(
          child: SizedBox.expand(
            child: CustomPaint(
              painter: _RipplePainter(rs: _rs, dark: isDark, frame: _frame),
              size: Size.infinite,
            ),
          ),
        ),
      ),
    );
  }
}

class _RipplePainter extends CustomPainter {
  final List<_Ripple> rs;
  final bool dark;
  final ValueListenable<int> frame;

  _RipplePainter({required this.rs, required this.dark, required this.frame})
      : super(repaint: frame);

  @override
  void paint(Canvas canvas, Size size) {
    if (size.isEmpty) return;
    // 过期水纹的清理挪到 _WaterRippleState 的定时器里做了：
    // paint 里改数据源有副作用，Skia 重入（层重建、截图）时数据会不一致。
    final nowMs = DateTime.now().microsecondsSinceEpoch;
    final base = math.min(size.width, size.height);
    for (final r in rs) {
      final age = (nowMs - r.startMs) / 1000000.0; // 秒
      if (age < 0 || age > 2.4) continue;
      final p = age / 2.4;
      // 双环：主波 + 落后一点的尾波
      for (var k = 0; k < 2; k++) {
        final pk = (p - k * 0.14).clamp(0.0, 1.0).toDouble();
        if (pk <= 0) continue;
        final radius = 6 + pk * base * 0.62;
        final alpha =
            (1.0 - pk) * (1.0 - pk) * (dark ? 0.34 : 0.62) * r.strength;
        if (alpha <= 0.004) continue;
        canvas.drawCircle(
          r.pos,
          radius,
          Paint()
            ..style = PaintingStyle.stroke
            ..strokeWidth = (1.8 - k * 0.7) * (1.0 - pk * 0.4)
            ..color = (dark ? const Color(0xFF9BE7FF) : Colors.white)
                .withOpacity(alpha)
            ..maskFilter = const MaskFilter.blur(BlurStyle.normal, 1.3),
        );
      }
      // 落点高光，按下去那一下最亮
      final coreA = (1.0 - p) * (1.0 - p) * (dark ? 0.30 : 0.55) * r.strength;
      if (coreA > 0.01) {
        canvas.drawCircle(
          r.pos,
          2.2 + (1 - p) * 3.0,
          Paint()..color = Colors.white.withOpacity(coreA),
        );
      }
    }
  }

  @override
  bool shouldRepaint(covariant _RipplePainter old) => old.dark != dark;
}

class BreathingGlow extends StatefulWidget {
  final Color color;
  final double size;
  final bool forceOn;

  const BreathingGlow({
    super.key,
    required this.color,
    this.size = 420,
    this.forceOn = false,
  });

  @override
  State<BreathingGlow> createState() => _BreathingGlowState();
}

class _BreathingGlowState extends State<BreathingGlow> {
  @override
  void initState() {
    super.initState();
    Ui.idle.addListener(_sync);
  }

  @override
  void dispose() {
    Ui.idle.removeListener(_sync);
    super.dispose();
  }

  void _sync() {
    if (mounted) setState(() {});
  }

  @override
  Widget build(BuildContext context) {
    if ((!widget.forceOn && !Ui.isOn('breathing')) || Ui.idle.value) {
      return const SizedBox.shrink();
    }
    // 呼吸光不再自己开 AnimationController 跑 60fps：改订阅全局 8fps 时钟。
    // 6.5 秒一个来回肉眼几乎无差别，但少掉一个整窗重绘源。
    return IgnorePointer(
      child: RepaintBoundary(
        child: AnimatedBuilder(
          animation: Ui.tick,
          builder: (_, __) {
            final raw = (Ui.tick.value / 6.5) % 1.0;
            final half = raw <= 0.5 ? raw * 2 : (1.0 - raw) * 2;
            final t = Curves.easeInOutSine.transform(half);
            final scale = 0.94 + 0.12 * t;
            final alpha = 0.10 + 0.14 * t;
            return Transform.scale(
              scale: scale,
              child: Container(
                width: widget.size,
                height: widget.size,
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  gradient: RadialGradient(colors: [
                    widget.color.withOpacity(alpha),
                    widget.color.withOpacity(0.0),
                  ]),
                ),
              ),
            );
          },
        ),
      ),
    );
  }
}

/// 背景光斑：开启「光斑漂浮」时缓慢正弦漂移，关闭则完全静止。
/// 用 CustomPainter 直接画，不再每帧重建 Transform + Container，
/// 也不给每个光斑单独开合成层。
class FloatingBlob extends StatelessWidget {
  final Color color;
  final double size;
  final double phase;
  const FloatingBlob({
    super.key,
    required this.color,
    required this.size,
    this.phase = 0,
  });

  @override
  Widget build(BuildContext context) {
    final animate = Ui.isOn('blobs');
    return IgnorePointer(
      child: RepaintBoundary(
        child: CustomPaint(
          size: Size(size, size),
          painter: _BlobPainter(
            color: color,
            size: size,
            phase: phase,
            animate: animate,
          ),
        ),
      ),
    );
  }
}

class _BlobPainter extends CustomPainter {
  final Color color;
  final double size;
  final double phase;
  final bool animate;

  _BlobPainter({
    required this.color,
    required this.size,
    required this.phase,
    required this.animate,
  }) : super(repaint: animate ? Ui.tickSlow : null);

  @override
  void paint(Canvas canvas, Size canvasSize) {
    final t = animate ? (Ui.tickSlow.value / 20) * math.pi * 2 + phase : 0.0;
    final offset = animate
        ? Offset(math.sin(t) * 22, math.cos(t * 1.2) * 16)
        : Offset.zero;
    // 光斑的形状和径向渐变都固定，只有中心在漂 —— 烘焙成纹理，每帧一次采样。
    final logical = Size(size, size);
    final key = 'blob|$size|${color.value}';
    var img = _Bake.peek(key);
    if (img == null) {
      final center = Offset(size / 2, size / 2);
      img = _Bake.bake(key, logical, 0, (c) {
        c.drawCircle(
          center,
          size / 2,
          Paint()
            ..shader = RadialGradient(
              colors: [color, color.withOpacity(0.0)],
            ).createShader(Rect.fromCircle(center: center, radius: size / 2)),
        );
      });
    }
    _Bake.blit(canvas, img, logical, 0, offset, Paint());
  }

  @override
  bool shouldRepaint(covariant _BlobPainter old) =>
      old.color != color ||
      old.size != size ||
      old.phase != phase ||
      old.animate != animate;
}

/// 背景动态流光：三条缓慢漂移的彩色光带，跟随动态取色的 seed。
/// 只挂 Ui.tick 重绘，不重建任何 widget；关掉 aurora 开关后整层不挂载。
class AuroraFlow extends StatelessWidget {
  const AuroraFlow({super.key});

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    // 流光本身是低频柔光，半分辨率绘制再放大 2 倍，肉眼几乎看不出差别，
    // 但全屏 shader 的像素填充量直接降到 1/4。4060 上这三条光带曾经是
    // 空闲 GPU 的主要来源之一。
    return RepaintBoundary(
      child: LayoutBuilder(
        builder: (context, c) {
          final w = (c.maxWidth / 2).clamp(1.0, double.infinity).toDouble();
          final h = (c.maxHeight / 2).clamp(1.0, double.infinity).toDouble();
          return ClipRect(
            child: Transform.scale(
              scale: 2,
              alignment: Alignment.topLeft,
              child: SizedBox(
                width: w,
                height: h,
                child: CustomPaint(painter: _AuroraPainter(dark: dark)),
              ),
            ),
          );
        },
      ),
    );
  }
}

class _AuroraPainter extends CustomPainter {
  _AuroraPainter({required this.dark}) : super(repaint: Ui.tickSlow);
  final bool dark;

  static const _tints = [Color(0xFFFF4FD8), Color(0xFF53FFD0)];

  Color _bandColor(int i, Color base) {
    if (i == 0) return base;
    return Color.lerp(base, _tints[i - 1], i == 1 ? 0.55 : 0.50)!;
  }

  @override
  void paint(Canvas canvas, Size size) {
    final t = Ui.tickSlow.value;
    final w = size.width;
    final h = size.height;
    final bandW = w * 1.5;
    final bandH = h * 0.30;
    final logical = Size(bandW, bandH);
    final seed = AppTheme.seed.value;
    final rect = Rect.fromLTWH(0, 0, bandW, bandH);
    final rrect = RRect.fromRectAndRadius(rect, Radius.circular(h * 0.18));

    for (var i = 0; i < 3; i++) {
      // 光带的形状和渐变都是固定的，每帧只有位置在动 —— 烘焙成纹理后
      // 每帧只剩一次采样，不再重跑 3 条全屏级的渐变填充。
      final key = 'aurora|$i|${w.toStringAsFixed(1)}|${h.toStringAsFixed(1)}|$dark|$seed';
      var img = _Bake.peek(key);
      if (img == null) {
        img = _Bake.bake(key, logical, 0, (c) {
          c.drawRRect(
            rrect,
            Paint()
              ..shader = LinearGradient(
                begin: Alignment.centerLeft,
                end: Alignment.centerRight,
                colors: [
                  Colors.transparent,
                  _bandColor(i, AppTheme.seed).withOpacity(dark ? 0.11 : 0.065),
                  Colors.transparent,
                ],
                stops: const [0.0, 0.52, 1.0],
              ).createShader(rect)
              ..blendMode = BlendMode.plus,
          );
        });
      }
      final phase = t * (0.10 + i * 0.035) + i * 2.3;
      final y = h * (0.12 + i * 0.26) + math.sin(phase) * h * 0.12;
      final x = -w * 0.25 + math.sin(phase * 0.7) * w * 0.07;
      _Bake.blit(
        canvas,
        img,
        logical,
        0,
        Offset(x, y),
        Paint()..blendMode = BlendMode.plus,
      );
    }
  }

  @override
  bool shouldRepaint(covariant _AuroraPainter old) => old.dark != dark;
}

/// 统一风格的确认 / 提示弹窗
class QDialog extends StatelessWidget {
  final IconData icon;
  final String title;
  final String body;
  final String okText;
  final String? cancelText;
  final Widget? child;
  final VoidCallback? onOk;

  /// 把主按钮和次按钮左右对调。
  /// 退出确认框用得上：用户要求「仍然退出」在左、「继续保护」在右。
  final bool swapActions;

  const QDialog({
    super.key,
    required this.icon,
    required this.title,
    required this.body,
    this.okText = '',
    this.cancelText,
    this.child,
    this.onOk,
    this.swapActions = false,
  });

  Widget _okButton(BuildContext context) => LiquidButton(
        text: okText.isEmpty ? I18n.t('pHwOk') : okText,
        onTap: () {
          if (onOk != null) {
            onOk!();
          } else {
            Navigator.of(context).pop(true);
          }
        },
      );

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    return Center(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 420),
        child: TweenAnimationBuilder<double>(
          tween: Tween(begin: 0.88, end: 1),
          duration: const Duration(milliseconds: 360),
          curve: Curves.easeOutBack,
          builder: (_, v, child) => Transform.scale(scale: v, child: child),
          child: LiquidGlass(
          radius: 24,
          padding: const EdgeInsets.all(24),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  Icon(icon, size: 22, color: const Color(0xFF2F7BFF)),
                  const SizedBox(width: 10),
                  Expanded(
                    child: Text(
                      title,
                      style: const TextStyle(
                        fontSize: 17,
                        fontWeight: FontWeight.w700,
                      ),
                    ),
                  ),
                  // 截图里的“设置密码”只有取消/保存，没有右上角关闭，
                  // 用户第一反应就是“没法关闭”。所有带取消的 QDialog 都补一个 X，
                  // 语义等同取消，不改变原来的按钮布局。
                  if (cancelText != null)
                    IconButton(
                      tooltip: I18n.t('关闭'),
                      visualDensity: VisualDensity.compact,
                      padding: EdgeInsets.zero,
                      constraints: const BoxConstraints(
                        minWidth: 32,
                        minHeight: 32,
                      ),
                      icon: const Icon(Icons.close_rounded, size: 18),
                      onPressed: () => Navigator.of(context).pop(false),
                    ),
                ],
              ),
              const SizedBox(height: 12),
              Text(
                body,
                style: TextStyle(
                  fontSize: 12.5,
                  height: 1.65,
                  // 截图里“退出后实时防护...”回退成了宋体。这里显式指定
                  // 跟界面一致的 Noto Sans SC，禁止中文走衬线回退。
                  fontFamily: Ui.fontPath.value.isNotEmpty ? 'QwCustomFont' : 'NotoSansSC',
                  fontFamilyFallback: const ['Microsoft YaHei', 'Segoe UI'],
                  color: isDark ? Colors.white70 : Colors.black87,
                ),
              ),
              if (child != null) child!,
              const SizedBox(height: 20),
              Row(
                mainAxisAlignment: MainAxisAlignment.end,
                children: [
                  if (swapActions) ...[
                    _okButton(context),
                    if (cancelText != null) ...[
                      const SizedBox(width: 6),
                      TextButton(
                        onPressed: () => Navigator.of(context).pop(false),
                        child: Text(cancelText!),
                      ),
                    ],
                  ] else ...[
                    if (cancelText != null) ...[
                      TextButton(
                        onPressed: () => Navigator.of(context).pop(false),
                        child: Text(cancelText!),
                      ),
                      const SizedBox(width: 6),
                    ],
                    _okButton(context),
                  ],
                ],
              ),
            ],
          ),
        ),
        ),
      ),
    );
  }
}
