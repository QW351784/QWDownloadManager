import 'dart:math' as math;
import 'dart:ui' show ImageFilter;

import 'package:flutter/material.dart';

import 'magnetic_card.dart';
import 'state.dart';

/// 顶部波形流量监视器：管家扫描环的“波形”变体。
/// 数据来自真实下载速度，空闲时也保持一条极淡的基线。
class QwWave extends StatefulWidget {
  final WaveHistory history;
  final int speed;
  const QwWave({super.key, required this.history, required this.speed});

  @override
  State<QwWave> createState() => _QwWaveState();
}

class _QwWaveState extends State<QwWave> {
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return SizedBox(
      width: 210,
      height: 58,
      child: RepaintBoundary(
        child: CustomPaint(
          painter: _WavePainter(history: widget.history, dark: dark),
          child: Align(
            alignment: Alignment.centerRight,
            child: Padding(
              padding: const EdgeInsets.only(right: 4, top: 6),
              child: Text(
                Ui.formatSpeed(widget.speed),
                style: TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w700,
                  color: dark ? Colors.white70 : Colors.black54,
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _WavePainter extends CustomPainter {
  _WavePainter({required this.history, required this.dark}) : super(repaint: Ui.tick);
  final WaveHistory history;
  final bool dark;

  @override
  void paint(Canvas canvas, Size size) {
    final d = history.data;
    final mx = math.max(history.max, 1024 * 1024);
    final path = Path()..moveTo(0, size.height);
    for (var i = 0; i < d.length; i++) {
      final x = size.width * i / (d.length - 1);
      final amp = (d[i] / mx).clamp(0.0, 1.0);
      final wobble = math.sin(Ui.tick.value * 2.0 + i * 0.35) * 2.2 * amp;
      final y = size.height - 8 - amp * (size.height - 20) + wobble;
      path.lineTo(x, y);
    }
    path.lineTo(size.width, size.height);
    path.close();

    final shader = LinearGradient(
      begin: Alignment.topCenter,
      end: Alignment.bottomCenter,
      colors: dark
          ? [const Color(0xFF6FB6FF).withOpacity(0.42), const Color(0xFF2F7BFF).withOpacity(0.02)]
          : [const Color(0xFF4B96FF).withOpacity(0.36), const Color(0xFF2F7BFF).withOpacity(0.02)],
    ).createShader(Offset.zero & size);
    canvas.drawPath(path, Paint()..shader = shader);

    // 顶线：一条跟波形贴合的细光
    final line = Path()..moveTo(0, size.height);
    for (var i = 0; i < d.length; i++) {
      final x = size.width * i / (d.length - 1);
      final amp = (d[i] / mx).clamp(0.0, 1.0);
      final wobble = math.sin(Ui.tick.value * 2.0 + i * 0.35) * 2.2 * amp;
      line.lineTo(x, size.height - 8 - amp * (size.height - 20) + wobble);
    }
    canvas.drawPath(
      line,
      Paint()
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.2
        ..color = const Color(0xFF7FB4FF).withOpacity(dark ? 0.55 : 0.45),
    );
  }

  @override
  bool shouldRepaint(covariant _WavePainter old) => old.dark != dark;
}

/// 分段进度带：不是普通进度条，而是按真实分块显示的“砖带”，
/// 已完成块渐变填充，运行中的块有一道缓慢扫过的高光。
class SegmentBar extends StatefulWidget {
  final double progress;
  final List<SegmentItemView> segments;
  final bool running;
  final bool done;
  const SegmentBar({super.key, required this.progress, this.segments = const [], this.running = false, this.done = false});

  @override
  State<SegmentBar> createState() => _SegmentBarState();
}

class SegmentItemView {
  final int start; final int end; final int written; final bool done;
  const SegmentItemView({required this.start, required this.end, required this.written, required this.done});
}

class _SegmentBarState extends State<SegmentBar> {
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return SizedBox(
      height: 10,
      child: RepaintBoundary(
        child: CustomPaint(painter: _SegPainter(progress: widget.progress, segs: widget.segments, running: widget.running, done: widget.done, dark: dark)),
      ),
    );
  }
}

class _SegPainter extends CustomPainter {
  _SegPainter({required this.progress, required this.segs, required this.running, required this.done, required this.dark}) : super(repaint: Ui.tick);
  final double progress;
  final List<SegmentItemView> segs;
  final bool running;
  final bool done;
  final bool dark;

  @override
  void paint(Canvas canvas, Size size) {
    final r = Radius.circular(size.height / 2);
    final track = RRect.fromRectAndRadius(Offset.zero & size, r);
    canvas.drawRRect(track, Paint()..color = dark ? Colors.white.withOpacity(0.07) : Colors.black.withOpacity(0.06));

    final colors = done
        ? const [Color(0xFF52D68A), Color(0xFF1FAF62)]
        : const [Color(0xFF7FB4FF), Color(0xFF2F7BFF), Color(0xFF1B5FD0)];

    if (segs.isEmpty) {
      final w = size.width * progress.clamp(0.0, 1.0);
      if (w <= 0) return;
      final rect = RRect.fromRectAndRadius(Rect.fromLTWH(0, 0, w, size.height), r);
      canvas.drawRRect(rect, Paint()..shader = LinearGradient(colors: colors).createShader(rect.outerRect));
      return;
    }

    final total = segs.fold<int>(0, (a, s) => a + (s.end - s.start));
    if (total <= 0) return;
    var x = 0.0;
    for (var i = 0; i < segs.length; i++) {
      final s = segs[i];
      final span = (s.end - s.start) / total * size.width;
      final part = s.end == s.start ? 0.0 : (s.written / (s.end - s.start)).clamp(0.0, 1.0);
      if (span < 0.5) continue;
      final gap = 1.2;
      final left = x + gap;
      final width = math.max(0.0, span - gap * 2);
      final rr = RRect.fromRectAndRadius(Rect.fromLTWH(left, 0, width, size.height), Radius.circular(size.height / 2));
      canvas.drawRRect(rr, Paint()..color = dark ? Colors.white.withOpacity(0.05) : Colors.black.withOpacity(0.04));
      if (part > 0) {
        final filled = RRect.fromRectAndRadius(Rect.fromLTWH(left, 0, width * part, size.height), Radius.circular(size.height / 2));
        final shader = LinearGradient(colors: colors).createShader(Rect.fromLTWH(left, 0, width, size.height));
        canvas.drawRRect(filled, Paint()..shader = shader);
        if (running && !s.done) {
          final t = (Ui.tick.value * 0.55 + i * 0.12) % 1.0;
          final sweep = left + width * t;
          canvas.drawRect(
            Rect.fromLTWH(sweep - 8, 0, 16, size.height),
            Paint()..blendMode = BlendMode.plus..color = Colors.white.withOpacity(dark ? 0.16 : 0.24),
          );
        }
      }
      x += span;
    }
  }

  @override
  bool shouldRepaint(covariant _SegPainter old) => true;
}

class TaskCard extends StatelessWidget {
  final String name;
  final String url;
  final double progress;
  final List<SegmentItemView> segments;
  final bool running;
  final bool done;
  final bool paused;
  final bool error;
  final String errorText;
  final String speed;
  final String eta;
  final String sizeText;
  final int conns;
  final String kind;
  final VoidCallback onPause;
  final VoidCallback onResume;
  final VoidCallback onOpenFolder;
  final VoidCallback onRemove;
  final VoidCallback? onEditOptions;
  final String editOptionsTip;
  final VoidCallback? onRelink;
  final VoidCallback? onChecksum;
  final VoidCallback? onPreview;
  final VoidCallback? onTracker;

  const TaskCard({
    super.key, required this.name, required this.url, required this.progress,
    this.segments = const [], this.running = false, this.done = false, this.paused = false,
    this.error = false, this.errorText = '', required this.speed, required this.eta,
    required this.sizeText, required this.conns, required this.kind,
    required this.onPause, required this.onResume, required this.onOpenFolder, required this.onRemove,
    this.onEditOptions,
    this.editOptionsTip = 'M3U8 选项',
    this.onRelink,
    this.onChecksum,
    this.onPreview,
    this.onTracker,
  });

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final statusColor = error ? const Color(0xFFE5484D) : (done ? const Color(0xFF1FAF62) : const Color(0xFF2F7BFF));
    return MagneticCard(
      radius: 20,
      padding: const EdgeInsets.fromLTRB(16, 13, 12, 13),
      glowColor: statusColor,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Container(
                width: 34, height: 34,
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  gradient: LinearGradient(colors: [statusColor.withOpacity(0.22), statusColor.withOpacity(0.06)]),
                  border: Border.all(color: statusColor.withOpacity(0.35), width: 1),
                ),
                child: Icon(
                  kind == 'video' ? Icons.movie_creation_rounded : (done ? Icons.check_rounded : Icons.downloading_rounded),
                  size: 17, color: statusColor,
                ),
              ),
              const SizedBox(width: 11),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(name, maxLines: 1, overflow: TextOverflow.ellipsis,
                        style: const TextStyle(fontSize: 14, fontWeight: FontWeight.w700)),
                    const SizedBox(height: 2),
                    Text(url, maxLines: 1, overflow: TextOverflow.ellipsis,
                        style: TextStyle(fontSize: 10.5, color: dark ? Colors.white.withOpacity(0.45) : Colors.black.withOpacity(0.42))),
                  ],
                ),
              ),
              if (!done) ...[
                _MiniAction(
                  icon: running ? Icons.pause_rounded : Icons.play_arrow_rounded,
                  tip: running ? '暂停' : (paused ? '继续' : '开始'),
                  onTap: running ? onPause : onResume,
                ),
              ],
              if (onPreview != null)
                _MiniAction(icon: Icons.play_circle_outline_rounded, tip: '边下边看', onTap: onPreview!),
              if (onTracker != null)
                _MiniAction(icon: Icons.track_changes_rounded, tip: 'Tracker 任务归属', onTap: onTracker!),
              if (onChecksum != null)
                _MiniAction(icon: Icons.fingerprint_rounded, tip: '计算校验值', onTap: onChecksum!),
              if (onRelink != null)
                _MiniAction(icon: Icons.link_rounded, tip: '更换链接', onTap: onRelink!),
              if (onEditOptions != null)
                _MiniAction(icon: Icons.tune_rounded, tip: editOptionsTip, onTap: onEditOptions!),
              _MiniAction(icon: Icons.folder_open_rounded, tip: '文件夹', onTap: onOpenFolder),
              _MiniAction(icon: Icons.close_rounded, tip: '移除', onTap: onRemove),
            ],
          ),
          const SizedBox(height: 10),
          SegmentBar(progress: progress, segments: segments, running: running, done: done),
          const SizedBox(height: 8),
          Row(
            children: [
              Text(
                error ? errorText : (done ? '已完成 · $sizeText' : '$sizeText  ·  ${(progress * 100).toStringAsFixed(1)}%'),
                style: TextStyle(
                  fontSize: 10.5,
                  fontWeight: FontWeight.w600,
                  color: error ? statusColor : (dark ? Colors.white.withOpacity(0.55) : Colors.black.withOpacity(0.50)),
                ),
              ),
              const Spacer(),
              if (!done) ...[
                Text(speed, style: TextStyle(fontSize: 10.5, fontWeight: FontWeight.w700, color: statusColor)),
                const SizedBox(width: 10),
                Text('ETA $eta', style: TextStyle(fontSize: 10.5, color: dark ? Colors.white.withOpacity(0.42) : Colors.black.withOpacity(0.42))),
              ],
              const SizedBox(width: 8),
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
                decoration: BoxDecoration(
                  borderRadius: BorderRadius.circular(999),
                  color: dark ? Colors.white.withOpacity(0.06) : Colors.black.withOpacity(0.045),
                ),
                child: Text('${conns}线程', style: TextStyle(fontSize: 9, color: dark ? Colors.white.withOpacity(0.55) : Colors.black.withOpacity(0.5))),
              ),
            ],
          ),
        ],
      ),
    );
  }
}

class _MiniAction extends StatelessWidget {
  final IconData icon;
  final String tip;
  final VoidCallback onTap;
  const _MiniAction({required this.icon, required this.tip, required this.onTap});

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Tooltip(
      message: tip,
      child: InkWell(
        onTap: onTap,
        borderRadius: BorderRadius.circular(9),
        child: Padding(
          padding: const EdgeInsets.all(7),
          child: Icon(icon, size: 15, color: dark ? Colors.white.withOpacity(0.62) : Colors.black.withOpacity(0.55)),
        ),
      ),
    );
  }
}

/// 底部悬浮 Dock：和管家同一套弹簧/玻璃逻辑
class QwDock extends StatelessWidget {
  final int index;
  final List<IconData> icons;
  final List<String> labels;
  final ValueChanged<int> onTap;
  const QwDock({super.key, required this.index, required this.icons, required this.labels, required this.onTap});

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final glass = Ui.glass.value && Ui.isOn('dockGlass');
    final bar = Container(
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 7),
      decoration: BoxDecoration(
        color: glass
            ? (dark ? const Color(0xFF1A1F29).withOpacity(0.58) : Colors.white.withOpacity(0.66))
            : (dark ? const Color(0xFF1B2029) : Colors.white),
        borderRadius: BorderRadius.circular(999),
        border: Border.all(color: Colors.white.withOpacity(glass ? (dark ? 0.16 : 0.8) : 0.1), width: 1.1),
        boxShadow: [
          BoxShadow(color: Colors.black.withOpacity(glass ? (dark ? 0.42 : 0.13) : 0.1), blurRadius: glass ? 28 : 14, offset: const Offset(0, 9)),
          if (glass) BoxShadow(color: Colors.white.withOpacity(dark ? 0.06 : 0.5), blurRadius: 12, offset: const Offset(-4, -4)),
        ],
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          for (var i = 0; i < icons.length; i++) ...[
            _DockItem(icon: icons[i], label: labels[i], selected: index == i, onTap: () => onTap(i)),
            const SizedBox(width: 3),
          ],
        ],
      ),
    );
    if (!glass) return bar;
    return ClipRRect(
      borderRadius: BorderRadius.circular(999),
      child: BackdropFilter(
        filter: Ui.realtimeBlur.value ? ImageFilter.blur(sigmaX: 20, sigmaY: 20) : ImageFilter.blur(sigmaX: 0, sigmaY: 0),
        child: bar,
      ),
    );
  }
}

class _DockItem extends StatefulWidget {
  final IconData icon;
  final String label;
  final bool selected;
  final VoidCallback onTap;
  const _DockItem({required this.icon, required this.label, required this.selected, required this.onTap});

  @override
  State<_DockItem> createState() => _DockItemState();
}

class _DockItemState extends State<_DockItem> {
  bool _hover = false;

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final fg = widget.selected ? const Color(0xFF2F7BFF) : (dark ? Colors.white70 : Colors.black54);
    return MouseRegion(
      onEnter: (_) => setState(() => _hover = true),
      onExit: (_) => setState(() => _hover = false),
      cursor: SystemMouseCursors.click,
      child: GestureDetector(
        onTap: widget.onTap,
        child: AnimatedContainer(
          duration: Ui.dur('dockSpring', 220),
          curve: Ui.curve('dockSpring'),
          padding: EdgeInsets.symmetric(horizontal: widget.selected || _hover ? 14 : 10, vertical: 9),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(999),
            color: widget.selected
                ? const Color(0xFF2F7BFF).withOpacity(dark ? 0.24 : 0.12)
                : (_hover ? (dark ? Colors.white.withOpacity(0.06) : Colors.black.withOpacity(0.04)) : Colors.transparent),
          ),
          child: Row(
            children: [
              Icon(widget.icon, size: 18, color: fg),
              if (widget.selected || _hover) ...[
                const SizedBox(width: 7),
                Text(widget.label, style: TextStyle(fontSize: 12, fontWeight: widget.selected ? FontWeight.w700 : FontWeight.w500, color: fg)),
              ],
            ],
          ),
        ),
      ),
    );
  }
}

/// 卡片入场：按 index 错峰弹出
class Entrance extends StatefulWidget {
  final int index;
  final Widget child;
  const Entrance({super.key, required this.index, required this.child});
  @override
  State<Entrance> createState() => _EntranceState();
}

class _EntranceState extends State<Entrance> with SingleTickerProviderStateMixin {
  late final AnimationController _c = AnimationController(
    vsync: this,
    duration: Ui.isOn('cardEntrance') ? const Duration(milliseconds: 420) : Duration.zero,
  );

  @override
  void initState() {
    super.initState();
    if (!Ui.isOn('cardEntrance')) { _c.value = 1; }
    else {
      Future.delayed(Duration(milliseconds: 55 * widget.index.clamp(0, 8)), () { if (mounted) _c.forward(); });
    }
  }

  @override
  void dispose() { _c.dispose(); super.dispose(); }

  @override
  Widget build(BuildContext context) {
    if (!Ui.isOn('cardEntrance')) return widget.child;
    final curved = CurvedAnimation(parent: _c, curve: Ui.spring);
    return FadeTransition(
      opacity: curved,
      child: SlideTransition(
        position: Tween(begin: const Offset(0, 0.10), end: Offset.zero).animate(curved),
        child: widget.child,
      ),
    );
  }
}

class EmptyHint extends StatelessWidget {
  final IconData icon;
  final String title;
  final String body;
  final Widget? action;
  const EmptyHint({super.key, required this.icon, required this.title, required this.body, this.action});

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Center(
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          Container(
            width: 74, height: 74,
            decoration: BoxDecoration(
              shape: BoxShape.circle,
              gradient: LinearGradient(colors: [
                const Color(0xFF2F7BFF).withOpacity(dark ? 0.20 : 0.12),
                const Color(0xFF2F7BFF).withOpacity(0.02),
              ]),
            ),
            child: Icon(icon, size: 30, color: const Color(0xFF4B96FF).withOpacity(0.9)),
          ),
          const SizedBox(height: 14),
          Text(title, style: const TextStyle(fontSize: 16, fontWeight: FontWeight.w700)),
          const SizedBox(height: 6),
          Text(body, textAlign: TextAlign.center, style: TextStyle(fontSize: 12, height: 1.6, color: dark ? Colors.white54 : Colors.black45)),
          if (action != null) ...[const SizedBox(height: 16), action!],
        ],
      ),
    );
  }
}

/// 小统计块
class StatPill extends StatelessWidget {
  final String label;
  final String value;
  final Color color;
  const StatPill({super.key, required this.label, required this.value, required this.color});

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return MagneticCard(
      radius: 14,
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
      glowColor: color,
      gradient: LinearGradient(
        begin: Alignment.topLeft,
        end: Alignment.bottomRight,
        colors: [
          color.withOpacity(dark ? 0.16 : 0.10),
          color.withOpacity(dark ? 0.05 : 0.03),
        ],
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(label, style: TextStyle(fontSize: 9.5, color: dark ? Colors.white54 : Colors.black45)),
          const SizedBox(height: 2),
          Text(value, style: TextStyle(fontSize: 13, fontWeight: FontWeight.w700, color: color)),
        ],
      ),
    );
  }
}
