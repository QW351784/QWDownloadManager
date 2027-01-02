import 'dart:math' as math;

import 'package:flutter/material.dart';
import 'package:shared_preferences/shared_preferences.dart';

class EngineDef {
  final String letter;
  final String id;
  final String name;
  final String desc;
  final List<String> caps;
  final bool ready;
  final bool approx;
  final bool builtin;
  final bool compat;
  const EngineDef(this.letter, this.id, this.name, this.desc,
      {this.caps = const [], this.ready = false, this.approx = false, this.builtin = false, this.compat = false});
  bool get available => ready || approx || compat;
}

class AnimDef {
  final String key;
  final String zh;
  final bool defaultOn;
  const AnimDef(this.key, this.zh, {this.defaultOn = true});
}

/// 全局动画时钟。单独包一层是为了给外面一个公开的「有没有人听」判断；
/// ValueNotifier.hasListeners 是 protected，不能在 Ui 类里直接读。
class UiTick extends ValueNotifier<double> {
  UiTick() : super(0);
  bool get hasSubscribers => hasListeners;
}

class Ui {
  static const List<AnimDef> anims = [
    AnimDef('glass', '液态玻璃材质'),
    AnimDef('blur', '实时模糊', defaultOn: false),
    AnimDef('refraction', '光影折射'),
    AnimDef('raytrace', '光追反射'),
    AnimDef('water', '水纹动画'),
    AnimDef('sweep', '扫光带'),
    AnimDef('particles', '粒子特效', defaultOn: false),
    AnimDef('blobs', '背景光斑漂浮'),
    AnimDef('dockSpring', 'Dock 弹簧动画'),
    AnimDef('dockGlass', 'Dock 玻璃效果'),
    AnimDef('pageTransition', '页面切换动画'),
    AnimDef('buttonPress', '按钮按压回弹'),
    AnimDef('cardEntrance', '卡片入场动画'),
    AnimDef('breathing', '呼吸型动态光效'),
    AnimDef('glow', '辉光动画'),
    AnimDef('aurora', '背景动态流光'),
  ];

  static final Map<String, ValueNotifier<bool>> _map = {
    for (final a in anims) a.key: ValueNotifier<bool>(a.defaultOn),
  };
  static ValueNotifier<bool> on(String key) => _map[key] ?? ValueNotifier<bool>(true);
  static bool isOn(String key) => _map[key]?.value ?? true;
  static ValueNotifier<bool> get glass => on('glass');
  static ValueNotifier<bool> get particles => on('particles');
  static ValueNotifier<bool> get realtimeBlur => on('blur');
  static ValueNotifier<bool> get refraction => on('refraction');

  /// A 始终是内置引擎且排第一；B-K 是 10 个活跃上游引擎，L 是 IDM 兼容层。
  /// 2026-12-31 移除自 2025-08 起停更的 Persepolis，后续字母顺延。
  static const List<EngineDef> engines = [
    EngineDef('A', 'builtin', 'QW 内置引擎', '集合各引擎长处 · 自适应 HTTP/断点校验 · 多协议路由 · 默认',
        caps: ['HTTP/HTTPS', 'Range/If-Range 校验', '动态分段', '预分配', '断点校验续传', '自定义头', 'BT/magnet/eD2k/FTP', 'HLS/DASH', 'yt-dlp'],
        ready: true, builtin: true),
    EngineDef('B', 'mdm', 'MDM', 'Rust · Tauri · 上游核心引擎逐行 1:1',
        caps: ['HTTP', '多连接', 'Rust', '断点续传'], ready: true),
    EngineDef('C', 'ghost', 'Ghost Downloader 3', 'Python · HTTP/解析器链/BT/eD2k/YouTube/FTP/ZIP/FFmpeg 全量逐行 1:1',
        caps: ['HTTP', 'BT', 'eD2k', 'FTP', 'HLS', 'YouTube', 'ZIP'], ready: true),
    EngineDef('D', 'gopeed', 'Gopeed', 'Go · HTTP/BT/eD2k/FTP/HLS 逐行 1:1',
        caps: ['HTTP', 'BT', 'eD2k', 'FTP', 'HLS'], ready: true),
    EngineDef('E', 'ab', 'AB Download Manager', 'Kotlin · HTTP/队列/事件逐行 1:1',
        caps: ['HTTP', '队列', '分段', '定时'], ready: true),
    EngineDef('F', 'fluxdown', 'FluxDown', 'Rust · 上游核心引擎逐行 1:1（HTTP/FTP/BT/eD2K/HLS/DASH）',
        caps: ['HTTP', 'FTP', 'BT', 'eD2K', 'HLS', 'DASH'], ready: true),
    EngineDef('G', 'xdm', 'XDM', 'Kotlin · HTTP/HLS/DASH/转封装逐行 1:1',
        caps: ['HTTP', 'HLS', 'DASH', '画质选择'], ready: true),
    EngineDef('H', 'jdownloader', 'JDownloader 2', 'Java · 核心引擎逐行 1:1（WatchDog/Controller/账号/代理/NTLM/DirectHTTP）',
        caps: ['网盘', '插件', '队列', '账号', '代理'], ready: true),
    EngineDef('I', 'motrix', 'Motrix 2.7.3', 'Electron · aria2 · 核心适配层逐行 1:1',
        caps: ['aria2', 'BT', '磁力', 'RPC'], ready: true),
    EngineDef('J', 'dlman', 'DLMan', 'Rust · 多段/队列/调度/流媒体 · 上游 1:1',
        caps: ['HTTP', 'HLS', 'DASH', 'Rust'], ready: true),
    EngineDef('K', 'risuko', 'Risuko', 'Rust · 上游全量 1:1（HTTP/FTP/SFTP/HLS/Usenet/RPC/BT/eD2k）',
        caps: ['HTTP', 'BT', 'eD2k', 'FTP', 'RPC'], ready: true),
    EngineDef('L', 'idm', 'IDM 兼容层', '兼容层 · .ef2/浏览器接管/命令行/剪贴板/分类/队列/多连接',
        caps: ['.ef2', '浏览器接管', '命令行', '剪贴板', '队列', '分类', '多连接'], ready: true),
  ];

  static final material = ValueNotifier<String>('auto');
  static final engine = ValueNotifier<String>('builtin');
  static final themeMode = ValueNotifier<ThemeMode>(ThemeMode.system);
  static final conns = ValueNotifier<int>(8);
  static final speedLimit = ValueNotifier<int>(0);
  static final maxConcurrentDownloads = ValueNotifier<int>(3);
  static final clipboardWatch = ValueNotifier<bool>(true);
  static final autostart = ValueNotifier<bool>(false);
  static final autoUpdate = ValueNotifier<bool>(true);
  static final downloadDir = ValueNotifier<String>('');
  static final firstRun = ValueNotifier<bool>(true);

  static final UiTick tick = UiTick();
  static final ValueNotifier<double> frameMs = ValueNotifier<double>(0);
  static final ValueNotifier<int> burstSeq = ValueNotifier<int>(0);
  static final ValueNotifier<Offset> burstAt = ValueNotifier<Offset>(Offset.zero);
  static void burst(Offset p) { burstAt.value = p; burstSeq.value++; }

  /// 管家 1.4 同款：主题切换动画的点击原点（全局坐标）。
  static final ValueNotifier<Offset?> themeOrigin = ValueNotifier<Offset?>(null);

  /// 音频律动、自定义字体、低 GPU 省电、慢速时钟与指针拖尾。
  /// 主题/粒子组件会读取这些状态；主程序不启用时保持默认值即可。
  static final ValueNotifier<double> audio = ValueNotifier<double>(0);
  static final ValueNotifier<String> fontPath = ValueNotifier<String>('');
  static final ValueNotifier<bool> lowGpu = ValueNotifier<bool>(false);
  static final ValueNotifier<double> tickSlow = ValueNotifier<double>(0);
  static final ValueNotifier<bool> idle = ValueNotifier<bool>(false);
  static final ValueNotifier<Offset> trailAt = ValueNotifier<Offset>(Offset.zero);
  static final ValueNotifier<int> trailSeq = ValueNotifier<int>(0);
  static int _lastTrailMs = 0;
  static void trail(Offset p) {
    final now = DateTime.now().millisecondsSinceEpoch;
    if (now - _lastTrailMs < 28) return;
    _lastTrailMs = now;
    trailAt.value = p;
    trailSeq.value++;
  }

  static const spring = Cubic(0.34, 1.56, 0.64, 1.0);
  static const soft = Cubic(0.22, 1.0, 0.36, 1.0);

  static Duration dur(String key, int ms) => isOn(key) ? Duration(milliseconds: ms) : Duration.zero;
  static Curve curve(String key) => isOn(key) ? spring : Curves.linear;

  static const List<String> _perFrameKeys = [
    'blur', 'refraction', 'raytrace', 'water', 'sweep',
    'particles', 'blobs', 'breathing', 'glow', 'aurora',
  ];

  static bool get perFrameActive {
    for (final k in _perFrameKeys) {
      if (_map[k]?.value ?? false) return true;
    }
    return false;
  }

  static Future<void> load() async {
    final p = await SharedPreferences.getInstance();
    for (final a in anims) {
      final v = p.getBool('anim_${a.key}');
      if (v != null) _map[a.key]!.value = v;
    }
    material.value = p.getString('material') ?? 'auto';
    engine.value = p.getString('engine') ?? 'builtin';
    if (!engines.any((e) => e.id == engine.value && e.ready)) engine.value = 'builtin';
    final t = p.getString('theme') ?? 'system';
    themeMode.value = t == 'light' ? ThemeMode.light : (t == 'dark' ? ThemeMode.dark : ThemeMode.system);
    conns.value = p.getInt('conns') ?? 8;
    speedLimit.value = p.getInt('limit') ?? 0;
    maxConcurrentDownloads.value = p.getInt('max_concurrent_downloads') ?? 3;
    clipboardWatch.value = p.getBool('clipboard') ?? true;
    autostart.value = p.getBool('autostart') ?? false;
    downloadDir.value = p.getString('dir') ?? '';
    firstRun.value = p.getBool('first_run') ?? true;
  }

  static Future<void> save() async {
    final p = await SharedPreferences.getInstance();
    // 16 项设置一次性提交并统一等待，不再逐项串行 await 往返平台通道。
    await Future.wait<bool>([
      for (final a in anims) p.setBool('anim_${a.key}', _map[a.key]!.value),
      p.setString('material', material.value),
      p.setString('engine', engine.value),
      p.setString('theme', themeMode.value == ThemeMode.light
          ? 'light'
          : (themeMode.value == ThemeMode.dark ? 'dark' : 'system')),
      p.setInt('conns', conns.value),
      p.setInt('limit', speedLimit.value),
      p.setInt('max_concurrent_downloads', maxConcurrentDownloads.value),
      p.setBool('clipboard', clipboardWatch.value),
      p.setBool('autostart', autostart.value),
      p.setString('dir', downloadDir.value),
      p.setBool('first_run', firstRun.value),
    ]);
  }

  static String formatBytes(num? v) {
    final n = (v ?? 0).toDouble();
    if (n < 1024) return '${n.toStringAsFixed(0)} B';
    if (n < 1024 * 1024) return '${(n / 1024).toStringAsFixed(1)} KB';
    if (n < 1024 * 1024 * 1024) return '${(n / 1024 / 1024).toStringAsFixed(1)} MB';
    return '${(n / 1024 / 1024 / 1024).toStringAsFixed(2)} GB';
  }

  static String formatSpeed(num? v) => '${formatBytes(v)}/s';

  static String formatEta(num? s) {
    final n = (s ?? 0).toInt();
    if (n <= 0) return '--';
    if (n < 60) return '${n}s';
    if (n < 3600) return '${(n / 60).floor()}m ${n % 60}s';
    return '${(n / 3600).floor()}h ${(n % 3600) ~/ 60}m';
  }
}

class WaveHistory {
  static const int cap = 72;
  final List<double> _v = List.filled(cap, 0);
  int _i = 0;
  void push(double speed) {
    _v[_i] = speed;
    _i = (_i + 1) % cap;
  }
  List<double> get data => List.generate(cap, (k) => _v[(_i + k) % cap]);
  double get max => _v.fold<double>(0, math.max);
}
