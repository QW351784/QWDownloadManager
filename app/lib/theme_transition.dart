import 'dart:math' as math;

import 'package:flutter/material.dart';

import 'state.dart';

/// 明暗主题切换动画（第二代「日月食」过渡）：
/// 切换主题时从点击位置（Dock 主题按钮 / 屏幕中心）扩散一圈日月光波，
/// 光波边缘带双层光环与星点/光斑粒子，中央浮出日月变形图标和主题文案。
/// 自动智能/跟随系统切换由 brightness 变化触发，同样从中心扩散。
class ThemeTransitionVeil extends StatefulWidget {
  final Widget child;
  const ThemeTransitionVeil({super.key, required this.child});

  @override
  State<ThemeTransitionVeil> createState() => _ThemeTransitionVeilState();
}

class _ThemeTransitionVeilState extends State<ThemeTransitionVeil>
    with SingleTickerProviderStateMixin {
  final GlobalKey _stackKey = GlobalKey();
  late final AnimationController _c = AnimationController(
    vsync: this,
    duration: const Duration(milliseconds: 980),
  );
  bool _toDark = false;
  String _title = '';
  String _copy = '';
  Offset? _origin;
  Brightness? _lastBrightness;

  @override
  void initState() {
    super.initState();
    _toDark = _resolveDark(Ui.themeMode.value);
    final c = _copyOf(Ui.themeMode.value);
    _title = c.$1;
    _copy = c.$2;
    Ui.themeMode.addListener(_onTheme);
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    final b = Theme.of(context).brightness;
    if (_lastBrightness != null && _lastBrightness != b) {
      final dark = b == Brightness.dark;
      // Ui.theme 监听器已经启动了同方向动画时不重复从 0 播放。
      if (!(_c.isAnimating && _toDark == dark)) {
        _start(dark, origin: null);
      }
    }
    _lastBrightness = b;
  }

  @override
  void dispose() {
    Ui.themeMode.removeListener(_onTheme);
    _c.dispose();
    super.dispose();
  }

  bool _resolveDark(ThemeMode t) {
    switch (t) {
      case ThemeMode.light:
        return false;
      case ThemeMode.dark:
        return true;
      case ThemeMode.system:
        return WidgetsBinding.instance.platformDispatcher.platformBrightness ==
            Brightness.dark;
    }
  }

  (String, String) _copyOf(ThemeMode t) {
    final dark = _resolveDark(t);
    switch (t) {
      case ThemeMode.light:
        return ('浅色模式', '通透晨光 · 玻璃折射更清亮');
      case ThemeMode.dark:
        return ('深色模式', '星夜深蓝 · 护眼沉稳');
      case ThemeMode.system:
        return dark
            ? ('跟随系统 · 深色', '随系统明暗流转 · 星夜')
            : ('跟随系统 · 浅色', '随系统明暗流转 · 晨光');
    }
  }

  void _onTheme() {
    if (!mounted) return;
    final global = Ui.themeOrigin.value;
    Ui.themeOrigin.value = null;
    Offset? local;
    if (global != null) {
      final box = _stackKey.currentContext?.findRenderObject() as RenderBox?;
      if (box != null && box.hasSize) local = box.globalToLocal(global);
    }
    _start(_resolveDark(Ui.themeMode.value), origin: local);
  }

  void _start(bool dark, {Offset? origin}) {
    if (!mounted) return;
    final c = _copyOf(Ui.themeMode.value);
    setState(() {
      _toDark = dark;
      _title = c.$1;
      _copy = c.$2;
      _origin = origin;
    });
    _c.forward(from: 0);
  }

  @override
  Widget build(BuildContext context) {
    return Stack(
      key: _stackKey,
      children: [
        widget.child,
        Positioned.fill(
          child: IgnorePointer(
            child: LayoutBuilder(
              builder: (context, constraints) {
                final size = constraints.biggest;
                return AnimatedBuilder(
                  animation: _c,
                  builder: (context, _) {
                    if (_c.value == 0 || _c.isCompleted) {
                      return const SizedBox.shrink();
                    }
                    final raw = _c.value;
                    final t = Curves.easeInOutCubic.transform(raw);
                    final labelOpacity = raw < 0.28
                        ? raw / 0.28
                        : raw > 0.78
                            ? ((1 - raw) / 0.22).clamp(0.0, 1.0)
                            : 1.0;
                    final labelScale = 0.86 +
                        0.14 *
                            Curves.easeOutBack
                                .transform((raw / 0.42).clamp(0.0, 1.0));
                    final slide = (1 - labelOpacity) * 16.0;
                    final center = _origin ??
                        Offset(size.width / 2, size.height / 2);
                    return Directionality(
                      textDirection: TextDirection.ltr,
                      child: Stack(
                        fit: StackFit.expand,
                        children: [
                          CustomPaint(
                            painter: _DayNightWavePainter(
                              progress: t,
                              raw: raw,
                              dark: _toDark,
                              origin: center,
                              fade: raw > 0.7 ? 1 - (raw - 0.7) / 0.3 : 1.0,
                            ),
                          ),
                          Center(
                            child: Transform.translate(
                              offset: Offset(0, slide),
                              child: Transform.scale(
                                scale: labelScale,
                                child: Opacity(
                                  opacity: labelOpacity.clamp(0.0, 1.0),
                                  child: _labelCard(raw),
                                ),
                              ),
                            ),
                          ),
                        ],
                      ),
                    );
                  },
                );
              },
            ),
          ),
        ),
      ],
    );
  }

  Widget _labelCard(double raw) {
    final fg = _toDark ? Colors.white : const Color(0xFF1B2434);
    final sub = _toDark ? Colors.white70 : Colors.black54;
    final bg = _toDark ? const Color(0xDD141C29) : const Color(0xE6FFFFFF);
    final accent = _toDark ? const Color(0xFF9EC5FF) : const Color(0xFF2F7BFF);
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 26, vertical: 18),
      decoration: BoxDecoration(
        color: bg,
        borderRadius: BorderRadius.circular(26),
        boxShadow: [
          BoxShadow(
            color: (_toDark ? Colors.black : const Color(0xFF2F7BFF))
                .withValues(alpha: _toDark ? 0.48 : 0.20),
            blurRadius: 34,
            spreadRadius: 2,
          ),
          BoxShadow(
            color: accent.withValues(alpha: 0.18),
            blurRadius: 22,
            spreadRadius: -4,
          ),
        ],
        border: Border.all(
          color: _toDark ? Colors.white24 : Colors.white,
          width: 1,
        ),
      ),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          SizedBox(
            width: 46,
            height: 46,
            child: CustomPaint(
              painter: _DayNightGlyphPainter(
                progress: Curves.easeOutBack
                    .transform((raw / 0.55).clamp(0.0, 1.0)),
                rotation: Curves.easeInOutCubic.transform(
                  (raw / 0.85).clamp(0.0, 1.0),
                ),
                dark: _toDark,
              ),
            ),
          ),
          const SizedBox(height: 8),
          Text(
            _title,
            style: TextStyle(fontSize: 18, fontWeight: FontWeight.w700, color: fg),
          ),
          const SizedBox(height: 4),
          Text(_copy, style: TextStyle(fontSize: 12.5, color: sub)),
        ],
      ),
    );
  }
}

/// 日月图标变形：太阳（圆盘 + 8 道旋转光芒）与月牙之间随进度切换。
class _DayNightGlyphPainter extends CustomPainter {
  final double progress;
  final double rotation;
  final bool dark;
  const _DayNightGlyphPainter({
    required this.progress,
    required this.rotation,
    required this.dark,
  });

  @override
  void paint(Canvas canvas, Size size) {
    final c = size.center(Offset.zero);
    final accent = dark ? const Color(0xFF9EC5FF) : const Color(0xFF2F7BFF);
    final scale = 0.55 + 0.45 * progress;
    canvas.save();
    canvas.translate(c.dx, c.dy);
    canvas.rotate(rotation * math.pi * (dark ? -0.8 : 0.8));
    canvas.scale(scale, scale);

    // 外圈柔光
    canvas.drawCircle(
      Offset.zero,
      size.shortestSide * 0.5,
      Paint()
        ..shader = RadialGradient(
          colors: [
            accent.withValues(alpha: 0.36),
            accent.withValues(alpha: 0.0),
          ],
        ).createShader(Rect.fromCircle(center: Offset.zero, radius: size.shortestSide * 0.5)),
    );

    if (dark) {
      // 月牙：大圆减去偏移小圆
      final outer = Path()
        ..addOval(Rect.fromCircle(center: Offset.zero, radius: 13.5));
      final cut = Path()
        ..addOval(Rect.fromCircle(center: const Offset(5.5, -4.0), radius: 11.5));
      final moon = Path.combine(PathOperation.difference, outer, cut);
      canvas.drawPath(moon, Paint()..color = accent);
      // 小星点
      final star = Paint()..color = Colors.white.withValues(alpha: 0.85 * progress);
      for (final p in const [Offset(10, -10), Offset(13, 3), Offset(-12, 8)]) {
        canvas.drawCircle(p, 1.4, star);
      }
    } else {
      // 太阳：圆盘 + 8 道光芒
      final ray = Paint()
        ..color = accent
        ..strokeWidth = 2.2
        ..strokeCap = StrokeCap.round;
      for (var i = 0; i < 8; i++) {
        final a = i * math.pi / 4 + rotation * math.pi * 0.25;
        final p1 = Offset(math.cos(a), math.sin(a)) * 13.5;
        final p2 = Offset(math.cos(a), math.sin(a)) * (17.5 + 1.5 * progress);
        canvas.drawLine(p1, p2, ray);
      }
      canvas.drawCircle(Offset.zero, 9.5, Paint()..color = accent);
      canvas.drawCircle(
        const Offset(-3, -3),
        3.0,
        Paint()..color = Colors.white.withValues(alpha: 0.55),
      );
    }
    canvas.restore();
  }

  @override
  bool shouldRepaint(covariant _DayNightGlyphPainter old) =>
      old.progress != progress || old.rotation != rotation || old.dark != dark;
}

class _DayNightWavePainter extends CustomPainter {
  final double progress;
  final double raw;
  final bool dark;
  final Offset origin;
  final double fade;
  const _DayNightWavePainter({
    required this.progress,
    required this.raw,
    required this.dark,
    required this.origin,
    required this.fade,
  });

  @override
  void paint(Canvas canvas, Size size) {
    // 最远角距离，保证光波一定能铺满整屏
    final corners = [
      Offset.zero,
      Offset(size.width, 0),
      Offset(0, size.height),
      Offset(size.width, size.height),
    ];
    var maxR = 0.0;
    for (final p in corners) {
      final d = (p - origin).distance;
      if (d > maxR) maxR = d;
    }
    final r = maxR * progress * 1.06;
    if (r <= 0) return;

    final c0 = dark ? const Color(0xFF1B3A6B) : const Color(0xFFBFD8FF);
    final c1 = dark ? const Color(0xFF0E1420) : const Color(0xFFF4F8FF);
    final c2 = dark ? const Color(0xFF355C9E) : const Color(0xFF8FB9FF);

    // 主光波：面积大，使用平滑径向渐变，不加模糊滤镜省一次全屏采样
    final paint = Paint()
      ..shader = RadialGradient(
        colors: [
          c2.withValues(alpha: 0.10 * fade),
          c0.withValues(alpha: 0.50 * fade),
          c1.withValues(alpha: 0.94 * fade),
        ],
        stops: const [0.0, 0.78, 1.0],
      ).createShader(Rect.fromCircle(center: origin, radius: r));
    canvas.drawCircle(origin, r, paint);

    // 双层扩散光环，一前一后跟着光波走
    for (var i = 0; i < 2; i++) {
      final lag = 1.0 - i * 0.10;
      final rr = (r * lag).clamp(0.0, double.infinity);
      if (rr <= 1) continue;
      final ring = Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = i == 0 ? 2.6 : 1.2
        ..color = (dark ? const Color(0xFF9EC5FF) : Colors.white)
            .withValues(alpha: (i == 0 ? 0.75 : 0.45) * (1 - progress) * fade);
      canvas.drawCircle(origin, rr, ring);
    }

    // 随光波散开的星点（转深色）/ 光斑（转浅色）
    final rnd = math.Random(7);
    final count = dark ? 26 : 16;
    for (var i = 0; i < count; i++) {
      final a = rnd.nextDouble() * math.pi * 2;
      final dist = rnd.nextDouble() * maxR * 0.85;
      final travel = r * (0.55 + 0.35 * rnd.nextDouble());
      if (travel < dist) continue;
      final p = origin + Offset(math.cos(a), math.sin(a)) * dist;
      final life = (1 - (dist / (maxR * 0.9)).clamp(0.0, 1.0)) * fade;
      final tw = 0.5 + 0.5 * math.sin(raw * 18 + i.toDouble());
      final alpha = (dark ? 0.8 : 0.55) * life * tw;
      if (alpha <= 0.01) continue;
      final dot = Paint()
        ..color = (dark ? const Color(0xFFCDE2FF) : Colors.white)
            .withValues(alpha: alpha);
      if (dark && i % 3 == 0) {
        // 十字星
        final len = 2.2 + rnd.nextDouble() * 2.4;
        canvas.drawLine(p - Offset(len, 0), p + Offset(len, 0), dot..strokeWidth = 1.0);
        canvas.drawLine(p - Offset(0, len), p + Offset(0, len), dot);
      } else {
        canvas.drawCircle(p, 1.2 + rnd.nextDouble() * (dark ? 1.6 : 2.6), dot);
      }
    }
  }

  @override
  bool shouldRepaint(covariant _DayNightWavePainter old) =>
      old.progress != progress ||
      old.raw != raw ||
      old.dark != dark ||
      old.origin != origin ||
      old.fade != fade;
}
