import 'dart:math' as math;

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/scheduler.dart';

import 'state.dart';
import 'theme.dart';

/// 微式同款磁吸卡片：
/// - 指针进入后卡片朝指针方向轻微平移并做 3D 透视倾斜；
/// - 卡片表面有一团跟随指针的柔光高光，描边同步亮起；
/// - 按下时启用弹簧阻尼「下凹」物理引擎：按压点在哪，凹坑就出现在哪，
///   方向跟随按压点相对卡片中心的位置；按得越久/压力越大，目标力度越大，
///   凹坑越深、倾角越大，但下凹深度与倾角（单轴≤8°）均有上限，
///   松手后由欠阻尼弹簧回弹并带一点回弹过冲；
/// - 离开/松手由弹簧缓动回正；支持开关与低占用模式降级为静态玻璃卡。
///
/// 只包裹首页若干卡片，指针事件只在当前悬停/按压卡上触发重建，
/// 不让整页每帧刷新；低占用模式下完全退化为普通 [LiquidGlass]。
class MagneticCard extends StatefulWidget {
  final Widget child;
  final double radius;
  final EdgeInsetsGeometry padding;
  final VoidCallback? onTap;
  final Gradient? gradient;
  final Color? glowColor;
  final bool forceGlass;

  const MagneticCard({
    super.key,
    required this.child,
    this.radius = 24,
    this.padding = const EdgeInsets.all(18),
    this.onTap,
    this.gradient,
    this.glowColor,
    this.forceGlass = false,
  });

  @override
  State<MagneticCard> createState() => _MagneticCardState();
}

class _MagneticCardState extends State<MagneticCard>
    with SingleTickerProviderStateMixin {
  bool _hover = false;
  bool _down = false;
  Offset _tilt = Offset.zero;
  Offset _spot = const Offset(0.5, 0.5);
  final GlobalKey _boxKey = GlobalKey();

  // ── 按压下凹物理引擎状态 ────────────────────────────────────────────
  /// 凹坑位移（0 静态，1 满力度目标深度；松手回弹时可短暂为负）。
  double _depth = 0;
  double _depthVel = 0;

  /// 当前目标力度（0..1）：按下后随按住时长爬升，触摸/手写笔再乘压力。
  double _force = 0;
  double _hold = 0;
  double _pressure = 1;

  /// 按压点在卡片内的归一化坐标与相对卡片中心的方向向量（-1..1）。
  Offset _pressNorm = const Offset(0.5, 0.5);
  Offset _pressDir = Offset.zero;
  Duration _lastTick = Duration.zero;
  late final Ticker _ticker;

  @override
  void initState() {
    super.initState();
    _ticker = createTicker(_tick);
  }

  @override
  void dispose() {
    _ticker.dispose();
    super.dispose();
  }

  bool get _motion => Ui.isOn('cardEntrance') && !Ui.lowGpu.value;

  /// 首页卡片位于滚动容器内，布局约束高度可能是无限，不能直接用
  /// constraints.biggest；改从自身 RenderBox 读取真实尺寸。
  Size _boxSize() {
    final ro = _boxKey.currentContext?.findRenderObject();
    return ro is RenderBox && ro.hasSize ? ro.size : Size.zero;
  }

  Offset _normLocal(Offset local, Size size) {
    if (size.width <= 0 || size.height <= 0) return const Offset(0.5, 0.5);
    return Offset(
      (local.dx / size.width).clamp(0.0, 1.0),
      (local.dy / size.height).clamp(0.0, 1.0),
    );
  }

  Offset _dirOf(Offset norm) =>
      Offset((norm.dx - 0.5) * 2, (norm.dy - 0.5) * 2);

  void _updateFromLocal(Offset local) => _updateWithSize(local, _boxSize());

  void _updateWithSize(Offset local, Size size) {
    if (!_motion || size.width <= 0 || size.height <= 0) return;
    final norm = _normLocal(local, size);
    setState(() {
      _spot = norm;
      _tilt = _dirOf(norm);
    });
  }

  void _onPointerDown(PointerDownEvent e) {
    if (!_motion) return;
    final size = _boxSize();
    final norm = _normLocal(e.localPosition, size);
    final dir = _dirOf(norm);
    // 鼠标/触摸板没有真实压力，按 1.0 处理，靠按住时长体现力度；
    // 触摸屏/手写笔若有压力值则参与力度缩放。
    var pressure = 1.0;
    if (e.kind == PointerDeviceKind.touch ||
        e.kind == PointerDeviceKind.stylus ||
        e.kind == PointerDeviceKind.invertedStylus) {
      if (e.pressure > 0 && e.pressure <= 1.0) {
        pressure = e.pressure.clamp(0.35, 1.0);
      }
    }
    setState(() {
      _hover = true;
      _down = true;
      _hold = 0;
      _pressure = pressure;
      _force = 0.38 * pressure;
      _pressNorm = norm;
      _pressDir = dir;
      _spot = norm;
      _tilt = dir;
    });
    _lastTick = Duration.zero;
    if (!_ticker.isActive) _ticker.start();
  }

  void _onPointerMove(PointerMoveEvent e) {
    if (!_down || !_motion) return;
    final size = _boxSize();
    final norm = _normLocal(e.localPosition, size);
    if (norm == _pressNorm) return;
    setState(() {
      _pressNorm = norm;
      _pressDir = _dirOf(norm);
      _spot = norm;
      _tilt = _pressDir;
    });
  }

  void _release() {
    if (!_down) return;
    setState(() {
      _down = false;
      _hold = 0;
      _force = 0;
    });
    if (!_ticker.isActive) {
      _lastTick = Duration.zero;
      _ticker.start();
    }
  }

  /// 弹簧-阻尼积分：force 为 0 时回弹到 0；欠阻尼让松手有一点回弹过冲。
  void _tick(Duration elapsed) {
    if (!mounted) return;
    var dt = _lastTick == Duration.zero
        ? 0.016
        : (elapsed - _lastTick).inMicroseconds / 1000000.0;
    _lastTick = elapsed;
    dt = dt.clamp(0.001, 0.033);

    if (_down) {
      _hold += dt;
      // 力度随按住时间由 38% 平滑爬升到 100%：约 0.3s 到 77%，0.6s 到 96%
      final ramp = 0.38 + 0.62 * (1 - math.exp(-_hold / 0.30));
      _force = (ramp * _pressure).clamp(0.0, 1.0);
    } else {
      _force = 0;
    }

    const stiffness = 210.0; // 弹簧刚度
    const damping = 16.5; // 阻尼（欠阻尼，带回弹）
    final accel = stiffness * (_force - _depth) - damping * _depthVel;
    _depthVel += accel * dt;
    _depth += _depthVel * dt;
    // 松手过冲最多回弹到 -0.12，按下最深不超过 1.25
    if (_depth < -0.12) {
      _depth = -0.12;
      _depthVel = 0;
    } else if (_depth > 1.25) {
      _depth = 1.25;
      _depthVel = 0;
    }

    if (!_down && _depth.abs() < 0.0015 && _depthVel.abs() < 0.02) {
      _depth = 0;
      _depthVel = 0;
      _ticker.stop();
    }
    setState(() {});
  }

  void _leave() {
    if (!_hover && _tilt == Offset.zero && !_down) return;
    setState(() {
      _hover = false;
      _down = false;
      _hold = 0;
      _force = 0;
      _tilt = Offset.zero;
      _spot = const Offset(0.5, 0.5);
    });
    if (_depth != 0 || _depthVel != 0) {
      if (!_ticker.isActive) {
        _lastTick = Duration.zero;
        _ticker.start();
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    final glow = widget.glowColor ?? Theme.of(context).colorScheme.primary;
    if (!_motion) {
      // 低占用/关闭动效时若正在按压，静默松开，弹簧自行回正后停表。
      if (_down) {
        _down = false;
        _force = 0;
        if (_ticker.isActive) _lastTick = Duration.zero;
        if (!_ticker.isActive) _ticker.start();
      }
      return LiquidGlass(
        radius: widget.radius,
        padding: widget.padding,
        onTap: widget.onTap,
        gradient: widget.gradient,
        forceGlass: widget.forceGlass,
        child: widget.child,
      );
    }
    // 视觉下凹上限锁在 1.0，避免过冲或极端按压把卡片压穿/翻转
    final dent = _depth.clamp(0.0, 1.0);
    return LayoutBuilder(
      builder: (context, constraints) {
        return MouseRegion(
          key: _boxKey,
          cursor: widget.onTap != null
              ? SystemMouseCursors.click
              : SystemMouseCursors.basic,
          onEnter: (_) => setState(() => _hover = true),
          onHover: (e) => _updateFromLocal(e.localPosition),
          onExit: (_) => _leave(),
          child: Listener(
            behavior: HitTestBehavior.opaque,
            onPointerDown: _onPointerDown,
            onPointerMove: _onPointerMove,
            onPointerUp: (_) => _release(),
            onPointerCancel: (_) => _release(),
            child: GestureDetector(
              behavior: HitTestBehavior.opaque,
              onTap: widget.onTap,
              child: TweenAnimationBuilder<double>(
                tween: Tween(end: (_hover || _down) ? 1.0 : 0.0),
                duration: Ui.dur('cardEntrance', 220),
                curve: Curves.easeOutCubic,
                builder: (_, lift, child) {
                  // 按压时卡片贴近表面，外发光投影随之收紧
                  final eff = lift * (1 - dent.clamp(0.0, 1.0) * 0.85);
                  return DecoratedBox(
                    decoration: BoxDecoration(
                      borderRadius: BorderRadius.circular(widget.radius),
                      boxShadow: [
                        if (eff > 0.01)
                          BoxShadow(
                            color: glow.withValues(
                              alpha: (isDark ? 0.30 : 0.22) * eff,
                            ),
                            blurRadius: 30,
                            spreadRadius: -2 + 2 * eff,
                            offset: const Offset(0, 12),
                          ),
                      ],
                    ),
                    child: child,
                  );
                },
                child: TweenAnimationBuilder<Offset>(
                  tween: Tween(end: _tilt),
                  duration: Ui.dur('cardEntrance', 190),
                  curve: Curves.easeOutCubic,
                  builder: (_, tilt, child) {
                    final press = _pressDir * dent;
                    // 倾角有明确上限：单轴最大约 8°（0.14rad），绝不无限制旋转。
                    // 按压点在哪一侧，哪一侧就向屏幕内倾斜下陷。
                    const maxTilt = 0.14;
                    final rx = (-(tilt.dy * 0.058 + press.dy * 0.082))
                        .clamp(-maxTilt, maxTilt);
                    final ry = (tilt.dx * 0.070 + press.dx * 0.086)
                        .clamp(-maxTilt, maxTilt);
                    final m = Matrix4.identity()
                      ..setEntry(3, 2, 0.0014)
                      ..rotateX(rx)
                      ..rotateY(ry);
                    final pull = (_hover || _down) ? 1.0 : 0.0;
                    m.translate(
                      (tilt.dx * 5.0 * pull + press.dx * 2.4)
                          .clamp(-8.0, 8.0),
                      (tilt.dy * 5.0 * pull + press.dy * 2.4)
                          .clamp(-8.0, 8.0),
                    );
                    // 向屏幕内下沉：力度越大 Z 位移越多（最大 7px），透视下视觉越「凹」
                    m.translate(0.0, 0.0, -dent * 7.0);
                    final scale = (_down ? 0.972 : (_hover ? 1.016 : 1.0)) *
                        (1.0 - dent * 0.022);
                    m.scale(scale, scale, 1.0);
                    return Transform(
                      alignment: Alignment.center,
                      transform: m,
                      child: child,
                    );
                  },
                  child: Stack(
                    children: [
                      LiquidGlass(
                        radius: widget.radius,
                        padding: widget.padding,
                        onTap: widget.onTap,
                        gradient: widget.gradient,
                        forceGlass: widget.forceGlass,
                        child: widget.child,
                      ),
                      Positioned.fill(
                        child: IgnorePointer(
                          child: ClipPath(
                            clipper: SquircleClipper(widget.radius),
                            child: AnimatedOpacity(
                              opacity: (_hover || _down || dent > 0.004) ? 1 : 0,
                              duration: Ui.dur('cardEntrance', 180),
                              curve: Curves.easeOut,
                              child: CustomPaint(
                                painter: _MagneticSpotPainter(
                                  spot: _spot,
                                  color: glow,
                                  dark: isDark,
                                  radius: widget.radius,
                                  depth: dent,
                                  press: _pressNorm,
                                  pressDir: _pressDir,
                                ),
                              ),
                            ),
                          ),
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            ),
          ),
        );
      },
    );
  }
}

class _MagneticSpotPainter extends CustomPainter {
  final Offset spot;
  final Color color;
  final bool dark;
  final double radius;
  final double depth;
  final Offset press;
  final Offset pressDir;

  const _MagneticSpotPainter({
    required this.spot,
    required this.color,
    required this.dark,
    required this.radius,
    this.depth = 0,
    this.press = const Offset(0.5, 0.5),
    this.pressDir = Offset.zero,
  });

  @override
  void paint(Canvas canvas, Size size) {
    if (size.width <= 1 || size.height <= 1) return;
    final center = Offset(spot.dx * size.width, spot.dy * size.height);
    final r = math.max(size.width, size.height) * 0.72;
    // 跟随指针的柔光高光，像磁铁把光吸在指针附近
    final shader = RadialGradient(
      colors: [
        color.withValues(alpha: dark ? 0.30 : 0.22),
        color.withValues(alpha: dark ? 0.10 : 0.08),
        color.withValues(alpha: 0.0),
      ],
      stops: const [0.0, 0.42, 1.0],
    ).createShader(Rect.fromCircle(center: center, radius: r));
    canvas.drawRect(Offset.zero & size, Paint()..shader = shader);

    // 高光移动时描边也顺着指针方向变亮
    final rect = Rect.fromLTWH(0.7, 0.7, size.width - 1.4, size.height - 1.4);
    final path = squirclePath(rect, radius);
    final dx = spot.dx * 2 - 1;
    final dy = spot.dy * 2 - 1;
    final edge = Paint()
      ..style = PaintingStyle.stroke
      ..strokeWidth = 1.25
      ..shader = LinearGradient(
        begin: Alignment(dx, dy),
        end: Alignment(-dx, -dy),
        colors: [
          Colors.white.withValues(alpha: dark ? 0.72 : 0.95),
          color.withValues(alpha: dark ? 0.55 : 0.42),
          Colors.white.withValues(alpha: 0.08),
        ],
        stops: const [0.0, 0.45, 1.0],
      ).createShader(rect);
    canvas.drawPath(path, edge);

    // ── 按压下凹：以按压点为圆心的凹坑阴影 + 受光侧高光边缘 ─────────
    if (depth > 0.004) {
      final a = depth.clamp(0.0, 1.0);
      final c = Offset(press.dx * size.width, press.dy * size.height);
      final dirLen = pressDir.distance;
      final dir = dirLen > 0.001 ? pressDir / dirLen : Offset.zero;
      final base = math.min(size.width, size.height) * 0.5;
      // 力度越大凹坑半径越大
      final rDent = base * (0.50 + 0.44 * a);
      // 凹坑中心顺着按压方向再偏移一点，让「往哪边按就往哪边凹」更明确
      final trough = c + dir * (rDent * 0.16 * a);

      // 凹坑内阴影：中心最深，向边缘化开
      final dentPaint = Paint()
        ..shader = RadialGradient(
          colors: [
            Colors.black.withValues(alpha: (dark ? 0.44 : 0.28) * a),
            Colors.black.withValues(alpha: (dark ? 0.26 : 0.15) * a),
            color.withValues(alpha: (dark ? 0.16 : 0.10) * a),
            color.withValues(alpha: 0.0),
          ],
          stops: const [0.0, 0.36, 0.72, 1.0],
        ).createShader(Rect.fromCircle(center: trough, radius: rDent));
      canvas.drawCircle(trough, rDent, dentPaint);

      // 凹坑边缘：受光侧（远离按压方向一侧）提亮，背光侧压暗，形成凹面体积感
      final rim = Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.0 + 1.8 * a
        ..shader = LinearGradient(
          begin: Alignment(-dir.dx, -dir.dy),
          end: Alignment(dir.dx, dir.dy),
          colors: [
            Colors.white.withValues(alpha: (dark ? 0.66 : 0.88) * a),
            color.withValues(alpha: 0.22 * a),
            Colors.black.withValues(alpha: 0.30 * a),
          ],
          stops: const [0.0, 0.48, 1.0],
        ).createShader(Rect.fromCircle(center: trough, radius: rDent));
      canvas.drawCircle(trough, rDent, rim);

      // 指压核心：随力度加深的一小团暗斑，像指尖压住玻璃的接触点
      if (a > 0.22) {
        final core = ((a - 0.22) / 0.78).clamp(0.0, 1.0);
        canvas.drawCircle(
          c + dir * (rDent * 0.05),
          rDent * (0.12 + 0.08 * core),
          Paint()..color = Colors.black.withValues(alpha: 0.26 * core),
        );
        canvas.drawCircle(
          c + dir * (rDent * 0.05) - Offset(1.2, 1.2) * core,
          rDent * 0.045 * core,
          Paint()..color = Colors.white.withValues(alpha: 0.32 * core),
        );
      }
    }
  }

  @override
  bool shouldRepaint(covariant _MagneticSpotPainter old) =>
      old.spot != spot ||
      old.color != color ||
      old.dark != dark ||
      old.radius != radius ||
      old.depth != depth ||
      old.press != press ||
      old.pressDir != pressDir;
}
