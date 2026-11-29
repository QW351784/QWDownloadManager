import 'dart:async';
import 'dart:io';
import 'dart:isolate';

import 'package:flutter/material.dart';
import 'package:window_manager/legacy.dart';

import 'setup_api.dart';
import 'state.dart';
import 'theme.dart';

/// 安装 / 卸载向导：和主程序共用 Flutter 引擎、主题和玻璃动画。
/// 真正的复制、快捷方式、注册表由 Rust 的 installer 模块执行。
class SetupApp extends StatefulWidget {
  final bool uninstall;
  final bool silent;
  final String? initialDir;
  final String? assetTime;

  const SetupApp({
    super.key,
    this.uninstall = false,
    this.silent = false,
    this.initialDir,
    this.assetTime,
  });

  @override
  State<SetupApp> createState() => _SetupAppState();
}

class _SetupAppState extends State<SetupApp> {
  bool _dark = false;
  bool _ready = false;
  bool _busy = false;
  bool _ok = false;

  /// 0 欢迎/确认  1 进度  2 完成
  int _step = 0;
  String _dir = r'C:\Program Files\QWDownloadManager';
  String _reason = '';
  bool _desktopIcon = true;
  bool _autostart = false;
  bool _autoUpdate = true;
  bool _keepConfig = false;
  final TextEditingController _pwdCtrl = TextEditingController();
  double _prog = 0;
  String _phase = '准备中';
  String _file = '';
  String _result = '';

  bool _confirmUninstall = false;
  Timer? _tickTimer;
  final Stopwatch _clock = Stopwatch();

  @override
  void initState() {
    super.initState();
    // 安装向导没有主程序的按需动画时钟，这里单独起一个；
    // 只驱动 Ui.tick，不重建页面。30fps 对极光/玻璃高光足够，
    // 比 60fps 少一半重绘。
    _clock.start();
    _tickTimer = Timer.periodic(const Duration(milliseconds: 33), (_) {
      if (!mounted) return;
      Ui.tick.value = _clock.elapsedMicroseconds / 1000000.0;
    });
    _init();
  }

  @override
  void dispose() {
    _tickTimer?.cancel();
    _clock.stop();
    _pwdCtrl.dispose();
    super.dispose();
  }

  Future<void> _init() async {
    // 安装、卸载都默认管理员权限：当前不是管理员就拉 UAC 重开自己。
    final e = SetupApi.instance.ensureElevated(uninstall: widget.uninstall);
    final d = (e['data'] as Map?)?.cast<String, dynamic>();
    if (d?['relaunching'] == true) {
      await Future.delayed(const Duration(milliseconds: 500));
      exit(0);
    }
    if (d?['elevated'] != true) {
      exit(0);
    }
    final t = SetupApi.instance.systemTheme();
    final dark = t['success'] == true && t['data'] is Map
        ? ((t['data'] as Map)['dark'] == true)
        : WidgetsBinding.instance.platformDispatcher.platformBrightness == Brightness.dark;
    String dir = _dir;
    final forced = widget.initialDir?.trim() ?? '';
    if (forced.isNotEmpty) {
      dir = forced;
    } else if (!widget.uninstall) {
      final rec = SetupApi.instance.recommendDir();
      if (rec['success'] == true && rec['data'] is Map) {
        final d = (rec['data'] as Map).cast<String, dynamic>();
        final p = d['path']?.toString() ?? '';
        final reason = d['reason']?.toString() ?? '';
        if (p.isNotEmpty) {
          final base = p.endsWith('\\') || p.endsWith('/') ? p : '$p${Platform.pathSeparator}';
          dir = '${base}QWDownloadManager';
          _reason = reason;
        }
      }
    } else {
      // 卸载时用当前 exe 所在目录，避免误删别的目录。
      dir = File(Platform.resolvedExecutable).parent.path;
    }
    if (!mounted) return;
    setState(() {
      _dark = dark;
      _dir = dir;
      _ready = true;
    });
    if (widget.silent && !widget.uninstall) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (mounted) _doInstall();
      });
    }
  }

  Future<void> _pickDir() async {
    // Flutter 桌面端没有内置目录选择器；这里只做文本编辑，避免加依赖。
    final ctrl = TextEditingController(text: _dir);
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('自定义安装位置'),
        content: TextField(
          controller: ctrl,
          decoration: const InputDecoration(
            hintText: r'例如 D:\QWDownloadManager',
            border: OutlineInputBorder(),
            isDense: true,
          ),
        ),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('取消')),
          FilledButton(onPressed: () => Navigator.pop(ctx, true), child: const Text('确定')),
        ],
      ),
    );
    if (ok != true) return;
    final p = ctrl.text.trim();
    if (p.isEmpty) return;
    setState(() => _dir = p);
  }

  Future<void> _doInstall() async {
    setState(() {
      _busy = true;
      _step = 1;
      _prog = 0;
      _phase = '正在校验安装文件';
    });
    final src = File(Platform.resolvedExecutable).parent.path;
    final pre = SetupApi.instance.precheck(src);
    if (pre['success'] != true || (pre['data'] is Map && (pre['data'] as Map)['ok'] != true)) {
      setState(() {
        _busy = false;
        _step = 0;
        _result = pre['message']?.toString() ?? '安装文件不完整';
      });
      return;
    }

    final timer = Timer.periodic(const Duration(milliseconds: 120), (_) {
      final p = SetupApi.instance.progress();
      if (!mounted) return;
      if (p['success'] == true && p['data'] is Map) {
        final d = (p['data'] as Map).cast<String, dynamic>();
        final total = (d['total'] as num?)?.toDouble() ?? 0;
        final copied = (d['copied'] as num?)?.toDouble() ?? 0;
        setState(() {
          _prog = total <= 0 ? 0 : (copied / total).clamp(0.0, 1.0);
          _phase = d['phase']?.toString() ?? _phase;
          _file = d['file']?.toString() ?? '';
        });
      }
    });

    Map<String, dynamic> r;
    try {
      r = await Isolate.run(() => SetupApi.instance.install(
            src,
            _dir,
            desktopIcon: _desktopIcon,
            autostart: _autostart,
            autoUpdate: _autoUpdate,
            assetTime: widget.assetTime ?? '',
          ));
    } finally {
      timer.cancel();
    }
    final ok = r['success'] == true;
    setState(() {
      _busy = false;
      _step = 2;
      _ok = ok;
      _prog = ok ? 1 : _prog;
      _result = ok
          ? '已写入 ${(r['data'] as Map?)?['copied'] ?? 0} 个文件'
          : (r['message']?.toString() ?? '安装失败');
    });
    if (widget.silent) {
      try {
        File('${Directory.systemTemp.path}${Platform.pathSeparator}qw_setup_result.txt')
            .writeAsStringSync('${ok ? 'OK' : 'FAIL'}: $_result');
      } catch (_) {}
      await Future.delayed(const Duration(milliseconds: 500));
      exit(ok ? 0 : 1);
    }
  }

  Future<void> _beforeUninstall() async {
    final st = SetupApi.instance.passwordState();
    final has = st['success'] == true &&
        st['data'] is Map &&
        ((st['data'] as Map)['enabled'] == true || (st['data'] as Map)['has_password'] == true);
    if (!has) {
      await _doUninstall();
      return;
    }
    _pwdCtrl.clear();
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('卸载需要密码'),
        content: TextField(
          controller: _pwdCtrl,
          obscureText: true,
          autofocus: true,
          decoration: const InputDecoration(hintText: '输入密码（至少 8 位）', isDense: true),
        ),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('取消')),
          FilledButton(onPressed: () => Navigator.pop(ctx, true), child: const Text('验证')),
        ],
      ),
    );
    if (ok != true) return;
    final r = SetupApi.instance.passwordVerify(_pwdCtrl.text);
    if (r['success'] == true) {
      await _doUninstall(pwd: _pwdCtrl.text);
    } else {
      if (mounted) {
        setState(() => _result = r['message']?.toString() ?? '密码错误');
      }
    }
  }

  Future<void> _doUninstall({String pwd = ''}) async {
    setState(() {
      _busy = true;
      _step = 1;
      _prog = 0;
      _phase = '正在清理安装目录';
    });
    final appDir = File(Platform.resolvedExecutable).parent.path;
    final r = SetupApi.instance.uninstall(appDir, keepConfig: _keepConfig, pwd: pwd);
    final ok = r['success'] == true;
    setState(() {
      _busy = false;
      _step = 2;
      _ok = ok;
      _result = ok ? '安装目录、快捷方式与注册表已清理' : (r['message']?.toString() ?? '卸载失败');
    });
  }

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      debugShowCheckedModeBanner: false,
      theme: _dark ? AppTheme.dark() : AppTheme.light(),
      home: Scaffold(
        backgroundColor: _dark ? const Color(0xFF14171D) : const Color(0xFFF4F7FB),
        body: _ready ? _body() : const Center(child: CircularProgressIndicator()),
      ),
    );
  }

  Widget _body() {
    final accent = widget.uninstall ? const Color(0xFFFF6B6B) : const Color(0xFF2F7BFF);
    final brightness = _dark ? Brightness.dark : Brightness.light;
    return Stack(
      children: [
        Positioned.fill(child: DecoratedBox(decoration: AppTheme.background(brightness))),
        Positioned(top: -140, right: -120, child: BreathingGlow(color: accent, size: 460, forceOn: true)),
        Positioned(bottom: -180, left: -140, child: BreathingGlow(color: accent.withOpacity(0.7), size: 520, forceOn: true)),
        Center(
          child: ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 540),
            child: LiquidGlass(
              radius: 34,
              forceGlass: true,
              padding: const EdgeInsets.all(30),
              child: AnimatedSwitcher(
                duration: const Duration(milliseconds: 320),
                switchInCurve: Ui.spring,
                child: KeyedSubtree(
                  key: ValueKey('$_step-${widget.uninstall}-$_confirmUninstall'),
                  child: _content(accent),
                ),
              ),
            ),
          ),
        ),
        Positioned(
          left: 24, bottom: 18,
          child: Text(
            widget.uninstall ? 'QW 多线程下载管理器 · 卸载' : 'QW 多线程下载管理器 · 安装',
            style: TextStyle(fontSize: 10.5, color: _dark ? Colors.white30 : Colors.black26),
          ),
        ),
        const Positioned(top: 0, left: 0, right: 0, child: _SetupWindowBar()),
      ],
    );
  }

  Widget _content(Color accent) {
    if (_step == 1) return _progress(accent);
    if (_step == 2) return _done(accent);
    return widget.uninstall ? _uninstallConfirm(accent) : _installWelcome(accent);
  }

  Widget _installWelcome(Color accent) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(children: [
          Container(
            width: 44, height: 44,
            decoration: BoxDecoration(
              borderRadius: BorderRadius.circular(12),
              gradient: LinearGradient(colors: [accent, const Color(0xFF8A6BFF)]),
            ),
            child: const Icon(Icons.download_rounded, color: Colors.white, size: 24),
          ),
          const SizedBox(width: 14),
          const Expanded(
            child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
              Text('安装 QW 多线程下载管理器', style: TextStyle(fontSize: 19, fontWeight: FontWeight.w800)),
              SizedBox(height: 3),
              Text('Rust 引擎 + Flutter 界面 · 默认内置引擎 A', style: TextStyle(fontSize: 11.5)),
            ]),
          ),
        ]),
        const SizedBox(height: 22),
        _line('安装位置', _dir, onTap: _pickDir),
        if (_reason.isNotEmpty) ...[
          const SizedBox(height: 4),
          Text('推荐理由：$_reason', style: TextStyle(fontSize: 10.5, color: _dark ? Colors.white38 : Colors.black38)),
        ],
        const SizedBox(height: 16),
        _check('创建桌面快捷方式', _desktopIcon, (v) => setState(() => _desktopIcon = v)),
        _check('开机自启动（可在设置里关闭）', _autostart, (v) => setState(() => _autostart = v)),
        _check('自动检查更新（同版本重发也会升级）', _autoUpdate, (v) => setState(() => _autoUpdate = v)),
        const SizedBox(height: 22),
        Row(children: [
          Expanded(child: LiquidButton(text: '开始安装', icon: Icons.arrow_downward_rounded, onTap: _busy ? null : _doInstall)),
          const SizedBox(width: 10),
          LiquidButton(text: '取消', primary: false, onTap: () => exit(0)),
        ]),
        if (_result.isNotEmpty) ...[
          const SizedBox(height: 12),
          Text(_result, style: const TextStyle(fontSize: 11, color: Color(0xFFFF6B6B))),
        ],
      ],
    );
  }

  Widget _uninstallConfirm(Color accent) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(children: [
          Container(
            width: 44, height: 44,
            decoration: BoxDecoration(
              borderRadius: BorderRadius.circular(12),
              color: accent.withOpacity(0.16),
            ),
            child: Icon(Icons.delete_outline_rounded, color: accent, size: 24),
          ),
          const SizedBox(width: 14),
          const Expanded(
            child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
              Text('卸载 QW 多线程下载管理器', style: TextStyle(fontSize: 19, fontWeight: FontWeight.w800)),
              SizedBox(height: 3),
              Text('安装目录、快捷方式、开机自启动会一并清理', style: TextStyle(fontSize: 11.5)),
            ]),
          ),
        ]),
        const SizedBox(height: 22),
        _line('安装目录', _dir),
        const SizedBox(height: 16),
        Text(
          '不会删除你已下载的文件。配置目录是否保留由下面的开关决定；默认连同配置一起清理。',
          style: TextStyle(fontSize: 11.5, height: 1.6, color: _dark ? Colors.white54 : Colors.black45),
        ),
        const SizedBox(height: 14),
        _check('保留配置（下载历史、设置）', _keepConfig, (v) => setState(() => _keepConfig = v)),
        const SizedBox(height: 22),
        if (!_confirmUninstall)
          Row(children: [
            Expanded(child: LiquidButton(text: '卸载', icon: Icons.delete_outline_rounded, onTap: () => setState(() => _confirmUninstall = true))),
            const SizedBox(width: 10),
            LiquidButton(text: '取消', primary: false, onTap: () => exit(0)),
          ])
        else
          Row(children: [
            Expanded(
              child: LiquidButton(
                text: '确认卸载',
                icon: Icons.warning_amber_rounded,
                onTap: _busy ? null : _beforeUninstall,
              ),
            ),
            const SizedBox(width: 10),
            LiquidButton(text: '再想想', primary: false, onTap: () => setState(() => _confirmUninstall = false)),
          ]),
        if (_result.isNotEmpty) ...[
          const SizedBox(height: 12),
          Text(_result, style: const TextStyle(fontSize: 11, color: Color(0xFFFF6B6B))),
        ],
      ],
    );
  }

  Widget _progress(Color accent) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(widget.uninstall ? '正在卸载' : '正在安装', style: const TextStyle(fontSize: 19, fontWeight: FontWeight.w800)),
        const SizedBox(height: 6),
        Text(_phase, style: TextStyle(fontSize: 11.5, color: _dark ? Colors.white54 : Colors.black45)),
        const SizedBox(height: 20),
        ClipRRect(
          borderRadius: BorderRadius.circular(9),
          child: LinearProgressIndicator(
            value: _prog <= 0 ? null : _prog,
            minHeight: 9,
            backgroundColor: _dark ? Colors.white10 : Colors.black12,
            color: accent,
          ),
        ),
        const SizedBox(height: 10),
        Row(children: [
          Expanded(child: Text(_file, maxLines: 1, overflow: TextOverflow.ellipsis,
            style: TextStyle(fontSize: 10.5, color: _dark ? Colors.white38 : Colors.black38))),
          Text('${(_prog * 100).round()}%', style: TextStyle(fontSize: 10.5, fontWeight: FontWeight.w700, color: accent)),
        ]),
      ],
    );
  }

  Widget _done(Color accent) {
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(children: [
          Icon(_ok ? Icons.check_circle_rounded : Icons.error_rounded, color: _ok ? const Color(0xFF33C47A) : accent, size: 30),
          const SizedBox(width: 12),
          Text(_ok ? (widget.uninstall ? '卸载完成' : '安装完成') : (widget.uninstall ? '卸载失败' : '安装失败'),
            style: const TextStyle(fontSize: 19, fontWeight: FontWeight.w800)),
        ]),
        const SizedBox(height: 14),
        Text(_result, style: TextStyle(fontSize: 12, height: 1.6, color: _dark ? Colors.white70 : Colors.black54)),
        const SizedBox(height: 24),
        Row(children: [
          if (_ok && !widget.uninstall)
            Expanded(child: LiquidButton(text: '立即运行', icon: Icons.play_arrow_rounded, onTap: () {
              final exe = '$_dir\\QWDownloadManager.exe';
              Process.start(exe, [], mode: ProcessStartMode.detached);
              exit(0);
            })),
          if (_ok && !widget.uninstall) const SizedBox(width: 10),
          Expanded(child: LiquidButton(text: '关闭', primary: !_ok || widget.uninstall, onTap: () => exit(_ok ? 0 : 1))),
        ]),
      ],
    );
  }

  Widget _line(String label, String value, {VoidCallback? onTap}) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(10),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(10),
          color: _dark ? Colors.white.withOpacity(0.04) : Colors.black.withOpacity(0.035),
        ),
        child: Row(children: [
          Text(label, style: TextStyle(fontSize: 11, color: _dark ? Colors.white54 : Colors.black45)),
          const SizedBox(width: 12),
          Expanded(child: Text(value, maxLines: 1, overflow: TextOverflow.ellipsis,
            style: const TextStyle(fontSize: 11.5, fontWeight: FontWeight.w600))),
          if (onTap != null) Icon(Icons.edit_rounded, size: 14, color: _dark ? Colors.white38 : Colors.black38),
        ]),
      ),
    );
  }

  Widget _check(String label, bool value, ValueChanged<bool> onChanged) {
    return Row(children: [
      Expanded(child: Text(label, style: const TextStyle(fontSize: 11.5))),
      Switch.adaptive(value: value, onChanged: onChanged),
    ]);
  }
}

/// 安装/卸载窗口的无边框标题栏。窗口不可缩放，只保留拖动和关闭。
class _SetupWindowBar extends StatelessWidget {
  const _SetupWindowBar();

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    return SizedBox(
      height: 36,
      child: Row(
        children: [
          Expanded(
            child: MouseRegion(
              cursor: SystemMouseCursors.move,
              child: GestureDetector(
                behavior: HitTestBehavior.opaque,
                onPanStart: (_) {
                  if (Platform.isWindows) windowManager.startDragging();
                },
                child: Align(
                  alignment: Alignment.centerLeft,
                  child: Padding(
                    padding: const EdgeInsets.only(left: 16),
                    child: Text(
                      'QW 多线程下载管理器 · 安装向导',
                      style: TextStyle(
                        fontSize: 11,
                        color: isDark ? Colors.white38 : Colors.black38,
                      ),
                    ),
                  ),
                ),
              ),
            ),
          ),
          if (Platform.isWindows)
            InkWell(
              onTap: () => windowManager.close(),
              borderRadius: BorderRadius.circular(7),
              child: const Padding(
                padding: EdgeInsets.all(7),
                child: Icon(Icons.close_rounded, size: 14),
              ),
            ),
          const SizedBox(width: 8),
        ],
      ),
    );
  }
}
