import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:window_manager/legacy.dart';
import 'package:path_provider/path_provider.dart';

import 'bridge.dart';
import 'm3u8_options.dart';
import 'bili_options.dart';
import 'xdm_options.dart';
import 'ytdlp_options.dart';
import 'state.dart';
import 'theme.dart';
import 'update_util.dart';
import 'widgets.dart';
import 'window_fx.dart';
import 'yunx.dart';

class HomePage extends StatefulWidget {
  final VoidCallback onNewTask;
  const HomePage({super.key, required this.onNewTask});
  @override
  State<HomePage> createState() => _HomePageState();
}

class _HomePageState extends State<HomePage> {
  final WaveHistory _wave = WaveHistory();
  List<TaskItem> _tasks = [];
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    _poll();
    _timer = Timer.periodic(const Duration(milliseconds: 700), (_) => _poll());
  }

  void _poll() {
    if (!mounted) return;
    final list = QwBridge.instance.list();
    var speed = 0;
    for (final t in list) {
      speed += t.speed;
    }
    _wave.push(speed.toDouble());
    if (mounted) setState(() => _tasks = list);
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  Future<void> _openFolder(TaskItem t) async {
    try {
      if (Platform.isWindows) {
        await Process.run('explorer.exe', ['/select,', '${t.dir}\\${t.name}']);
      } else if (Platform.isMacOS) {
        await Process.run('open', ['-R', '${t.dir}/${t.name}']);
      } else {
        await Process.run('xdg-open', [t.dir]);
      }
    } catch (_) {}
  }

  Future<void> _remove(TaskItem t) async {
    final cfgRes = QwBridge.instance.generalConfigGet();
    final cfg = cfgRes['success'] == true && cfgRes['config'] is Map
        ? Map<String, dynamic>.from(cfgRes['config'] as Map)
        : <String, dynamic>{};
    var deleteFiles = cfg['shouldDeleteFilesOnRemove'] == true;
    final ok = await showDialog<bool>(
      context: context,
      barrierColor: Colors.black.withOpacity(0.35),
      builder: (c) => StatefulBuilder(
        builder: (ctx, setState) => AlertDialog(
          title: Text(t.doneAll ? '从列表移除？' : '取消这个下载？'),
          content: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(t.doneAll ? '确定要从列表移除该任务吗？' : '确定要取消并移除该任务吗？'),
              const SizedBox(height: 8),
              CheckboxListTile(
                contentPadding: EdgeInsets.zero,
                controlAffinity: ListTileControlAffinity.leading,
                dense: true,
                value: deleteFiles,
                onChanged: (v) => setState(() => deleteFiles = v ?? false),
                title:
                    const Text('同时删除已下载的文件', style: TextStyle(fontSize: 12.5)),
              ),
            ],
          ),
          actions: [
            TextButton(
                onPressed: () => Navigator.pop(ctx, false),
                child: const Text('再想想')),
            FilledButton(
                onPressed: () => Navigator.pop(ctx, true),
                child: Text(t.doneAll ? '移除' : '取消下载')),
          ],
        ),
      ),
    );
    if (ok == true) {
      if (deleteFiles) QwBridge.instance.cancel(t.id, true);
      QwBridge.instance.remove(t.id);
      _poll();
    }
  }

  bool _editingOptions = false;

  void _toast(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(message)));
  }

  /// 已存在任务：按保存的选项重新解析草稿，编辑后只在下次继续下载时生效。
  Future<void> _editM3u8Options(TaskItem t) async {
    if (_editingOptions) return;
    if (t.doneAll) {
      _toast('任务已完成，无需编辑选项');
      return;
    }
    final bridge = QwBridge.instance;
    _editingOptions = true;
    try {
      if (t.engine != 'ghost') {
        _toast('仅 Ghost 引擎任务支持 M3U8 选项');
        return;
      }
      if (t.running) {
        bridge.pause(t.id);
        _toast('已暂停任务，正在解析当前选项…');
        for (var i = 0; i < 24; i++) {
          await Future.delayed(const Duration(milliseconds: 250));
          final now = bridge.list().where((x) => x.id == t.id).toList();
          if (now.isEmpty || !now.first.running) break;
        }
      }
      if (!mounted) return;
      final start = bridge.m3u8TaskInspectStart(t.id);
      if (start['success'] != true) {
        _toast(start['message']?.toString() ?? '解析启动失败');
        return;
      }
      Map<String, dynamic>? res;
      for (var i = 0; i < 160; i++) {
        await Future.delayed(const Duration(milliseconds: 250));
        if (!mounted) return;
        final poll = bridge.m3u8InspectPoll();
        if (poll['success'] != true || poll['running'] == true) continue;
        final result = poll['result'];
        if (result is Map) res = result.cast<String, dynamic>();
        break;
      }
      if (!mounted) return;
      if (res == null) {
        _toast('解析超时，稍后再试');
        return;
      }
      if (res['success'] != true) {
        _toast(res['message']?.toString() ?? '解析失败');
        return;
      }
      if (res['matched'] != true) {
        _toast('该任务不是 M3U8/DASH，暂无选项可编辑');
        return;
      }
      final picked = await showM3u8OptionsDialog(context, res);
      if (picked == null || !mounted) return;
      final current = bridge.m3u8TaskOptionsGet(t.id);
      final base = current['options'] is Map
          ? (current['options'] as Map).cast<String, dynamic>()
          : <String, dynamic>{};
      final merged = <String, dynamic>{...base, ...picked};
      final saved = bridge.m3u8TaskOptionsSet(t.id, merged);
      if (saved['success'] == true) {
        _toast('M3U8 选项已保存，继续下载时生效');
        _poll();
      } else {
        _toast(saved['message']?.toString() ?? '保存失败');
      }
    } finally {
      _editingOptions = false;
    }
  }

  Future<void> _relinkTask(TaskItem t) async {
    final ctrl = TextEditingController();
    final value = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('更换链接'),
        content: SizedBox(
          width: 460,
          child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                const Text('仅接受与原任务大小一致且支持 Range 的新链接；原文件名与已下载进度保留。',
                    style: TextStyle(fontSize: 11.5)),
                const SizedBox(height: 10),
                TextField(
                  controller: ctrl,
                  autofocus: true,
                  decoration: const InputDecoration(
                    labelText: '新的下载链接',
                    hintText: 'http:// 或 https:// 开头',
                  ),
                ),
              ]),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
              onPressed: () => Navigator.pop(ctx, ctrl.text.trim()),
              child: const Text('更换')),
        ],
      ),
    );
    if (value == null || value.isEmpty) return;
    _toast('正在核对新链接内容…');
    final res = await QwBridge.instance.relinkTaskAsync(t.id, value);
    if (!mounted) return;
    if (res['success'] == true) {
      _toast('已更换链接，继续任务将从新地址下载');
      _poll();
    } else {
      _toast(res['message']?.toString() ?? '更换链接失败');
    }
  }

  bool _looksLikeBiliUrl(String url) {
    final host = Uri.tryParse(url.trim())?.host.toLowerCase() ?? '';
    return host == 'bilibili.com' ||
        host.endsWith('.bilibili.com') ||
        host == 'b23.tv' ||
        host.endsWith('.b23.tv') ||
        host == 'bili2233.cn' ||
        host.endsWith('.bili2233.cn');
  }

  bool _looksLikeBili(TaskItem t) => _looksLikeBiliUrl(t.url);

  /// 只有清单类链接或已存过 m3u8 选项的任务才显示「M3U8 选项」，避免普通直链误触。
  bool _looksLikeManifest(TaskItem t) {
    if (_looksLikeBili(t)) return false;
    if (t.hasOptions) return true;
    final path = t.url.toLowerCase().split('?').first.split('#').first;
    return path.contains('.m3u8') ||
        path.contains('.m3u') ||
        path.contains('.mpd') ||
        path.contains('.ism/manifest') ||
        path.contains('playlist.json');
  }

  /// 已存在 Bilibili 任务：重新解析草稿并保存选集/画质/字幕/弹幕/裁剪选项。
  Future<void> _editBiliOptions(TaskItem t) async {
    if (_editingOptions) return;
    if (t.doneAll) {
      _toast('任务已完成，无需编辑选项');
      return;
    }
    final bridge = QwBridge.instance;
    _editingOptions = true;
    try {
      if (t.engine != 'ghost') {
        _toast('仅 Ghost 引擎任务支持 Bilibili 选项');
        return;
      }
      if (t.running) {
        bridge.pause(t.id);
        _toast('已暂停任务，正在解析当前选项…');
        for (var i = 0; i < 24; i++) {
          await Future.delayed(const Duration(milliseconds: 250));
          final now = bridge.list().where((x) => x.id == t.id).toList();
          if (now.isEmpty || !now.first.running) break;
        }
      }
      if (!mounted) return;
      final start = bridge.biliTaskInspectStart(t.id);
      if (start['success'] != true) {
        _toast(start['message']?.toString() ?? '解析启动失败');
        return;
      }
      Map<String, dynamic>? res;
      for (var i = 0; i < 160; i++) {
        await Future.delayed(const Duration(milliseconds: 250));
        if (!mounted) return;
        final poll = bridge.biliInspectPoll();
        if (poll['success'] != true || poll['running'] == true) continue;
        final result = poll['result'];
        if (result is Map) res = result.cast<String, dynamic>();
        break;
      }
      if (!mounted) return;
      if (res == null) {
        _toast('解析超时，稍后再试');
        return;
      }
      if (res['success'] != true) {
        _toast(res['message']?.toString() ?? '解析失败');
        return;
      }
      if (res['matched'] != true) {
        _toast('该任务不是 Bilibili 链接，暂无选项可编辑');
        return;
      }
      final picked = await showBiliOptionsDialog(context, res);
      if (picked == null || !mounted) return;
      final saved = bridge.biliTaskOptionsSet(t.id, picked);
      if (saved['success'] == true) {
        _toast('Bilibili 选项已保存，继续下载时生效');
        _poll();
      } else {
        _toast(saved['message']?.toString() ?? '保存失败');
      }
    } finally {
      _editingOptions = false;
    }
  }

  Future<void> _showChecksumDialog(TaskItem t) async {
    await showDialog<void>(
      context: context,
      builder: (_) =>
          _ChecksumDialog(taskId: t.id, name: t.name, onChanged: _poll),
    );
  }

  Future<void> _launchExternal(String target) async {
    try {
      if (Platform.isWindows) {
        await Process.run('cmd', ['/c', 'start', '', target]);
      } else if (Platform.isMacOS) {
        await Process.run('open', [target]);
      } else {
        await Process.run('xdg-open', [target]);
      }
    } catch (_) {}
  }

  Future<void> _showXdmPreview(TaskItem t) async {
    final r = QwBridge.instance.xdmPreviewLink(t.id);
    if (!mounted) return;
    if (r['ok'] != true) {
      _toast(r['error']?.toString() ?? '暂时无法预览：任务尚未进入下载阶段');
      return;
    }
    final url = r['url']?.toString() ?? '';
    final playlist = r['playlist']?.toString() ?? '';
    if (url.isEmpty) {
      _toast('预览服务未返回可用地址');
      return;
    }
    await showDialog<void>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('XDM 边下边看'),
        content: SizedBox(
          width: 520,
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(t.name,
                  maxLines: 2,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(fontWeight: FontWeight.w700)),
              const SizedBox(height: 12),
              const Text('预览地址（仅本机可访问，关闭任务或关闭预览后失效）：'),
              const SizedBox(height: 6),
              SelectableText(url, style: const TextStyle(fontSize: 12.5)),
              if (playlist.isNotEmpty) ...[
                const SizedBox(height: 12),
                const Text('播放列表缓存：'),
                const SizedBox(height: 6),
                SelectableText(playlist,
                    style: const TextStyle(fontSize: 12.5)),
              ],
            ],
          ),
        ),
        actions: [
          TextButton(
            onPressed: () async {
              await Clipboard.setData(ClipboardData(text: url));
              if (mounted) _toast('预览地址已复制');
            },
            child: const Text('复制地址'),
          ),
          if (playlist.isNotEmpty)
            TextButton(
              onPressed: () => _launchExternal(playlist),
              child: const Text('打开播放列表'),
            ),
          TextButton(
            onPressed: () => _launchExternal(url),
            child: const Text('用系统播放器打开'),
          ),
          FilledButton(
            onPressed: () {
              QwBridge.instance.xdmPreviewClose(t.id);
              Navigator.of(ctx).pop();
            },
            child: const Text('关闭预览'),
          ),
        ],
      ),
    );
    QwBridge.instance.xdmPreviewClose(t.id);
  }

  Future<void> _editMotrixTaskTrackers(TaskItem t) async {
    await showDialog<void>(
      context: context,
      builder: (_) => _MotrixTaskTrackerDialog(task: t),
    );
    _poll();
  }

  void _pauseAll() {
    final running = _tasks.where((t) => t.running).toList();
    for (final t in running) {
      QwBridge.instance.pause(t.id);
    }
    _poll();
  }

  Future<void> _openQueues() async {
    await showDialog<void>(
      context: context,
      barrierColor: Colors.black.withOpacity(0.38),
      builder: (_) => const _QueuesDialog(),
    );
    _poll();
  }

  @override
  Widget build(BuildContext context) {
    final running = _tasks.where((t) => t.running).length;
    final done = _tasks.where((t) => t.doneAll).length;
    var speed = 0;
    for (final t in _tasks) {
      speed += t.speed;
    }
    return Padding(
      padding: const EdgeInsets.fromLTRB(24, 20, 24, 0),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          PageTitle(
            title: '下载',
            subtitle: 'Rust 多线程引擎 · 动态分段 · 工作窃取 · 断点续传',
            trailing: QwWave(history: _wave, speed: speed),
          ),
          const SizedBox(height: 14),
          Row(
            children: [
              StatPill(
                  label: '正在下载',
                  value: '$running',
                  color: const Color(0xFF2F7BFF)),
              const SizedBox(width: 8),
              StatPill(
                  label: '已完成', value: '$done', color: const Color(0xFF1FAF62)),
              const SizedBox(width: 8),
              StatPill(
                  label: '总速度',
                  value: Ui.formatSpeed(speed),
                  color: const Color(0xFF8A6BFF)),
              const Spacer(),
              _FlatAction(
                  text: '队列', icon: Icons.queue_rounded, onTap: _openQueues),
              const SizedBox(width: 6),
              if (running > 0)
                _FlatAction(
                    text: '全部暂停',
                    icon: Icons.pause_circle_outline_rounded,
                    onTap: _pauseAll),
              const SizedBox(width: 8),
              LiquidButton(
                  text: '新建任务',
                  icon: Icons.add_rounded,
                  onTap: widget.onNewTask),
            ],
          ),
          const SizedBox(height: 16),
          Expanded(
            child: _tasks.isEmpty
                ? EmptyHint(
                    icon: Icons.cloud_download_rounded,
                    title: '还没有下载任务',
                    body: '复制一个直链，点「新建任务」；或把链接直接粘进来。\n浏览器扩展装好后会自动接管下载。',
                    action: LiquidButton(
                        text: '新建第一个任务',
                        icon: Icons.add_rounded,
                        onTap: widget.onNewTask),
                  )
                : ListView.separated(
                    padding: const EdgeInsets.only(bottom: 120),
                    itemCount: _tasks.length,
                    separatorBuilder: (_, __) => const SizedBox(height: 9),
                    itemBuilder: (c, i) {
                      final t = _tasks[i];
                      return Entrance(
                        index: i,
                        key: ValueKey('task-${t.id}'),
                        child: TaskCard(
                          name: t.name,
                          url: t.url,
                          progress: t.progress,
                          segments: t.segments
                              .map((s) => SegmentItemView(
                                  start: s.start,
                                  end: s.end,
                                  written: s.written,
                                  done: s.done))
                              .toList(),
                          running: t.running,
                          done: t.doneAll,
                          paused: t.paused,
                          error: t.statusCode == 4,
                          errorText: t.error.isEmpty ? '下载失败' : t.error,
                          speed: Ui.formatSpeed(t.speed),
                          eta: Ui.formatEta(t.eta),
                          // 流式任务（HLS/DASH）在拿到全部分段大小时 total 才非 0；
                          // 未知总长时只显示已完成字节，避免出现“done / 0 B”。
                          sizeText: t.total > 0
                              ? '${Ui.formatBytes(t.done)} / ${Ui.formatBytes(t.total)}'
                              : Ui.formatBytes(t.done),
                          conns: t.conns,
                          kind: t.kind,
                          onPause: () {
                            QwBridge.instance.pause(t.id);
                            _poll();
                          },
                          onResume: () {
                            QwBridge.instance.resume(t.id);
                            _poll();
                          },
                          onOpenFolder: () => _openFolder(t),
                          onRemove: () => _remove(t),
                          onRelink: t.engine == 'ghost' &&
                                  !t.doneAll &&
                                  t.statusCode != 5 &&
                                  !_looksLikeManifest(t)
                              ? () => _relinkTask(t)
                              : null,
                          editOptionsTip:
                              _looksLikeBili(t) ? 'Bili 选项' : 'M3U8 选项',
                          onEditOptions: t.engine == 'ghost' && !t.doneAll
                              ? (_looksLikeBili(t)
                                  ? () => _editBiliOptions(t)
                                  : (_looksLikeManifest(t)
                                      ? () => _editM3u8Options(t)
                                      : null))
                              : null,
                          onChecksum:
                              t.doneAll ? () => _showChecksumDialog(t) : null,
                          onPreview: t.engine == 'xdm' &&
                                  t.statusCode == 1 &&
                                  !t.doneAll
                              ? () => _showXdmPreview(t)
                              : null,
                          onTracker: t.engine == 'motrix' &&
                                  t.engineTaskId.isNotEmpty &&
                                  !t.doneAll
                              ? () => _editMotrixTaskTrackers(t)
                              : null,
                        ),
                      );
                    },
                  ),
          ),
        ],
      ),
    );
  }
}

const List<String> _queueDayNames = [
  'MONDAY',
  'TUESDAY',
  'WEDNESDAY',
  'THURSDAY',
  'FRIDAY',
  'SATURDAY',
  'SUNDAY',
];
const List<String> _queueDayLabels = ['一', '二', '三', '四', '五', '六', '日'];

String _queueStatusText(int code) {
  switch (code) {
    case 0:
      return '排队中';
    case 1:
      return '下载中';
    case 2:
      return '已暂停';
    case 3:
      return '已完成';
    case 4:
      return '失败';
    case 5:
      return '已取消';
    default:
      return '未知';
  }
}

String _queueTimeText(String value) {
  final parts = value.split(':');
  if (parts.length >= 2) return '${parts[0]}:${parts[1]}';
  return value;
}

/// AB 队列管理面板：对应上游 AB Download Manager 的队列列表/队列配置/队列项排序。
/// 所有变更都通过 `qw_queue_*` FFI 落到 Rust `QueueManager`，状态 700ms 轮询刷新。
class _QueuesDialog extends StatefulWidget {
  const _QueuesDialog();
  @override
  State<_QueuesDialog> createState() => _QueuesDialogState();
}

class _QueuesDialogState extends State<_QueuesDialog> {
  Timer? _timer;
  List<QueueInfo> _queues = [];
  List<TaskItem> _tasks = [];
  bool _acting = false;

  @override
  void initState() {
    super.initState();
    _reload();
    _timer =
        Timer.periodic(const Duration(milliseconds: 700), (_) => _reload());
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  void _reload() {
    if (!mounted) return;
    final q = QwBridge.instance.queueList();
    final t = QwBridge.instance.list();
    if (!mounted) return;
    setState(() {
      _queues = q;
      _tasks = t;
    });
  }

  void _toast(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(message)));
  }

  TaskItem? _taskOf(int id) {
    for (final t in _tasks) {
      if (t.id == id) return t;
    }
    return null;
  }

  String _queueNameOfTask(int taskId) {
    for (final q in _queues) {
      if (q.queueItems.contains(taskId)) return q.name;
    }
    return '';
  }

  Future<void> _run(Future<void> Function() action) async {
    if (_acting) return;
    _acting = true;
    try {
      await action();
    } finally {
      _acting = false;
      _reload();
    }
  }

  Future<String?> _promptText({
    required String title,
    required String hint,
    String initial = '',
    String? helper,
  }) async {
    final ctrl = TextEditingController(text: initial);
    final result = await showDialog<String>(
      context: context,
      barrierColor: Colors.black.withOpacity(0.35),
      builder: (ctx) => Dialog(
        backgroundColor: Colors.transparent,
        elevation: 0,
        child: SizedBox(
          width: 380,
          child: LiquidGlass(
            radius: 22,
            padding: const EdgeInsets.all(22),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(title,
                    style: const TextStyle(
                        fontSize: 16, fontWeight: FontWeight.w700)),
                if (helper != null) ...[
                  const SizedBox(height: 6),
                  Text(helper,
                      style: TextStyle(
                          fontSize: 11.5,
                          color: Theme.of(ctx).brightness == Brightness.dark
                              ? Colors.white54
                              : Colors.black45)),
                ],
                const SizedBox(height: 12),
                TextField(
                  controller: ctrl,
                  autofocus: true,
                  decoration: InputDecoration(hintText: hint, isDense: true),
                  onSubmitted: (v) => Navigator.pop(ctx, v.trim()),
                ),
                const SizedBox(height: 16),
                Row(
                  mainAxisAlignment: MainAxisAlignment.end,
                  children: [
                    TextButton(
                        onPressed: () => Navigator.pop(ctx),
                        child: const Text('取消')),
                    const SizedBox(width: 8),
                    LiquidButton(
                        text: '确定',
                        onTap: () => Navigator.pop(ctx, ctrl.text.trim())),
                  ],
                ),
              ],
            ),
          ),
        ),
      ),
    );
    ctrl.dispose();
    return result;
  }

  Future<void> _createQueue() async {
    final name = await _promptText(title: '新建队列', hint: '队列名称', initial: '新队列');
    if (name == null || name.trim().isEmpty) return;
    await _run(() async {
      final res = QwBridge.instance.queueAdd(name.trim());
      if (res['success'] != true) {
        _toast('新建队列失败：${res['error'] ?? '未知错误'}');
      }
    });
  }

  Future<void> _renameQueue(QueueInfo q) async {
    final name =
        await _promptText(title: '重命名队列', hint: '队列名称', initial: q.name);
    if (name == null || name.trim().isEmpty || name.trim() == q.name) return;
    await _run(() async {
      final res = QwBridge.instance.queueUpdate(q.id, {'name': name.trim()});
      if (res['success'] != true) _toast('重命名失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _editConcurrency(QueueInfo q) async {
    final current = q.unlimited ? '2' : '${q.maxConcurrent}';
    final text = await _promptText(
      title: '最大同时下载数',
      hint: '正整数；0 表示不限',
      initial: current,
      helper: '与上游 QueueModel.maxConcurrent 一致，默认 2。',
    );
    if (text == null || text.isEmpty) return;
    final value = int.tryParse(text);
    if (value == null || value < 0) {
      _toast('请输入 0 或正整数');
      return;
    }
    await _run(() async {
      final res = QwBridge.instance.queueUpdate(q.id, {'maxConcurrent': value});
      if (res['success'] != true) _toast('修改并发数失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _stepConcurrency(QueueInfo q, int delta) async {
    final base = q.unlimited ? 2 : q.maxConcurrent;
    final next = (base + delta).clamp(1, 64);
    await _run(() async {
      final res = QwBridge.instance.queueUpdate(q.id, {'maxConcurrent': next});
      if (res['success'] != true) _toast('修改并发数失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _toggleStopOnEmpty(QueueInfo q) async {
    await _run(() async {
      final res = QwBridge.instance
          .queueUpdate(q.id, {'stopQueueOnEmpty': !q.stopQueueOnEmpty});
      if (res['success'] != true) _toast('修改失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _start(QueueInfo q) async {
    await _run(() async {
      final res = QwBridge.instance.queueStart(q.id);
      if (res['success'] != true) _toast('启动队列失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _stop(QueueInfo q) async {
    await _run(() async {
      final res = QwBridge.instance.queueStop(q.id);
      if (res['success'] != true) _toast('停止队列失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _deleteQueue(QueueInfo q) async {
    if (q.isMain) {
      _toast('主队列不能删除');
      return;
    }
    final ok = await showDialog<bool>(
      context: context,
      barrierColor: Colors.black.withOpacity(0.35),
      builder: (c) => _ConfirmDialog(
        title: '删除队列「${q.name}」？',
        body: '只会删除队列本身，队列里的下载任务仍保留在任务列表，不会删除文件。',
        okText: '删除',
      ),
    );
    if (ok != true) return;
    await _run(() async {
      final res = QwBridge.instance.queueDelete(q.id);
      if (res['success'] != true) _toast('删除队列失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _editSchedule(QueueInfo q) async {
    final selected = <String>{...q.daysOfWeek};
    var startText = _queueTimeText(q.startTime);
    var endText = _queueTimeText(q.endTime);
    var enabledStart = q.enabledStartTime;
    var enabledEnd = q.enabledEndTime;
    final startCtrl = TextEditingController(text: startText);
    final endCtrl = TextEditingController(text: endText);
    final timeRe = RegExp(r'^([01]\d|2[0-3]):[0-5]\d$');
    String? error;

    final result = await showDialog<Map<String, dynamic>>(
      context: context,
      barrierColor: Colors.black.withOpacity(0.35),
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setS) => Dialog(
          backgroundColor: Colors.transparent,
          elevation: 0,
          child: SizedBox(
            width: 440,
            child: LiquidGlass(
              radius: 24,
              padding: const EdgeInsets.all(22),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  const Text('定时设置',
                      style:
                          TextStyle(fontSize: 16, fontWeight: FontWeight.w700)),
                  const SizedBox(height: 6),
                  Text('队列在选中的星期按本地时间自动开始/停止；至少选择一天。',
                      style: TextStyle(
                          fontSize: 11.5,
                          color: Theme.of(ctx).brightness == Brightness.dark
                              ? Colors.white54
                              : Colors.black45)),
                  const SizedBox(height: 12),
                  Wrap(
                    spacing: 6,
                    runSpacing: 6,
                    children: [
                      for (var i = 0; i < 7; i++)
                        FilterChip(
                          label: Text('周${_queueDayLabels[i]}'),
                          selected: selected.contains(_queueDayNames[i]),
                          onSelected: (on) => setS(() {
                            if (on) {
                              selected.add(_queueDayNames[i]);
                            } else {
                              selected.remove(_queueDayNames[i]);
                            }
                          }),
                        ),
                    ],
                  ),
                  const SizedBox(height: 12),
                  Row(
                    children: [
                      Expanded(
                        child: TextField(
                          controller: startCtrl,
                          decoration: const InputDecoration(
                              labelText: '开始时间 (HH:mm)', isDense: true),
                          onChanged: (v) => startText = v.trim(),
                        ),
                      ),
                      const SizedBox(width: 10),
                      Expanded(
                        child: TextField(
                          controller: endCtrl,
                          decoration: const InputDecoration(
                              labelText: '结束时间 (HH:mm)', isDense: true),
                          onChanged: (v) => endText = v.trim(),
                        ),
                      ),
                    ],
                  ),
                  const SizedBox(height: 6),
                  Row(
                    children: [
                      FilterChip(
                        label: const Text('启用定时开始'),
                        selected: enabledStart,
                        onSelected: (v) => setS(() => enabledStart = v),
                      ),
                      const SizedBox(width: 8),
                      FilterChip(
                        label: const Text('启用定时停止'),
                        selected: enabledEnd,
                        onSelected: (v) => setS(() => enabledEnd = v),
                      ),
                    ],
                  ),
                  if (error != null) ...[
                    const SizedBox(height: 8),
                    Text(error!,
                        style: const TextStyle(
                            fontSize: 11.5, color: Color(0xFFE05252))),
                  ],
                  const SizedBox(height: 16),
                  Row(
                    mainAxisAlignment: MainAxisAlignment.end,
                    children: [
                      TextButton(
                          onPressed: () => Navigator.pop(ctx),
                          child: const Text('取消')),
                      const SizedBox(width: 8),
                      LiquidButton(
                        text: '保存',
                        onTap: () {
                          if (selected.isEmpty) {
                            setS(() => error =
                                '至少选择一天（上游约束：we have always have one day）');
                            return;
                          }
                          if (!timeRe.hasMatch(startText) ||
                              !timeRe.hasMatch(endText)) {
                            setS(() => error = '时间格式应为 HH:mm，例如 02:30');
                            return;
                          }
                          final days =
                              _queueDayNames.where(selected.contains).toList();
                          Navigator.pop(ctx, {
                            'daysOfWeek': days,
                            'startTime': '$startText:00',
                            'endTime': '$endText:00',
                            'enabledStartTime': enabledStart,
                            'enabledEndTime': enabledEnd,
                          });
                        },
                      ),
                    ],
                  ),
                ],
              ),
            ),
          ),
        ),
      ),
    );
    startCtrl.dispose();
    endCtrl.dispose();
    if (result == null) return;
    await _run(() async {
      final res =
          QwBridge.instance.queueUpdate(q.id, {'scheduledTimes': result});
      if (res['success'] != true) _toast('保存定时失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _addTasks(QueueInfo q) async {
    if (_tasks.isEmpty) {
      _toast('还没有下载任务，先新建任务再添加到队列');
      return;
    }
    final selected = <int>{};
    final result = await showDialog<List<int>>(
      context: context,
      barrierColor: Colors.black.withOpacity(0.35),
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setS) => Dialog(
          backgroundColor: Colors.transparent,
          elevation: 0,
          child: SizedBox(
            width: 480,
            height: 460,
            child: LiquidGlass(
              radius: 24,
              padding: const EdgeInsets.all(22),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text('添加任务到「${q.name}」',
                      style: const TextStyle(
                          fontSize: 16, fontWeight: FontWeight.w700)),
                  const SizedBox(height: 4),
                  Text('已在其他队列的任务会自动从原队列移出。',
                      style: TextStyle(
                          fontSize: 11.5,
                          color: Theme.of(ctx).brightness == Brightness.dark
                              ? Colors.white54
                              : Colors.black45)),
                  const SizedBox(height: 10),
                  Expanded(
                    child: ListView.builder(
                      itemCount: _tasks.length,
                      itemBuilder: (c, i) {
                        final t = _tasks[i];
                        final owner = _queueNameOfTask(t.id);
                        final inThis =
                            owner.isNotEmpty && q.queueItems.contains(t.id);
                        return CheckboxListTile(
                          dense: true,
                          value: inThis || selected.contains(t.id),
                          onChanged: inThis
                              ? null
                              : (v) => setS(() {
                                    if (v == true) {
                                      selected.add(t.id);
                                    } else {
                                      selected.remove(t.id);
                                    }
                                  }),
                          title: Text(t.name,
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                              style: const TextStyle(
                                  fontSize: 12.5, fontWeight: FontWeight.w600)),
                          subtitle: Text(
                            '${t.engine} · ${_queueStatusText(t.statusCode)}${owner.isEmpty ? '' : ' · 已在「$owner」'}',
                            style: const TextStyle(fontSize: 11),
                          ),
                          secondary: SizedBox(
                            width: 92,
                            child: Column(
                              mainAxisAlignment: MainAxisAlignment.center,
                              children: [
                                Text(
                                    '${(t.progress * 100).toStringAsFixed(0)}%',
                                    style: const TextStyle(
                                        fontSize: 10.5,
                                        fontWeight: FontWeight.w600)),
                                const SizedBox(height: 4),
                                LinearProgressIndicator(
                                    value: t.progress, minHeight: 4),
                              ],
                            ),
                          ),
                        );
                      },
                    ),
                  ),
                  const SizedBox(height: 12),
                  Row(
                    mainAxisAlignment: MainAxisAlignment.end,
                    children: [
                      TextButton(
                          onPressed: () => Navigator.pop(ctx),
                          child: const Text('取消')),
                      const SizedBox(width: 8),
                      LiquidButton(
                        text: '加入队列',
                        onTap: () => Navigator.pop(ctx, selected.toList()),
                      ),
                    ],
                  ),
                ],
              ),
            ),
          ),
        ),
      ),
    );
    if (result == null || result.isEmpty) return;
    await _run(() async {
      final res = QwBridge.instance.queueUpdate(q.id, {'addItems': result});
      if (res['success'] != true) _toast('加入队列失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _moveItem(QueueInfo q, int taskId, int diff) async {
    await _run(() async {
      final res = QwBridge.instance.queueUpdate(q.id, {
        'move': {
          'ids': [taskId],
          'diff': diff
        },
      });
      if (res['success'] != true) _toast('调整顺序失败：${res['error'] ?? '未知错误'}');
    });
  }

  Future<void> _removeItem(QueueInfo q, int taskId) async {
    await _run(() async {
      final res = QwBridge.instance.queueUpdate(q.id, {
        'removeItems': [taskId]
      });
      if (res['success'] != true) _toast('移出队列失败：${res['error'] ?? '未知错误'}');
    });
  }

  String _scheduleSummary(QueueInfo q) {
    if (!q.enabledStartTime && !q.enabledEndTime) return '未启用定时（可设置每周定时开始/停止）';
    final days = q.daysOfWeek.map((d) {
      final i = _queueDayNames.indexOf(d);
      return i >= 0 ? '周${_queueDayLabels[i]}' : d;
    }).join('、');
    final parts = <String>[];
    if (q.enabledStartTime) parts.add('${_queueTimeText(q.startTime)} 开始');
    if (q.enabledEndTime) parts.add('${_queueTimeText(q.endTime)} 停止');
    return '${days.isEmpty ? '每天' : days} · ${parts.join(' / ')}';
  }

  Widget _sectionTag(String text, Color color) => Container(
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
        decoration: BoxDecoration(
          color: color.withOpacity(0.14),
          borderRadius: BorderRadius.circular(999),
          border: Border.all(color: color.withOpacity(0.35), width: 1),
        ),
        child: Text(text,
            style: TextStyle(
                fontSize: 10.5, fontWeight: FontWeight.w700, color: color)),
      );

  Widget _buildQueue(QueueInfo q) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final subColor = dark ? Colors.white54 : Colors.black45;
    final itemCount = q.queueItems.length;
    return LiquidGlass(
      radius: 20,
      padding: const EdgeInsets.all(16),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Icon(Icons.queue_rounded,
                  size: 19,
                  color: q.isActive ? const Color(0xFF2F7BFF) : subColor),
              const SizedBox(width: 8),
              InkWell(
                borderRadius: BorderRadius.circular(8),
                onTap: () => _renameQueue(q),
                child: Padding(
                  padding:
                      const EdgeInsets.symmetric(horizontal: 2, vertical: 2),
                  child: Text(q.name,
                      style: const TextStyle(
                          fontSize: 15, fontWeight: FontWeight.w700)),
                ),
              ),
              const SizedBox(width: 6),
              if (q.isMain) _sectionTag('主队列', const Color(0xFF8A6BFF)),
              const SizedBox(width: 6),
              _sectionTag(
                q.isActive ? '运行中' : '已停止',
                q.isActive ? const Color(0xFF1FAF62) : const Color(0xFF8B93A7),
              ),
              const SizedBox(width: 8),
              Text('$itemCount 项 · ${q.active.length} 个活动',
                  style: TextStyle(fontSize: 11, color: subColor)),
              const Spacer(),
              if (q.isActive)
                _QueueMiniButton(
                  label: '停止',
                  icon: Icons.stop_rounded,
                  color: const Color(0xFFE05252),
                  onTap: () => _stop(q),
                )
              else
                _QueueMiniButton(
                  label: '启动',
                  icon: Icons.play_arrow_rounded,
                  color: const Color(0xFF1FAF62),
                  onTap: () => _start(q),
                ),
              const SizedBox(width: 6),
              _QueueMiniButton(
                  label: '添加任务',
                  icon: Icons.add_rounded,
                  onTap: () => _addTasks(q)),
              if (!q.isMain) ...[
                const SizedBox(width: 6),
                _QueueMiniButton(
                  label: '删除',
                  icon: Icons.delete_outline_rounded,
                  color: const Color(0xFFE05252),
                  onTap: () => _deleteQueue(q),
                ),
              ],
            ],
          ),
          const SizedBox(height: 8),
          Wrap(
            spacing: 8,
            runSpacing: 6,
            crossAxisAlignment: WrapCrossAlignment.center,
            children: [
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
                decoration: BoxDecoration(
                  color: (dark ? Colors.white : Colors.black).withOpacity(0.05),
                  borderRadius: BorderRadius.circular(10),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Text('并发',
                        style: TextStyle(fontSize: 11.5, color: subColor)),
                    IconButton(
                      visualDensity: VisualDensity.compact,
                      iconSize: 15,
                      padding: EdgeInsets.zero,
                      constraints:
                          const BoxConstraints(minWidth: 26, minHeight: 26),
                      tooltip: '减少并发',
                      onPressed: () => _stepConcurrency(q, -1),
                      icon: const Icon(Icons.remove_rounded),
                    ),
                    InkWell(
                      onTap: () => _editConcurrency(q),
                      child: Padding(
                        padding: const EdgeInsets.symmetric(
                            horizontal: 2, vertical: 3),
                        child: Text(
                          q.unlimited ? '不限' : '${q.maxConcurrent}',
                          style: const TextStyle(
                              fontSize: 12, fontWeight: FontWeight.w700),
                        ),
                      ),
                    ),
                    IconButton(
                      visualDensity: VisualDensity.compact,
                      iconSize: 15,
                      padding: EdgeInsets.zero,
                      constraints:
                          const BoxConstraints(minWidth: 26, minHeight: 26),
                      tooltip: '增加并发',
                      onPressed: () => _stepConcurrency(q, 1),
                      icon: const Icon(Icons.add_rounded),
                    ),
                  ],
                ),
              ),
              _QueueMiniButton(
                label: q.stopQueueOnEmpty ? '空队列自动停止：开' : '空队列自动停止：关',
                icon: Icons.power_settings_new_rounded,
                active: q.stopQueueOnEmpty,
                onTap: () => _toggleStopOnEmpty(q),
              ),
              _QueueMiniButton(
                label: '定时：${_scheduleSummary(q)}',
                icon: Icons.schedule_rounded,
                active: q.enabledStartTime || q.enabledEndTime,
                onTap: () => _editSchedule(q),
              ),
            ],
          ),
          const SizedBox(height: 8),
          if (itemCount == 0)
            Padding(
              padding: const EdgeInsets.symmetric(vertical: 10),
              child: Text('队列为空。点击「添加任务」把下载任务加入队列；启动后按并发上限依次下载，完成后自动移出。',
                  style:
                      TextStyle(fontSize: 11.5, height: 1.5, color: subColor)),
            )
          else
            Column(
              children: [
                for (var i = 0; i < q.queueItems.length; i++) ...[
                  if (i > 0) const SizedBox(height: 4),
                  _buildItem(
                      q, q.queueItems[i], i == 0, i == q.queueItems.length - 1),
                ],
              ],
            ),
        ],
      ),
    );
  }

  Widget _buildItem(QueueInfo q, int taskId, bool first, bool last) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final t = _taskOf(taskId);
    final subColor = dark ? Colors.white54 : Colors.black45;
    final isActive = q.active.contains(taskId);
    final statusCode = t?.statusCode ?? -1;
    final statusColor = isActive
        ? const Color(0xFF2F7BFF)
        : statusCode == 3
            ? const Color(0xFF1FAF62)
            : statusCode == 4
                ? const Color(0xFFE05252)
                : const Color(0xFF8B93A7);
    final name = t?.name ?? '任务 #$taskId（已不存在）';
    final progress = t?.progress ?? 0;
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 6),
      decoration: BoxDecoration(
        color: (dark ? Colors.white : Colors.black).withOpacity(0.035),
        borderRadius: BorderRadius.circular(12),
      ),
      child: Row(
        children: [
          Container(
            width: 6,
            height: 6,
            decoration:
                BoxDecoration(color: statusColor, shape: BoxShape.circle),
          ),
          const SizedBox(width: 8),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  children: [
                    Expanded(
                      child: Text(name,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(
                              fontSize: 12, fontWeight: FontWeight.w600)),
                    ),
                    const SizedBox(width: 8),
                    Text(
                      '${isActive ? '队列运行中' : _queueStatusText(statusCode)} · ${(progress * 100).toStringAsFixed(0)}%',
                      style: TextStyle(fontSize: 10.5, color: subColor),
                    ),
                  ],
                ),
                const SizedBox(height: 4),
                LinearProgressIndicator(value: progress, minHeight: 3),
              ],
            ),
          ),
          const SizedBox(width: 6),
          IconButton(
            visualDensity: VisualDensity.compact,
            iconSize: 16,
            tooltip: '上移',
            onPressed: first ? null : () => _moveItem(q, taskId, -1),
            icon: const Icon(Icons.arrow_upward_rounded),
          ),
          IconButton(
            visualDensity: VisualDensity.compact,
            iconSize: 16,
            tooltip: '下移',
            onPressed: last ? null : () => _moveItem(q, taskId, 1),
            icon: const Icon(Icons.arrow_downward_rounded),
          ),
          IconButton(
            visualDensity: VisualDensity.compact,
            iconSize: 16,
            tooltip: '移出队列',
            onPressed: () => _removeItem(q, taskId),
            icon: const Icon(Icons.close_rounded),
          ),
        ],
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final subColor = dark ? Colors.white54 : Colors.black45;
    return Dialog(
      backgroundColor: Colors.transparent,
      elevation: 0,
      insetPadding: const EdgeInsets.symmetric(horizontal: 28, vertical: 20),
      child: SizedBox(
        width: 760,
        height: 590,
        child: LiquidGlass(
          radius: 26,
          padding: const EdgeInsets.all(22),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  const Icon(Icons.queue_rounded,
                      size: 22, color: Color(0xFF2F7BFF)),
                  const SizedBox(width: 10),
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        const Text('下载队列',
                            style: TextStyle(
                                fontSize: 18, fontWeight: FontWeight.w700)),
                        const SizedBox(height: 2),
                        Text('AB 队列模型：并发上限 · 定时开始/停止 · 空队列自动停止 · 顺序调整',
                            style: TextStyle(fontSize: 11.5, color: subColor)),
                      ],
                    ),
                  ),
                  _QueueMiniButton(
                      label: '新建队列',
                      icon: Icons.add_rounded,
                      onTap: _createQueue),
                  const SizedBox(width: 6),
                  IconButton(
                    tooltip: '关闭',
                    onPressed: () => Navigator.of(context).pop(),
                    icon: const Icon(Icons.close_rounded, size: 20),
                  ),
                ],
              ),
              const SizedBox(height: 12),
              Expanded(
                child: _queues.isEmpty
                    ? Center(
                        child: Text('尚未加载到队列。默认应有一个主队列 Main。',
                            style: TextStyle(fontSize: 12, color: subColor)),
                      )
                    : ListView.separated(
                        itemCount: _queues.length,
                        separatorBuilder: (_, __) => const SizedBox(height: 10),
                        itemBuilder: (c, i) => _buildQueue(_queues[i]),
                      ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

class _QueueMiniButton extends StatelessWidget {
  final String label;
  final IconData icon;
  final VoidCallback? onTap;
  final bool active;
  final Color? color;
  const _QueueMiniButton({
    required this.label,
    required this.icon,
    required this.onTap,
    this.active = false,
    this.color,
  });

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final c = color ??
        (active
            ? const Color(0xFF2F7BFF)
            : (dark ? Colors.white70 : Colors.black54));
    return InkWell(
      borderRadius: BorderRadius.circular(10),
      onTap: onTap,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
        decoration: BoxDecoration(
          color: c.withOpacity(active || color != null ? 0.12 : 0.06),
          borderRadius: BorderRadius.circular(10),
          border: Border.all(
              color: c.withOpacity(active || color != null ? 0.35 : 0.14),
              width: 1),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(icon, size: 14, color: c),
            const SizedBox(width: 5),
            Text(label,
                style: TextStyle(
                    fontSize: 11.5, fontWeight: FontWeight.w600, color: c)),
          ],
        ),
      ),
    );
  }
}

class CompletedPage extends StatefulWidget {
  const CompletedPage({super.key});
  @override
  State<CompletedPage> createState() => _CompletedPageState();
}

class _CompletedPageState extends State<CompletedPage> {
  List<TaskItem> _done = [];
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    _load();
    _timer = Timer.periodic(const Duration(seconds: 1), (_) => _load());
  }

  void _load() {
    if (!mounted) return;
    setState(() =>
        _done = QwBridge.instance.list().where((t) => t.doneAll).toList());
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.fromLTRB(24, 20, 24, 0),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          PageTitle(title: '已完成', subtitle: '文件都在本地，点文件夹图标直接定位'),
          const SizedBox(height: 16),
          Expanded(
            child: _done.isEmpty
                ? const EmptyHint(
                    icon: Icons.check_circle_outline_rounded,
                    title: '这里还很干净',
                    body: '下载完成的任务会自动归档到这里。')
                : ListView.separated(
                    padding: const EdgeInsets.only(bottom: 120),
                    itemCount: _done.length,
                    separatorBuilder: (_, __) => const SizedBox(height: 9),
                    itemBuilder: (c, i) {
                      final t = _done[i];
                      return Entrance(
                        index: i,
                        child: TaskCard(
                          name: t.name,
                          url: t.url,
                          progress: 1,
                          done: true,
                          speed: '',
                          eta: '',
                          sizeText: Ui.formatBytes(t.total),
                          conns: t.conns,
                          kind: t.kind,
                          onPause: () {},
                          onResume: () {},
                          onOpenFolder: () async {
                            if (Platform.isWindows) {
                              await Process.run('explorer.exe',
                                  ['/select,', '${t.dir}\\${t.name}']);
                            }
                          },
                          onRemove: () {
                            QwBridge.instance.remove(t.id);
                            _load();
                          },
                        ),
                      );
                    },
                  ),
          ),
        ],
      ),
    );
  }
}

class _ChecksumDialog extends StatefulWidget {
  final int taskId;
  final String name;
  final VoidCallback onChanged;
  const _ChecksumDialog(
      {required this.taskId, required this.name, required this.onChanged});

  @override
  State<_ChecksumDialog> createState() => _ChecksumDialogState();
}

class _ChecksumDialogState extends State<_ChecksumDialog> {
  static const _common = ['md5', 'sha1', 'sha256', 'sha512'];
  static const _more = [
    'sha224',
    'sha384',
    'sha3_224',
    'sha3_256',
    'sha3_384',
    'sha3_512',
    'shake_128',
    'shake_256',
    'blake2b',
    'blake2s',
  ];
  Map<String, dynamic> _status = {
    'success': true,
    'running': false,
    'progress': null,
    'error': null,
    'checksums': {}
  };
  String _message = '';
  bool _wasRunning = false;
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    _refresh();
    _timer =
        Timer.periodic(const Duration(milliseconds: 350), (_) => _refresh());
  }

  void _refresh() {
    final r = QwBridge.instance.checksumStatus(widget.taskId);
    if (!mounted || r['success'] != true) return;
    final nowRunning = r['running'] == true;
    setState(() {
      _status = r;
      if (!nowRunning) _message = '';
    });
    if (_wasRunning && !nowRunning) widget.onChanged();
    _wasRunning = nowRunning;
  }

  void _start(String algorithm) {
    final r = QwBridge.instance.checksumStart(widget.taskId, algorithm);
    if (!mounted) return;
    if (r['success'] == true) {
      setState(() {
        _message = '';
        _status['running'] = true;
        _status['progress'] = 0;
        _status['error'] = null;
      });
      _wasRunning = true;
    } else {
      setState(() => _message = r['message']?.toString() ?? '启动校验失败');
    }
  }

  void _cancel() {
    QwBridge.instance.checksumCancel(widget.taskId);
    _refresh();
  }

  @override
  void dispose() {
    _timer?.cancel();
    if (_status['running'] == true) {
      QwBridge.instance.checksumCancel(widget.taskId);
    }
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final running = _status['running'] == true;
    final progress = (_status['progress'] as num?)?.toInt();
    final error = _status['error']?.toString() ?? '';
    final checksums = _status['checksums'] is Map
        ? Map<String, dynamic>.from(_status['checksums'] as Map)
        : <String, dynamic>{};
    final entries = checksums.entries.toList()
      ..sort((a, b) => a.key.compareTo(b.key));
    final dark = Theme.of(context).brightness == Brightness.dark;
    return AlertDialog(
      title: const Text('计算校验值'),
      content: SizedBox(
        width: 470,
        child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(widget.name,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                      fontSize: 13, fontWeight: FontWeight.w700)),
              const SizedBox(height: 10),
              Wrap(spacing: 8, runSpacing: 6, children: [
                for (final algorithm in _common)
                  OutlinedButton(
                    onPressed: running ? null : () => _start(algorithm),
                    child: Text(algorithm.toUpperCase()),
                  ),
                PopupMenuButton<String>(
                  tooltip: '更多校验算法',
                  enabled: !running,
                  onSelected: _start,
                  itemBuilder: (context) => [
                    for (final algorithm in _more)
                      PopupMenuItem(
                          value: algorithm,
                          child: Text(algorithm.toUpperCase())),
                  ],
                  child: const Padding(
                    padding: EdgeInsets.symmetric(horizontal: 8, vertical: 8),
                    child: Row(mainAxisSize: MainAxisSize.min, children: [
                      Text('更多算法', style: TextStyle(fontSize: 12)),
                      Icon(Icons.arrow_drop_down, size: 18),
                    ]),
                  ),
                ),
                if (running)
                  TextButton(onPressed: _cancel, child: const Text('取消计算')),
              ]),
              if (running) ...[
                const SizedBox(height: 12),
                LinearProgressIndicator(value: (progress ?? 0) / 100),
                const SizedBox(height: 6),
                Text('正在计算… ${progress ?? 0}%',
                    style: const TextStyle(fontSize: 11.5)),
              ],
              if (error.isNotEmpty) ...[
                const SizedBox(height: 10),
                Text(error,
                    style: const TextStyle(
                        fontSize: 11.5, color: Color(0xFFE5484D))),
              ],
              if (_message.isNotEmpty) ...[
                const SizedBox(height: 10),
                Text(_message,
                    style: const TextStyle(
                        fontSize: 11.5, color: Color(0xFFE5484D))),
              ],
              if (entries.isNotEmpty) ...[
                const SizedBox(height: 12),
                Text('已保存校验值',
                    style: TextStyle(
                        fontSize: 11.5,
                        color: dark ? Colors.white60 : Colors.black54)),
                const SizedBox(height: 4),
                for (final entry in entries)
                  Padding(
                    padding: const EdgeInsets.only(top: 6),
                    child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text(entry.key.toUpperCase(),
                              style: const TextStyle(
                                  fontSize: 11, fontWeight: FontWeight.w700)),
                          SelectableText(entry.value.toString(),
                              style: const TextStyle(
                                  fontSize: 10.5, fontFamily: 'monospace')),
                        ]),
                  ),
              ],
            ]),
      ),
      actions: [
        TextButton(
            onPressed: () => Navigator.pop(context), child: const Text('关闭'))
      ],
    );
  }
}

class SettingsPage extends StatefulWidget {
  const SettingsPage({super.key});
  @override
  State<SettingsPage> createState() => _SettingsPageState();
}

class _SettingsPageState extends State<SettingsPage> {
  final TextEditingController _pwdCtrl = TextEditingController();
  bool _pwdOn = false;

  @override
  void initState() {
    super.initState();
    final st = QwBridge.instance.passwordState();
    if (st['success'] == true && st['data'] is Map) {
      final d = st['data'] as Map;
      _pwdOn = d['enabled'] == true || d['has_password'] == true;
    }
    if (Ui.downloadDir.value.isEmpty) {
      getDownloadsDirectory().then((d) {
        if (d != null) setState(() => Ui.downloadDir.value = d.path);
      });
    }
  }

  Future<void> _pickDir() async {
    final d = await getDownloadsDirectory();
    if (d != null) {
      setState(() => Ui.downloadDir.value = d.path);
      Ui.save();
    }
  }

  Future<void> _setAutostart(bool v) async {
    final ok = QwBridge.instance.autostartSet(v);
    if (!mounted) return;
    if (!ok) {
      ScaffoldMessenger.of(context).showSnackBar(
        const SnackBar(content: Text('开机自启动写入失败，请检查注册表权限')),
      );
      return;
    }
    Ui.autostart.value = QwBridge.instance.autostartGet();
    await Ui.save();
    if (mounted) setState(() {});
  }

  void _setAutoUpdate(bool v) {
    Ui.autoUpdate.value = v;
    QwBridge.instance.autoupdateSet(v);
    setState(() {});
  }

  String _updateMsg = '';
  Map<String, dynamic>? _updateData;
  bool _checking = false;

  Future<void> _manualCheck() async {
    setState(() {
      _checking = true;
      _updateMsg = '检查中…';
    });
    final cur = QwBridge.instance.version();
    final r = await UpdateUtil.check(cur);
    if (!mounted) return;
    if (r['success'] != true || r['data'] is! Map) {
      setState(() {
        _checking = false;
        _updateMsg = r['message']?.toString() ?? '检查失败';
      });
      return;
    }
    final d = Map<String, dynamic>.from(r['data'] as Map);
    final has = await UpdateUtil.shouldUpdate(d, cur);
    if (!mounted) return;
    setState(() {
      _checking = false;
      _updateData = has ? d : null;
      _updateMsg = has
          ? '有新版本 ${d['latest'] ?? ''}，可下载安装'
          : '已是最新版本 ${d['latest'] ?? cur}';
    });
  }

  Future<void> _installUpdate() async {
    final d = _updateData;
    if (d == null) return;
    final url = d['download_url']?.toString() ?? '';
    if (url.isEmpty) return;
    setState(() => _updateMsg = '正在下载新版本…');
    final dst = '${Directory.systemTemp.path}${Platform.pathSeparator}'
        'QWDownloadManager-update-${DateTime.now().millisecondsSinceEpoch}.exe';
    final dl = await UpdateUtil.download(url, dst);
    if (dl['success'] != true || !File(dst).existsSync()) {
      if (mounted) setState(() => _updateMsg = '下载失败：${dl['message'] ?? ''}');
      return;
    }
    final dir = File(Platform.resolvedExecutable).parent.path;
    final stamp = d['download_updated_at']?.toString().isNotEmpty == true
        ? d['download_updated_at'].toString()
        : (d['published_at']?.toString() ?? '');
    await Process.start(
        dst, ['--setup', '--silent', '--dir=$dir', '--asset-time=$stamp'],
        mode: ProcessStartMode.detached);
    await Future<void>.delayed(const Duration(seconds: 2));
    exit(0);
  }

  @override
  void dispose() {
    _pwdCtrl.dispose();
    super.dispose();
  }

  Future<String?> _askPwd(String title, String hint) async {
    _pwdCtrl.clear();
    return showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(title),
        content: TextField(
          controller: _pwdCtrl,
          obscureText: true,
          autofocus: true,
          decoration: InputDecoration(hintText: hint, isDense: true),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
              onPressed: () => Navigator.pop(ctx, _pwdCtrl.text),
              child: const Text('确定')),
        ],
      ),
    );
  }

  Future<void> _enablePwd() async {
    final p = await _askPwd('设置卸载密码', '至少 8 位');
    if (p == null || !mounted) return;
    final r = QwBridge.instance.passwordSet(p);
    if (r['success'] == true) {
      setState(() => _pwdOn = true);
    } else {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['message']?.toString() ?? '设置失败')));
    }
  }

  Future<void> _changePwd() async {
    final old = await _askPwd('验证旧密码', '输入当前密码');
    if (old == null || !mounted) return;
    final v = QwBridge.instance.passwordVerify(old);
    if (v['success'] != true) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(v['message']?.toString() ?? '密码错误')));
      }
      return;
    }
    final np = await _askPwd('设置新密码', '至少 8 位');
    if (np == null || !mounted) return;
    final r = QwBridge.instance.passwordSet(np);
    if (mounted) {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['message']?.toString() ?? '修改失败')));
    }
  }

  Future<void> _disablePwd() async {
    final p = await _askPwd('验证密码后关闭', '输入当前密码');
    if (p == null || !mounted) return;
    final v = QwBridge.instance.passwordVerify(p);
    if (v['success'] != true) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(v['message']?.toString() ?? '密码错误')));
      }
      return;
    }
    final r = QwBridge.instance.passwordClear();
    if (r['success'] == true) {
      setState(() => _pwdOn = false);
    } else if (mounted) {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['message']?.toString() ?? '关闭失败')));
    }
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return ListView(
      padding: const EdgeInsets.fromLTRB(24, 20, 24, 130),
      children: [
        const PageTitle(title: '设置', subtitle: '外观、性能与下载策略'),
        const SizedBox(height: 18),
        _Section(
          title: '外观',
          children: [
            _RowLabel(
                '窗口材质', '管家 1.1 同款五档：智能混搭 / Win11 云母 / Win7 Aero / 液态玻璃 / 纯色'),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                for (final m in const [
                  ['auto', '智能混搭'],
                  ['mica', 'Windows 11 云母'],
                  ['aero', 'Windows 7 Aero'],
                  ['glass', '液态玻璃'],
                  ['solid', '纯色'],
                ])
                  ValueListenableBuilder<String>(
                    valueListenable: Ui.material,
                    builder: (c, v, _) => _Chip(
                      text: m[1],
                      selected: v == m[0],
                      onTap: () {
                        Ui.material.value = m[0];
                        applyMaterial(m[0],
                            dark: Theme.of(context).brightness ==
                                Brightness.dark);
                        Ui.save();
                        setState(() {});
                      },
                    ),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            Text(
                '默认智能混搭：按钮和选项是液态玻璃，窗口背景是 Win11 云母。想整窗云母、Win7 Aero 通透感或最省性能的纯色，再手动切。',
                style: TextStyle(
                    fontSize: 10,
                    height: 1.5,
                    color: dark ? Colors.white38 : Colors.black38)),
            const SizedBox(height: 14),
            ValueListenableBuilder<ThemeMode>(
              valueListenable: Ui.themeMode,
              builder: (c, v, _) => Row(
                children: [
                  for (final t in const [
                    [ThemeMode.system, '跟随系统'],
                    [ThemeMode.light, '浅色'],
                    [ThemeMode.dark, '深色']
                  ])
                    Expanded(
                      child: Padding(
                        padding: const EdgeInsets.only(right: 8),
                        child: _Chip(
                          text: t[1] as String,
                          selected: v == t[0],
                          onTap: () {
                            Ui.themeMode.value = t[0] as ThemeMode;
                            applyMaterial(Ui.material.value,
                                dark: (t[0] as ThemeMode) == ThemeMode.dark ||
                                    ((t[0] as ThemeMode) == ThemeMode.system &&
                                        Theme.of(context).brightness ==
                                            Brightness.dark));
                            Ui.save();
                            setState(() {});
                          },
                        ),
                      ),
                    ),
                ],
              ),
            ),
          ],
        ),
        const SizedBox(height: 12),
        _Section(
          title: '动画效果',
          children: [
            _RowLabel('动画效果', '想关哪个就关哪个；关闭后对应绘制层不再挂载，省 GPU'),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                for (final a in Ui.anims)
                  ValueListenableBuilder<bool>(
                    valueListenable: Ui.on(a.key),
                    builder: (c, v, _) => _SwitchChip(
                      text: a.zh,
                      on: v,
                      onTap: () async {
                        Ui.on(a.key).value = !v;
                        await Ui.save();
                        setState(() {});
                      },
                    ),
                  ),
              ],
            ),
          ],
        ),
        const SizedBox(height: 12),
        _Section(
          title: '下载引擎',
          children: [
            _RowLabel(
                '引擎顺序', 'A 默认且永远第一；C Ghost、D Gopeed、E AB、G XDM、L Risuko 已为 1:1 移植执行层，B、F、H–K、M 仍走统一 HTTP 近似核心'),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                for (final e in Ui.engines)
                  SizedBox(
                    width: 214,
                    child: ValueListenableBuilder<String>(
                      valueListenable: Ui.engine,
                      builder: (c, v, _) => _EngineChip(
                        engine: e,
                        selected: v == e.id,
                        onTap: e.available
                            ? () {
                                Ui.engine.value = e.id;
                                Ui.save();
                                setState(() {});
                              }
                            : null,
                      ),
                    ),
                  ),
              ],
            ),
            const SizedBox(height: 10),
            Text('绿色表示 1:1 完成；黄色表示已接近似核心、可下载；灰色表示尚未接入。默认引擎始终是 A，不会因为排序被挤到后面。',
                style: TextStyle(
                    fontSize: 10,
                    height: 1.5,
                    color: dark ? Colors.white38 : Colors.black38)),
          ],
        ),
        const SizedBox(height: 12),
        _Section(
          title: '下载',
          children: [
            _SliderRow(
              label: '默认连接数',
              value: '${Ui.conns.value}',
              min: 1,
              max: 1024,
              divisions: 127,
              current: Ui.conns.value.toDouble(),
              onChanged: (v) {
                Ui.conns.value = v.round();
                Ui.save();
                setState(() {});
              },
            ),
            const SizedBox(height: 12),
            _SliderRow(
              label: '全局同时下载数',
              value: Ui.maxConcurrentDownloads.value <= 0
                  ? '不限'
                  : '${Ui.maxConcurrentDownloads.value}',
              min: 0,
              max: 32,
              divisions: 32,
              current: Ui.maxConcurrentDownloads.value.clamp(0, 32).toDouble(),
              onChanged: (v) {
                Ui.maxConcurrentDownloads.value = v.round();
                QwBridge.instance
                    .setMaxConcurrentDownloads(Ui.maxConcurrentDownloads.value);
                Ui.save();
                setState(() {});
              },
            ),
            Text('对应 AB 手动下载队列上限（默认 3）；队列任务仍按各自队列并发数调度，0 为不限。',
                style: TextStyle(
                    fontSize: 10,
                    height: 1.5,
                    color: dark ? Colors.white38 : Colors.black38)),
            const SizedBox(height: 12),
            _SliderRow(
              label: '全局限速',
              value: Ui.speedLimit.value == 0
                  ? '不限速'
                  : '${Ui.speedLimit.value} KB/s',
              min: 0,
              max: 102400,
              divisions: 20,
              current: Ui.speedLimit.value.toDouble(),
              onChanged: (v) {
                Ui.speedLimit.value = v.round();
                QwBridge.instance.setLimit(Ui.speedLimit.value);
                Ui.save();
                setState(() {});
              },
            ),
            const SizedBox(height: 12),
            _RowLabel(
                '保存目录',
                Ui.downloadDir.value.isEmpty
                    ? '默认：系统下载文件夹'
                    : Ui.downloadDir.value),
            Row(children: [
              Expanded(
                  child: Text(Ui.downloadDir.value,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                          fontSize: 11,
                          color: dark ? Colors.white38 : Colors.black38))),
              TextButton(onPressed: _pickDir, child: const Text('选择')),
            ]),
            const SizedBox(height: 6),
            ValueListenableBuilder<bool>(
              valueListenable: Ui.clipboardWatch,
              builder: (c, v, _) => _SwitchRow(
                title: '监听剪贴板',
                subtitle: '复制下载链接后自动提示',
                value: v,
                onChanged: (x) {
                  Ui.clipboardWatch.value = x;
                  Ui.save();
                },
              ),
            ),
            const SizedBox(height: 6),
            ValueListenableBuilder<bool>(
              valueListenable: Ui.autostart,
              builder: (c, v, _) => _SwitchRow(
                title: '开机自启动',
                subtitle: '登录 Windows 后自动启动；写在当前用户 HKCU，不需要管理员',
                value: v,
                onChanged: _setAutostart,
              ),
            ),
            const SizedBox(height: 6),
            ValueListenableBuilder<bool>(
              valueListenable: Ui.autoUpdate,
              builder: (c, v, _) => _SwitchRow(
                title: '自动检查更新',
                subtitle: '启动时检查 GitHub Release；版本号相同但重新发布也会升级',
                value: v,
                onChanged: _setAutoUpdate,
              ),
            ),
            const SizedBox(height: 8),
            _RowLabel('软件更新',
                '当前 ${QwBridge.instance.version()} · GitHub QW351784/QWDownloadManager'),
            Row(children: [
              Expanded(
                  child: Text(_updateMsg.isEmpty ? '需要时手动检查一次' : _updateMsg,
                      style: TextStyle(
                          fontSize: 11,
                          color: dark ? Colors.white54 : Colors.black45))),
              if (_updateData != null)
                TextButton(
                    onPressed: _installUpdate, child: const Text('下载并安装')),
              TextButton(
                onPressed: _checking ? null : _manualCheck,
                child: Text(_checking ? '检查中' : '检查更新'),
              ),
            ]),
          ],
        ),
        const SizedBox(height: 12),
        const _FFmpegSection(),
        const SizedBox(height: 12),
        const _MotrixSection(),
        const SizedBox(height: 12),
        const _M3u8Section(),
        const SizedBox(height: 12),
        const _GeneralDownloadSection(),
        const SizedBox(height: 12),
        const _CategorySection(),
        const SizedBox(height: 12),
        const _BiliSection(),
        const SizedBox(height: 12),
        const _YtDlpSection(),
        const SizedBox(height: 12),
        const _BitTorrentSection(),
        const SizedBox(height: 12),
        const _Ed2kSection(),
        const SizedBox(height: 12),
        const _IdmSection(),
        const SizedBox(height: 12),
        const _HeadersPresetsSection(),
        const SizedBox(height: 12),
        const _IdentityPresetsSection(),
        const SizedBox(height: 12),
        const _ParserChainSection(),
        const SizedBox(height: 12),
        _Section(
          title: '安全',
          children: [
            _SwitchRow(
              title: '密码保护',
              subtitle: '开启后打开软件、卸载、关闭保护都需要验证密码；连续错误 5 次锁定 60 秒',
              value: _pwdOn,
              onChanged: (v) => v ? _enablePwd() : _disablePwd(),
            ),
            if (_pwdOn) ...[
              const SizedBox(height: 8),
              Row(children: [
                Expanded(
                    child: Text('已启用。修改密码前会先验证旧密码。',
                        style: TextStyle(
                            fontSize: 11.5,
                            color: dark ? Colors.white54 : Colors.black45))),
                TextButton(onPressed: _changePwd, child: const Text('修改密码')),
              ]),
            ],
          ],
        ),
        const SizedBox(height: 12),
        _Section(
          title: '关于引擎',
          children: [
            Text(
                'Rust 核心  ${QwBridge.instance.version()}  ·  1024 线程上限  ·  HTTP/HTTPS + yt-dlp',
                style: TextStyle(
                    fontSize: 11.5,
                    height: 1.6,
                    color: dark ? Colors.white54 : Colors.black45)),
            const SizedBox(height: 6),
            Text('动态分段：初始按连接数均分；某线程提前完成后，从剩余最多的段“窃取”一半，避免长尾。',
                style: TextStyle(
                    fontSize: 11.5,
                    height: 1.6,
                    color: dark ? Colors.white54 : Colors.black45)),
          ],
        ),
      ],
    );
  }
}

class _IdmSection extends StatefulWidget {
  const _IdmSection();
  @override
  State<_IdmSection> createState() => _IdmSectionState();
}

class _IdmSectionState extends State<_IdmSection> {
  Map<String, dynamic> _cfg = {};
  bool _loaded = false;
  bool _available = true;

  @override
  void initState() {
    super.initState();
    final r = QwBridge.instance.idmConfigGet();
    if (r['success'] == true && r['config'] is Map) {
      _cfg = Map<String, dynamic>.from(r['config'] as Map);
    } else {
      _available = false;
    }
    _loaded = true;
  }

  void _save(Map<String, dynamic> next) {
    final r = QwBridge.instance.idmConfigSet(next);
    if (!mounted) return;
    if (r['success'] == true && r['config'] is Map) {
      setState(() => _cfg = Map<String, dynamic>.from(r['config'] as Map));
    } else {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['message']?.toString() ?? '保存 IDM 兼容层配置失败')));
    }
  }

  void _toggle(String key, bool value) {
    final next = Map<String, dynamic>.from(_cfg);
    next[key] = value;
    _save(next);
  }

  Future<void> _editField(String title, String key,
      {bool numeric = false, int maxLines = 1}) async {
    final ctrl = TextEditingController(text: _cfg[key]?.toString() ?? '');
    final value = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(title),
        content: SizedBox(
          width: 460,
          child: TextField(
            controller: ctrl,
            maxLines: maxLines,
            keyboardType: numeric ? TextInputType.number : TextInputType.text,
            decoration: const InputDecoration(isDense: true),
          ),
        ),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
              onPressed: () => Navigator.pop(ctx, ctrl.text.trim()),
              child: const Text('保存')),
        ],
      ),
    );
    if (value == null) return;
    final next = Map<String, dynamic>.from(_cfg);
    if (numeric) {
      final parsed = int.tryParse(value);
      if (parsed == null) {
        if (mounted) {
          ScaffoldMessenger.of(context)
              .showSnackBar(const SnackBar(content: Text('请输入整数')));
        }
        return;
      }
      next[key] = parsed;
    } else {
      next[key] = value;
    }
    _save(next);
  }

  Future<void> _showTextDialog(String title, String text) async {
    await showDialog<void>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(title),
        content: SizedBox(
          width: 560,
          child: SingleChildScrollView(
            child: SelectableText(text, style: const TextStyle(fontSize: 11.5, height: 1.5)),
          ),
        ),
        actions: [
          TextButton(
            onPressed: () async {
              await Clipboard.setData(ClipboardData(text: text));
              if (ctx.mounted) Navigator.pop(ctx);
              if (mounted) {
                ScaffoldMessenger.of(context)
                    .showSnackBar(const SnackBar(content: Text('已复制到剪贴板')));
              }
            },
            child: const Text('复制'),
          ),
          FilledButton(onPressed: () => Navigator.pop(ctx), child: const Text('关闭')),
        ],
      ),
    );
  }

  Future<void> _exportAllEf2() async {
    final r = QwBridge.instance.idmEf2Export();
    if (!mounted) return;
    if (r['ok'] != true) {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['error']?.toString() ?? '导出 .ef2 失败')));
      return;
    }
    final count = r['count'] ?? 0;
    await _showTextDialog('导出 .ef2（$count 条任务）', r['text']?.toString() ?? '');
  }

  Future<void> _importEf2Dialog() async {
    final ctrl = TextEditingController();
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('导入 .ef2 文本'),
        content: SizedBox(
          width: 520,
          child: TextField(
            controller: ctrl,
            maxLines: 10,
            decoration: const InputDecoration(
              isDense: true,
              hintText: 'URL: https://example.com/a.zip\nfilename: a.zip\n---',
            ),
          ),
        ),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('取消')),
          FilledButton(
              onPressed: () => Navigator.pop(ctx, true), child: const Text('导入并下载')),
        ],
      ),
    );
    if (confirmed != true || !mounted) return;
    final r = QwBridge.instance.idmEf2Import(ctrl.text, autoStart: true);
    if (!mounted) return;
    if (r['ok'] == true) {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text('已从 .ef2 导入 ${r['count'] ?? 0} 个任务')));
    } else {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['error']?.toString() ?? '导入 .ef2 失败')));
    }
  }

  Future<void> _cliDialog() async {
    final ctrl = TextEditingController(
        text: 'IDMan.exe /d "https://example.com/file.zip" /p "" /f "" /a');
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('IDM 命令行（测试/执行）'),
        content: SizedBox(
          width: 560,
          child: TextField(
            controller: ctrl,
            maxLines: 3,
            decoration: const InputDecoration(
              isDense: true,
              hintText: '/d URL /p 目录 /f 文件名 /q /a /n /referrer /cookie /user /pass /ua /header',
            ),
          ),
        ),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('取消')),
          FilledButton(
              onPressed: () => Navigator.pop(ctx, true), child: const Text('执行')),
        ],
      ),
    );
    if (confirmed != true || !mounted) return;
    final r = QwBridge.instance.idmCli(ctrl.text);
    if (!mounted) return;
    if (r['ok'] == true) {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text('命令行任务已创建 #${r['id'] ?? ''}')));
    } else {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['error']?.toString() ?? '命令行解析失败')));
    }
  }

  Future<void> _pageGrabDialog() async {
    final ctrl = TextEditingController();
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('抓取页面链接 / 媒体（站点抓取器）'),
        content: SizedBox(
          width: 520,
          child: TextField(
            controller: ctrl,
            decoration: const InputDecoration(
                isDense: true, hintText: 'https://example.com/page.html'),
          ),
        ),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('取消')),
          FilledButton(
              onPressed: () => Navigator.pop(ctx, true), child: const Text('抓取')),
        ],
      ),
    );
    if (confirmed != true || !mounted) return;
    final r = QwBridge.instance.idmPageLinks(ctrl.text.trim());
    if (!mounted) return;
    if (r['ok'] != true) {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['error']?.toString() ?? '抓取失败')));
      return;
    }
    final links = (r['links'] as List?) ?? const [];
    await _showTextDialog(
        '页面链接（${links.length}）',
        links
            .whereType<Map>()
            .map((e) => '${(e['mediaType'] ?? '').toString().padRight(8)} ${e['url'] ?? ''}')
            .join('\n'));
  }

  Future<void> _clipboardImport() async {
    final data = await Clipboard.getData('text/plain');
    final text = data?.text?.trim() ?? '';
    if (text.isEmpty) {
      if (mounted) {
        ScaffoldMessenger.of(context)
            .showSnackBar(const SnackBar(content: Text('剪贴板是空的')));
      }
      return;
    }
    final r = QwBridge.instance.idmClipboardScan(text, addTasks: true);
    if (!mounted) return;
    if (r['success'] == true) {
      final added = (r['taskIds'] as List?)?.length ??
          (r['added'] as List?)?.length ??
          0;
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text('剪贴板捕获 ${(r['links'] as List?)?.length ?? 0} 个链接，已添加 $added 个任务')));
    } else {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['error']?.toString() ?? '剪贴板扫描失败')));
    }
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_available) {
      return const _Section(
        title: 'IDM 兼容层（M）',
        children: [Text('IDM 兼容层配置不可用', style: TextStyle(fontSize: 11.5))],
      );
    }
    if (!_loaded) {
      return const _Section(
        title: 'IDM 兼容层（M）',
        children: [Text('正在读取 IDM 兼容层配置...', style: TextStyle(fontSize: 11.5))],
      );
    }
    bool flag(String key) => _cfg[key] != false;
    final categories = ((_cfg['categories'] as List?) ?? const [])
        .whereType<Map>()
        .toList();
    final categoryText = categories.isEmpty
        ? '未配置分类'
        : categories
            .map((cat) =>
                '${cat['name'] ?? cat['id']}(${((cat['extensions'] as List?) ?? const []).length})')
            .join(' · ');
    return _Section(
      title: 'IDM 兼容层（M）',
      children: [
        Text(
          '对应 M 入口：.ef2 导出/导入、IDM 命令行、浏览器原生消息接管、站点抓取器、剪贴板批量链接捕获、分类目录、队列映射与 Rust 多连接断点续传执行层。',
          style: TextStyle(fontSize: 10.5, height: 1.5, color: dark ? Colors.white38 : Colors.black38),
        ),
        const SizedBox(height: 8),
        _SwitchRow(
          title: '启用 IDM 兼容层',
          subtitle: '总开关；关闭后浏览器/剪贴板/命令行不再自动接入',
          value: flag('enabled'),
          onChanged: (v) => _toggle('enabled', v),
        ),
        _SwitchRow(
          title: '浏览器接管',
          subtitle: '原生消息 Ping/Config/下载/批量/媒体抓取；Chrome/Edge/Firefox 扩展可用',
          value: flag('browserIntegration'),
          onChanged: (v) => _toggle('browserIntegration', v),
        ),
        _SwitchRow(
          title: '站点抓取器',
          subtitle: '下载本页全部链接 / 页面媒体提取',
          value: flag('browserSiteGrabber'),
          onChanged: (v) => _toggle('browserSiteGrabber', v),
        ),
        _SwitchRow(
          title: '过滤网页（HTML）',
          subtitle: '浏览器接管与抓取结果中隐藏 .html/.htm 等页面链接',
          value: flag('browserSkipHtml'),
          onChanged: (v) => _toggle('browserSkipHtml', v),
        ),
        _SwitchRow(
          title: '剪贴板监听',
          subtitle: '捕获 http/https/ftp/magnet/thunder/flashget/qqdl 及 [1-10] 批量地址',
          value: flag('clipboardMonitor'),
          onChanged: (v) => _toggle('clipboardMonitor', v),
        ),
        _SwitchRow(
          title: '剪贴板自动添加任务',
          subtitle: '监听捕获新链接后直接创建下载任务（否则只提示）',
          value: flag('clipboardAutoAdd'),
          onChanged: (v) => _toggle('clipboardAutoAdd', v),
        ),
        _SwitchRow(
          title: '分类子目录',
          subtitle: 'Video/Compressed/Documents/Music/Programs 自动归类并落盘',
          value: flag('categoriesEnabled') && flag('useCategorySubfolders'),
          onChanged: (v) {
            final next = Map<String, dynamic>.from(_cfg);
            next['categoriesEnabled'] = v;
            next['useCategorySubfolders'] = v;
            _save(next);
          },
        ),
        _SwitchRow(
          title: '断点续传',
          subtitle: '保存 .idm.part + .idm.state.json，暂停/重启后按分段继续',
          value: flag('resumeSupport'),
          onChanged: (v) => _toggle('resumeSupport', v),
        ),
        _SwitchRow(
          title: '同名自动重命名',
          subtitle: '文件已存在或正被未完成任务占用时生成 stem (1).ext',
          value: flag('uniqueFilename'),
          onChanged: (v) => _toggle('uniqueFilename', v),
        ),
        _SwitchRow(
          title: '队列调度',
          subtitle: '按任务队列名映射到队列管理器并按并发上限调度',
          value: flag('queueSchedulerEnabled'),
          onChanged: (v) => _toggle('queueSchedulerEnabled', v),
        ),
        const SizedBox(height: 6),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('默认下载目录', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(
              (_cfg['defaultFolder']?.toString() ?? '').trim().isEmpty
                  ? '跟随全局下载目录'
                  : _cfg['defaultFolder'].toString(),
              style: const TextStyle(fontSize: 10.5)),
          onTap: () => _editField('默认下载目录', 'defaultFolder'),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('最大连接数（1–32）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['maxConnections'] ?? 32}', style: const TextStyle(fontSize: 10.5)),
          onTap: () => _editField('最大连接数', 'maxConnections', numeric: true),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('同时下载数', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['maxSimultaneous'] ?? 2}', style: const TextStyle(fontSize: 10.5)),
          onTap: () => _editField('同时下载数', 'maxSimultaneous', numeric: true),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('重试次数', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['retryCount'] ?? 5}', style: const TextStyle(fontSize: 10.5)),
          onTap: () => _editField('重试次数', 'retryCount', numeric: true),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('浏览器原生宿主名', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(_cfg['nativeHostName']?.toString() ?? '',
              style: const TextStyle(fontSize: 10.5)),
          onTap: () => _editField('原生宿主名', 'nativeHostName'),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('User-Agent', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(_cfg['userAgent']?.toString() ?? '',
              maxLines: 2, overflow: TextOverflow.ellipsis,
              style: const TextStyle(fontSize: 10.5)),
          onTap: () => _editField('User-Agent', 'userAgent', maxLines: 2),
        ),
        const SizedBox(height: 6),
        Text('分类映射：$categoryText',
            style: TextStyle(fontSize: 10.5, color: dark ? Colors.white54 : Colors.black54)),
        const SizedBox(height: 8),
        Wrap(spacing: 8, runSpacing: 8, children: [
          OutlinedButton.icon(
            onPressed: _exportAllEf2,
            icon: const Icon(Icons.file_upload_outlined, size: 16),
            label: const Text('导出全部 .ef2'),
          ),
          OutlinedButton.icon(
            onPressed: _importEf2Dialog,
            icon: const Icon(Icons.file_download_outlined, size: 16),
            label: const Text('导入 .ef2'),
          ),
          OutlinedButton.icon(
            onPressed: _clipboardImport,
            icon: const Icon(Icons.content_paste_go_rounded, size: 16),
            label: const Text('从剪贴板批量导入'),
          ),
          OutlinedButton.icon(
            onPressed: _cliDialog,
            icon: const Icon(Icons.terminal_rounded, size: 16),
            label: const Text('IDM 命令行'),
          ),
          OutlinedButton.icon(
            onPressed: _pageGrabDialog,
            icon: const Icon(Icons.travel_explore_rounded, size: 16),
            label: const Text('抓取页面链接'),
          ),
        ]),
      ],
    );
  }
}

class _FFmpegSection extends StatefulWidget {
  const _FFmpegSection();
  @override
  State<_FFmpegSection> createState() => _FFmpegSectionState();
}

class _FFmpegSectionState extends State<_FFmpegSection> {
  Map<String, dynamic> _runtime = {};
  bool _loaded = false;
  bool _installing = false;
  double _progress = 0;
  String _installMsg = '';
  Timer? _poll;
  final TextEditingController _folder = TextEditingController();
  final TextEditingController _jdFfmpeg = TextEditingController();
  final TextEditingController _jdFfprobe = TextEditingController();
  Map<String, dynamic> _jdSetup = {};

  @override
  void initState() {
    super.initState();
    _load();
  }

  @override
  void dispose() {
    _poll?.cancel();
    _folder.dispose();
    _jdFfmpeg.dispose();
    _jdFfprobe.dispose();
    super.dispose();
  }

  void _load() {
    final cfg = QwBridge.instance.ffmpegConfigGet();
    if (cfg['success'] == true && cfg['config'] is Map) {
      final c = Map<String, dynamic>.from(cfg['config'] as Map);
      _folder.text = c['install_folder']?.toString() ?? '';
    }
    final rs = QwBridge.instance.ffmpegRuntimeStatus();
    if (rs['success'] == true) {
      _runtime = Map<String, dynamic>.from(rs);
    }
    final jd = QwBridge.instance.jdownloaderFfmpegSetupGet();
    if (jd['success'] == true) {
      _jdSetup = Map<String, dynamic>.from(jd);
      _jdFfmpeg.text = jd['binaryPath']?.toString() ?? '';
      _jdFfprobe.text = jd['binaryPathProbe']?.toString() ?? '';
    }
    final st = QwBridge.instance.ffmpegInstallStatus();
    if (st['success'] == true) {
      if (st['installed'] != null) {
        _runtime['installed'] = st['installed'] == true;
        _runtime['path'] = st['path']?.toString() ?? '';
        if (st['version'] != null) {
          _runtime['version'] = st['version']?.toString() ?? '';
        }
      }
      _progress = ((st['progress'] as num?)?.toDouble() ?? 0).clamp(0, 100);
      _installMsg = st['message']?.toString() ?? '';
      if (st['running'] == true) {
        _installing = true;
        _pollInstall();
      }
    }
    _loaded = true;
  }

  void _toast(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(message)));
  }

  void _install() {
    final r = QwBridge.instance.ffmpegInstall();
    if (r['success'] != true) {
      _toast(r['message']?.toString() ?? '无法启动 FFmpeg 安装');
      return;
    }
    setState(() {
      _installing = true;
      _progress = 0;
      _installMsg = '正在获取最新版本...';
    });
    _pollInstall();
  }

  void _pollInstall() {
    _poll?.cancel();
    _poll = Timer.periodic(const Duration(milliseconds: 450), (_) {
      final st = QwBridge.instance.ffmpegInstallStatus();
      if (!mounted || st['success'] != true) return;
      setState(() {
        _progress =
            ((st['progress'] as num?)?.toDouble() ?? _progress).clamp(0, 100);
        _installMsg = st['message']?.toString() ?? _installMsg;
        if (st['installed'] != null) {
          _runtime['installed'] = st['installed'] == true;
          _runtime['path'] = st['path']?.toString() ?? '';
          _runtime['version'] = st['version']?.toString() ?? '';
        }
        if (st['running'] != true) {
          _installing = false;
          _poll?.cancel();
          if (st['finished'] == true && st['ok'] == false) {
            _toast(_installMsg.isEmpty ? 'FFmpeg 安装失败' : _installMsg);
          }
        }
      });
    });
  }

  void _saveFolder() {
    final r = QwBridge.instance
        .ffmpegConfigSet({'install_folder': _folder.text.trim()});
    if (r['success'] != true) {
      _toast(r['message']?.toString() ?? '保存 FFmpeg 安装目录失败');
      return;
    }
    final saved = r['config'] is Map
        ? Map<String, dynamic>.from(r['config'] as Map)
        : <String, dynamic>{};
    setState(() {
      _folder.text = saved['install_folder']?.toString() ?? _folder.text;
      _load();
    });
    _toast('FFmpeg 安装目录已保存');
  }

  void _saveJdFfmpegSetup() {
    final r = QwBridge.instance.jdownloaderFfmpegSetupSet({
      'binaryPath': _jdFfmpeg.text.trim(),
      'binaryPathProbe': _jdFfprobe.text.trim(),
    });
    if (r['success'] != true) {
      _toast(r['message']?.toString() ?? '保存 JDownloader FFmpegSetup 失败');
      return;
    }
    setState(() {
      _jdSetup = Map<String, dynamic>.from(r);
      _jdFfmpeg.text = r['binaryPath']?.toString() ?? '';
      _jdFfprobe.text = r['binaryPathProbe']?.toString() ?? '';
    });
    _toast('JDownloader FFmpegSetup 已保存');
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_loaded) {
      return const _Section(
        title: 'FFmpeg 运行时（Ghost ffmpeg_pack）',
        children: [Text('正在读取 FFmpeg 状态...', style: TextStyle(fontSize: 11.5))],
      );
    }
    final installed = _runtime['installed'] == true;
    final runtimePath = _runtime['path']?.toString() ?? '';
    final version = _runtime['version']?.toString() ?? '';
    final folder = _runtime['install_folder']?.toString() ?? '';
    final subtitle = installed && runtimePath.isNotEmpty
        ? (version.isNotEmpty ? '$version · $runtimePath' : runtimePath)
        : '音视频合并与裁剪需要 ffmpeg / ffprobe 运行时';
    return _Section(
      title: 'FFmpeg 运行时（Ghost ffmpeg_pack）',
      children: [
        Row(
          children: [
            Icon(
                installed ? Icons.check_circle_rounded : Icons.download_rounded,
                size: 18,
                color: installed
                    ? const Color(0xFF33C47A)
                    : const Color(0xFF4B96FF)),
            const SizedBox(width: 8),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(installed ? 'FFmpeg 已就绪' : 'FFmpeg 未安装',
                      style: const TextStyle(
                          fontSize: 12.5, fontWeight: FontWeight.w600)),
                  Text(
                      subtitle,
                      maxLines: 2,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                          fontSize: 10,
                          color: dark ? Colors.white38 : Colors.black38)),
                ],
              ),
            ),
            TextButton(
              onPressed: _installing ? null : _install,
              child: Text(_installing
                  ? '安装中 ${_progress.toStringAsFixed(0)}%'
                  : (installed ? '重新安装' : '一键安装')),
            ),
          ],
        ),
        if (_installing) ...[
          const SizedBox(height: 6),
          LinearProgressIndicator(
            value: _progress > 0 ? _progress / 100 : null,
            minHeight: 4,
            borderRadius: BorderRadius.circular(4),
          ),
        ],
        if (_installMsg.isNotEmpty) ...[
          const SizedBox(height: 6),
          Text(_installMsg,
              style: TextStyle(
                  fontSize: 10.5,
                  color: dark ? Colors.white54 : Colors.black45)),
        ],
        const SizedBox(height: 8),
        Row(
          children: [
            Expanded(
              child: TextField(
                controller: _folder,
                decoration: const InputDecoration(
                  labelText: 'FFmpeg 安装目录',
                  isDense: true,
                  border: OutlineInputBorder(),
                ),
                style: const TextStyle(fontSize: 11.5),
                onSubmitted: (_) => _saveFolder(),
              ),
            ),
            const SizedBox(width: 6),
            TextButton(onPressed: _saveFolder, child: const Text('保存目录')),
          ],
        ),
        if (folder.isNotEmpty && _folder.text.isEmpty) ...[
          const SizedBox(height: 4),
          Text(folder,
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                  fontSize: 10.5,
                  color: dark ? Colors.white54 : Colors.black45)),
        ],
        const SizedBox(height: 12),
        Text('JDownloader FFmpegSetup（JsonConfig · 文件锁 · 热监听）',
            style: TextStyle(
                fontSize: 12,
                fontWeight: FontWeight.w600,
                color: dark ? Colors.white70 : Colors.black87)),
        const SizedBox(height: 4),
        Text(
            _jdSetup['configPath']?.toString().isNotEmpty == true
                ? '配置文件：${_jdSetup['configPath']}'
                : '独立保存 ffmpeg / ffprobe 绝对路径，空值回退系统默认路径',
            maxLines: 2,
            overflow: TextOverflow.ellipsis,
            style: TextStyle(
                fontSize: 10,
                color: dark ? Colors.white38 : Colors.black38)),
        const SizedBox(height: 6),
        Row(
          children: [
            Expanded(
              child: TextField(
                controller: _jdFfmpeg,
                decoration: const InputDecoration(
                  labelText: 'JDownloader ffmpeg 路径',
                  isDense: true,
                  border: OutlineInputBorder(),
                ),
                style: const TextStyle(fontSize: 11.5),
              ),
            ),
            const SizedBox(width: 6),
            Expanded(
              child: TextField(
                controller: _jdFfprobe,
                decoration: const InputDecoration(
                  labelText: 'JDownloader ffprobe 路径',
                  isDense: true,
                  border: OutlineInputBorder(),
                ),
                style: const TextStyle(fontSize: 11.5),
              ),
            ),
            const SizedBox(width: 6),
            TextButton(
                onPressed: _saveJdFfmpegSetup, child: const Text('保存')),
          ],
        ),
        if (_jdSetup['resolvedFfmpeg']?.toString().isNotEmpty == true ||
            _jdSetup['resolvedFfprobe']?.toString().isNotEmpty == true) ...[
          const SizedBox(height: 4),
          Text(
              '已解析：${_jdSetup['resolvedFfmpeg'] ?? '未找到'} · ${_jdSetup['resolvedFfprobe'] ?? '未找到'}',
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                  fontSize: 10,
                  color: dark ? Colors.white54 : Colors.black45)),
        ],
      ],
    );
  }
}

class _M3u8Section extends StatefulWidget {
  const _M3u8Section();
  @override
  State<_M3u8Section> createState() => _M3u8SectionState();
}

class _M3u8SectionState extends State<_M3u8Section> {
  Map<String, dynamic> _cfg = {};
  Map<String, dynamic> _runtime = {};
  bool _loaded = false;
  bool _available = true;
  bool _installing = false;
  double _progress = 0;
  String _installMsg = '';
  Timer? _poll;

  final TextEditingController _folder = TextEditingController();
  final TextEditingController _languages = TextEditingController();
  final TextEditingController _adKeyword = TextEditingController();
  final TextEditingController _decryptBin = TextEditingController();
  final TextEditingController _decryptKey = TextEditingController();
  final TextEditingController _timeout = TextEditingController();
  final TextEditingController _liveWait = TextEditingController();
  final TextEditingController _liveTake = TextEditingController();

  @override
  void initState() {
    super.initState();
    _load();
  }

  @override
  void dispose() {
    _poll?.cancel();
    for (final c in [
      _folder,
      _languages,
      _adKeyword,
      _decryptBin,
      _decryptKey,
      _timeout,
      _liveWait,
      _liveTake
    ]) {
      c.dispose();
    }
    super.dispose();
  }

  void _load() {
    final r = QwBridge.instance.m3u8ConfigGet();
    if (r['success'] == true && r['config'] is Map) {
      _cfg = Map<String, dynamic>.from(r['config'] as Map);
    } else {
      _available = false;
    }
    final rs = QwBridge.instance.m3u8RuntimeStatus();
    if (rs['success'] == true) {
      _runtime = Map<String, dynamic>.from(rs);
    }
    _syncTextControllers();
    final st = QwBridge.instance.m3u8InstallStatus();
    if (st['success'] == true) {
      if (st['installed'] != null) {
        _runtime = {
          'installed': st['installed'] == true,
          'path': st['path']?.toString() ?? ''
        };
      }
      _progress = ((st['progress'] as num?)?.toDouble() ?? 0).clamp(0, 100);
      _installMsg = st['message']?.toString() ?? '';
      if (st['running'] == true) {
        _installing = true;
        _pollInstall();
      }
    }
    _loaded = true;
  }

  String _s(String key, [String fallback = '']) =>
      _cfg[key]?.toString() ?? fallback;
  bool _b(String key, [bool fallback = false]) =>
      _cfg[key] is bool ? _cfg[key] as bool : fallback;
  int _i(String key, [int fallback = 0]) =>
      _cfg[key] is num ? (_cfg[key] as num).toInt() : fallback;

  void _syncTextControllers() {
    _folder.text = _s('install_folder');
    _languages.text = _s('subtitle_languages');
    _adKeyword.text = _s('ad_keyword');
    _decryptBin.text = _s('decryption_binary_path');
    _decryptKey.text = _s('decryption_key_file');
    _timeout.text = '${_i('request_timeout', 100)}';
    _liveWait.text = '${_i('live_wait_time', 0)}';
    _liveTake.text = '${_i('live_take_count', 0)}';
  }

  void _toast(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(message)));
  }

  void _applyConfig(Map<String, dynamic> next,
      {bool syncText = false, bool refreshRuntime = false}) {
    final r = QwBridge.instance.m3u8ConfigSet(next);
    if (!mounted) return;
    if (r['success'] == true && r['config'] is Map) {
      setState(() {
        _cfg = Map<String, dynamic>.from(r['config'] as Map);
      });
      if (syncText) _syncTextControllers();
      if (refreshRuntime) _refreshRuntime();
    } else {
      _toast(r['message']?.toString() ?? '保存 M3U8 配置失败');
      if (syncText) _syncTextControllers();
    }
  }

  void _refreshRuntime() {
    final rs = QwBridge.instance.m3u8RuntimeStatus();
    if (rs['success'] == true && mounted) {
      setState(() {
        _runtime = Map<String, dynamic>.from(rs);
      });
    }
  }

  void _setValue(String key, dynamic value, {bool refreshRuntime = false}) {
    final next = Map<String, dynamic>.from(_cfg);
    next[key] = value;
    _applyConfig(next, refreshRuntime: refreshRuntime);
  }

  void _submitText(String key, TextEditingController controller,
      {bool numeric = false, bool refreshRuntime = false}) {
    final next = Map<String, dynamic>.from(_cfg);
    if (numeric) {
      final parsed = int.tryParse(controller.text.trim());
      if (parsed == null) {
        _syncTextControllers();
        return;
      }
      next[key] = parsed;
    } else {
      next[key] = controller.text.trim();
    }
    _applyConfig(next, syncText: true, refreshRuntime: refreshRuntime);
  }

  void _installRuntime() {
    final r = QwBridge.instance.m3u8Install();
    if (r['success'] != true) {
      _toast(r['message']?.toString() ?? '无法启动 N_m3u8DL-RE 安装');
      return;
    }
    setState(() {
      _installing = true;
      _progress = 0;
      _installMsg = '正在获取最新版本...';
    });
    _pollInstall();
  }

  void _pollInstall() {
    _poll?.cancel();
    _poll = Timer.periodic(const Duration(milliseconds: 450), (_) {
      final st = QwBridge.instance.m3u8InstallStatus();
      if (!mounted || st['success'] != true) return;
      setState(() {
        _progress =
            ((st['progress'] as num?)?.toDouble() ?? _progress).clamp(0, 100);
        _installMsg = st['message']?.toString() ?? _installMsg;
        if (st['installed'] != null) {
          _runtime = {
            'installed': st['installed'] == true,
            'path': st['path']?.toString() ?? ''
          };
        }
        if (st['running'] != true) {
          _installing = false;
          if (st['finished'] == true &&
              st['ok'] == true &&
              _installMsg.isEmpty) {
            _installMsg = 'N_m3u8DL-RE 安装完成';
          }
        }
      });
      if (st['running'] != true) {
        _poll?.cancel();
        _poll = null;
        if (st['ok'] == false)
          _toast(_installMsg.isEmpty ? 'N_m3u8DL-RE 安装失败' : _installMsg);
      }
    });
  }

  Widget _textRow(
      String title, String sub, String key, TextEditingController controller,
      {bool numeric = false, bool refreshRuntime = false, String? hint}) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Padding(
      padding: const EdgeInsets.only(bottom: 10),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(title,
              style:
                  const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
          const SizedBox(height: 3),
          Text(sub,
              style: TextStyle(
                  fontSize: 10, color: dark ? Colors.white38 : Colors.black38)),
          const SizedBox(height: 6),
          TextField(
            controller: controller,
            keyboardType: numeric ? TextInputType.number : TextInputType.text,
            onSubmitted: (_) => _submitText(key, controller,
                numeric: numeric, refreshRuntime: refreshRuntime),
            style: const TextStyle(fontSize: 11.5),
            decoration: InputDecoration(
              isDense: true,
              hintText: hint ?? sub,
              hintStyle: TextStyle(
                  fontSize: 11, color: dark ? Colors.white24 : Colors.black26),
              contentPadding:
                  const EdgeInsets.symmetric(horizontal: 10, vertical: 9),
              border:
                  OutlineInputBorder(borderRadius: BorderRadius.circular(10)),
            ),
          ),
        ],
      ),
    );
  }

  Widget _optionRow(
      String title, String sub, String key, List<List<String>> options) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final current = _s(key);
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(title,
              style:
                  const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
          const SizedBox(height: 3),
          Text(sub,
              style: TextStyle(
                  fontSize: 10, color: dark ? Colors.white38 : Colors.black38)),
          const SizedBox(height: 6),
          Wrap(
            spacing: 8,
            runSpacing: 8,
            children: [
              for (final option in options)
                _Chip(
                  text: option[1],
                  selected: current == option[0],
                  onTap: () => _setValue(key, option[0]),
                ),
            ],
          ),
        ],
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_available) {
      return const _Section(
        title: 'M3U8 / 直播下载（Ghost m3u8_pack）',
        children: [Text('M3U8 核心未加载', style: TextStyle(fontSize: 11.5))],
      );
    }
    if (!_loaded || _cfg.isEmpty) {
      return const _Section(
        title: 'M3U8 / 直播下载（Ghost m3u8_pack）',
        children: [Text('正在读取 M3U8 配置...', style: TextStyle(fontSize: 11.5))],
      );
    }
    final installed = _runtime['installed'] == true;
    final runtimePath = _runtime['path']?.toString() ?? '';
    final isMp4DecryptEngine = _s('decryption_engine', 'FFmpeg') != 'FFmpeg';
    return _Section(
      title: 'M3U8 / 直播下载（Ghost m3u8_pack）',
      children: [
        Row(
          children: [
            Icon(
                installed ? Icons.check_circle_rounded : Icons.download_rounded,
                size: 18,
                color: installed
                    ? const Color(0xFF33C47A)
                    : const Color(0xFF4B96FF)),
            const SizedBox(width: 8),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(installed ? 'N_m3u8DL-RE 已就绪' : 'N_m3u8DL-RE 未安装',
                      style: const TextStyle(
                          fontSize: 12.5, fontWeight: FontWeight.w600)),
                  Text(
                      installed && runtimePath.isNotEmpty
                          ? runtimePath
                          : 'HLS/DASH 与直播录制需要 N_m3u8DL-RE 运行时',
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                          fontSize: 10,
                          color: dark ? Colors.white38 : Colors.black38)),
                ],
              ),
            ),
            TextButton(
              onPressed: _installing ? null : _installRuntime,
              child: Text(_installing
                  ? '安装中 ${_progress.toStringAsFixed(0)}%'
                  : (installed ? '重新安装' : '一键安装')),
            ),
          ],
        ),
        if (_installing) ...[
          const SizedBox(height: 6),
          LinearProgressIndicator(
            value: _progress > 0 ? _progress / 100 : null,
            minHeight: 4,
            borderRadius: BorderRadius.circular(4),
          ),
        ],
        if (_installMsg.isNotEmpty) ...[
          const SizedBox(height: 6),
          Text(_installMsg,
              style: TextStyle(
                  fontSize: 10.5,
                  color: dark ? Colors.white54 : Colors.black45)),
        ],
        const SizedBox(height: 14),
        _optionRow('输出容器', '点播下载完成后优先用 ffmpeg 混流为指定容器', 'output_format', const [
          ['mp4', 'MP4'],
          ['mkv', 'MKV'],
        ]),
        _optionRow('字幕格式', '字幕输出格式', 'subtitle_format', const [
          ['SRT', 'SRT'],
          ['VTT', 'VTT'],
        ]),
        _optionRow('默认音轨', '存在独立音轨时的默认选择策略', 'default_audio_selection', const [
          ['all', '全部音轨'],
          ['best', '最佳音轨'],
        ]),
        _optionRow('解密引擎', '调用的第三方解密程序', 'decryption_engine', const [
          ['FFmpeg', 'FFmpeg'],
          ['MP4Decrypt', 'MP4Decrypt'],
          ['Shaka Packager', 'Shaka Packager'],
        ]),
        if (isMp4DecryptEngine)
          _textRow(
              '解密引擎二进制路径',
              'MP4Decrypt / Shaka Packager 可执行文件路径，留空则从 PATH 查找',
              'decryption_binary_path',
              _decryptBin),
        _textRow('安装目录', 'N_m3u8DL-RE 的安装位置（回车保存）', 'install_folder', _folder,
            refreshRuntime: true),
        _textRow('默认密钥文件', '每行一条 KID:KEY 的文本文件，留空则不默认加载', 'decryption_key_file',
            _decryptKey),
        _textRow('默认字幕语言', '逗号分隔的语言代码前缀，留空则不勾选字幕，例如 zh,en',
            'subtitle_languages', _languages,
            hint: 'zh,en'),
        _textRow('广告过滤', '匹配广告分片 URL 的正则表达式', 'ad_keyword', _adKeyword,
            hint: '正则表达式'),
        const SizedBox(height: 4),
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: [
            _SwitchChip(
                text: '不写入日期信息',
                on: _b('should_omit_date_info'),
                onTap: () => _setValue(
                    'should_omit_date_info', !_b('should_omit_date_info'))),
            _SwitchChip(
                text: '允许 HLS 多初始化分片',
                on: _b('should_allow_hls_multi_ext_map'),
                onTap: () => _setValue('should_allow_hls_multi_ext_map',
                    !_b('should_allow_hls_multi_ext_map'))),
            _SwitchChip(
                text: '并发下载音视频',
                on: _b('should_concurrent_download', true),
                onTap: () => _setValue('should_concurrent_download',
                    !_b('should_concurrent_download', true))),
            _SwitchChip(
                text: '校验分片数量',
                on: _b('should_check_segments_count', true),
                onTap: () => _setValue('should_check_segments_count',
                    !_b('should_check_segments_count', true))),
            _SwitchChip(
                text: '追加 URL 参数',
                on: _b('should_append_url_params'),
                onTap: () => _setValue('should_append_url_params',
                    !_b('should_append_url_params'))),
            _SwitchChip(
                text: 'MP4 实时解密',
                on: _b('should_use_mp4_real_time_decryption'),
                onTap: () => _setValue('should_use_mp4_real_time_decryption',
                    !_b('should_use_mp4_real_time_decryption'))),
          ],
        ),
        const SizedBox(height: 14),
        _SliderRow(
          label: '分片线程数',
          value: '${_i('thread_count', 8)}',
          min: 1,
          max: 64,
          divisions: 63,
          current: _i('thread_count', 8).clamp(1, 64).toDouble(),
          onChanged: (v) => setState(() => _cfg['thread_count'] = v.round()),
          onChangeEnd: (_) =>
              _applyConfig(Map<String, dynamic>.from(_cfg), syncText: true),
        ),
        _SliderRow(
          label: '分片重试次数',
          value: '${_i('retry_count', 3)}',
          min: 0,
          max: 20,
          divisions: 20,
          current: _i('retry_count', 3).clamp(0, 20).toDouble(),
          onChanged: (v) => setState(() => _cfg['retry_count'] = v.round()),
          onChangeEnd: (_) =>
              _applyConfig(Map<String, dynamic>.from(_cfg), syncText: true),
        ),
        _SliderRow(
          label: '请求超时',
          value: '${_i('request_timeout', 100)} s',
          min: 5,
          max: 600,
          divisions: 119,
          current: _i('request_timeout', 100).clamp(5, 600).toDouble(),
          onChanged: (v) => setState(() => _cfg['request_timeout'] = v.round()),
          onChangeEnd: (_) =>
              _applyConfig(Map<String, dynamic>.from(_cfg), syncText: true),
        ),
        _textRow('请求超时', 'HTTP 请求超时时间（秒），范围 5–600', 'request_timeout', _timeout,
            numeric: true, hint: '100'),
        _textRow(
            '直播刷新等待时间', '两次拉取直播清单之间的等待秒数，0 为自动', 'live_wait_time', _liveWait,
            numeric: true, hint: '0'),
        _textRow('直播开录首次取片数', '首次开始录制时从直播窗口取走的分片数量，0 为自动', 'live_take_count',
            _liveTake,
            numeric: true, hint: '0'),
        Text('拖动线程/重试/超时滑块后，移开手指或点击空白处即自动保存。路径与数字输入框按回车保存。',
            style: TextStyle(
                fontSize: 10,
                height: 1.5,
                color: dark ? Colors.white38 : Colors.black38)),
      ],
    );
  }
}

class AboutPage extends StatelessWidget {
  const AboutPage({super.key});

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final textColor = dark ? Colors.white54 : Colors.black45;
    return ListView(
      padding: const EdgeInsets.fromLTRB(24, 20, 24, 130),
      children: [
        const PageTitle(title: '关于', subtitle: 'QW 多线程下载管理器 1.0'),
        const SizedBox(height: 18),
        LiquidGlass(
          radius: 22,
          padding: const EdgeInsets.all(22),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  Container(
                    width: 46,
                    height: 46,
                    decoration: BoxDecoration(
                      borderRadius: BorderRadius.circular(14),
                      gradient: const LinearGradient(
                          colors: [Color(0xFF7FB4FF), Color(0xFF2F7BFF)]),
                    ),
                    child: const Icon(Icons.downloading_rounded,
                        color: Colors.white, size: 24),
                  ),
                  const SizedBox(width: 13),
                  const Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text('QW Download Manager',
                          style: TextStyle(
                              fontSize: 17, fontWeight: FontWeight.w700)),
                      SizedBox(height: 3),
                      Text('QW 多线程下载管理器 · 1.1.0',
                          style: TextStyle(fontSize: 11.5)),
                    ],
                  ),
                ],
              ),
              const SizedBox(height: 16),
              Text(
                '把开源下载器真正好用的部分合成一个：FluxDown 的 Rust 引擎与工作窃取、Ghost 的抗劣化连接思路、'
                'MDM 的多连接与 IDM 列表兼容、IDM 的浏览器接管与队列。界面沿用 QW 安全电脑管家的设计语言：'
                '云母底、液态玻璃、连续曲率柔边、折射与光追、水纹与呼吸光、悬浮 Dock。',
                style:
                    TextStyle(fontSize: 11.5, height: 1.75, color: textColor),
              ),
              const SizedBox(height: 16),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                children: const [
                  _Tag(text: 'Rust 1.0 引擎'),
                  _Tag(text: 'Flutter 桌面'),
                  _Tag(text: 'Mica / Acrylic'),
                  _Tag(text: 'Impeller'),
                  _Tag(text: 'Rust SFX 安装'),
                  _Tag(text: 'AGPL-3.0'),
                ],
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        _Section(
          title: '致谢',
          children: [
            for (final line in const [
              'FluxDown · Rust + GPUI，工作窃取分段',
              'Ghost Downloader 3 · 免合并与 TLS 指纹',
              'Gopeed · 全平台与扩展生态',
              'AB Download Manager · 现代队列 UI',
              'Xtreme Download Manager · 浏览器接管',
              'Motrix · 简洁桌面体验',
              'JDownloader 2 · 网盘容器思路',
              'MDM · 多连接与 IDM 列表导入',
            ])
              Padding(
                padding: const EdgeInsets.only(bottom: 7),
                child: Row(children: [
                  const Icon(Icons.circle, size: 4, color: Color(0xFF4B96FF)),
                  const SizedBox(width: 8),
                  Text(line,
                      style: TextStyle(fontSize: 11.5, color: textColor)),
                ]),
              ),
          ],
        ),
        const SizedBox(height: 12),
        _Section(
          title: '项目',
          children: [
            SelectableText('https://github.com/QW351784/QWDownloadManager',
                style: TextStyle(
                    fontSize: 11.5,
                    color: dark ? Colors.white70 : Colors.black54)),
            const SizedBox(height: 6),
            Text('构建由 GitHub Actions 在 windows-latest 上完成，本地不产 Windows 二进制。',
                style: TextStyle(fontSize: 11, color: textColor)),
          ],
        ),
      ],
    );
  }
}

class _GeneralDownloadSection extends StatefulWidget {
  const _GeneralDownloadSection();
  @override
  State<_GeneralDownloadSection> createState() =>
      _GeneralDownloadSectionState();
}

class _GeneralDownloadSectionState extends State<_GeneralDownloadSection> {
  Map<String, dynamic> _cfg = {};
  bool _loaded = false;
  bool _available = true;

  @override
  void initState() {
    super.initState();
    _load();
  }

  void _load() {
    final r = QwBridge.instance.generalConfigGet();
    if (r['success'] == true && r['config'] is Map) {
      _cfg = Map<String, dynamic>.from(r['config'] as Map);
    } else {
      _available = false;
    }
    _loaded = true;
  }

  int _int(String key, int fallback) {
    final v = _cfg[key];
    return v is int ? v : fallback;
  }

  bool _bool(String key, bool fallback) {
    final v = _cfg[key];
    return v is bool ? v : fallback;
  }

  void _setLocal(String key, dynamic value) {
    setState(() => _cfg[key] = value);
  }

  void _save() {
    final requestedProxy = _cfg['proxyServer']?.toString() ?? 'Auto';
    final r = QwBridge.instance.generalConfigSet(_cfg);
    if (!mounted) return;
    if (r['success'] == true && r['config'] is Map) {
      final saved = Map<String, dynamic>.from(r['config'] as Map);
      setState(() => _cfg = saved);
      if (!['Auto', 'Off'].contains(requestedProxy) &&
          saved['proxyServer']?.toString() == 'Auto') {
        ScaffoldMessenger.of(context).showSnackBar(
          const SnackBar(content: Text('代理地址格式无效，已回落为自动（Auto）')),
        );
      }
    } else {
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(content: Text(r['message']?.toString() ?? '保存下载配置失败')),
      );
    }
  }

  Future<void> _editProxy() async {
    final current = _cfg['proxyServer']?.toString() ?? 'Auto';
    final initial = ['Auto', 'Off'].contains(current)
        ? (_cfg['recentCustomProxy']?.toString() ?? '')
        : current;
    final ctrl = TextEditingController(text: initial);
    final value = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('自定义代理'),
        content: SizedBox(
          width: 420,
          child: TextField(
            controller: ctrl,
            autofocus: true,
            decoration: const InputDecoration(
              labelText: '代理地址',
              hintText: 'http://127.0.0.1:7890 或 socks5://…',
            ),
          ),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, ctrl.text.trim()),
            child: const Text('保存'),
          ),
        ],
      ),
    );
    if (value == null || value.isEmpty) return;
    setState(() {
      _cfg['proxyServer'] = value;
      _cfg['recentCustomProxy'] = value;
    });
    _save();
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_loaded || !_available) return const SizedBox.shrink();
    final hintColor = dark ? Colors.white54 : Colors.black45;
    final maxReassign = _int('maxReassignSize', 512).clamp(64, 102400);
    final preBlock = _int('preBlockNum', 8).clamp(1, 256);
    final maxTask = _int('maxTaskNum', 3).clamp(1, 10);
    final speedKb = (_int('speedLimitation', 4194304) ~/ 1024).clamp(1, 102400);
    final conflict = _cfg['nameConflict']?.toString() ?? 'keepBoth';
    final recentFolders = ((_cfg['recentFolders'] as List?) ?? const [])
        .whereType<String>()
        .where((e) => e.trim().isNotEmpty)
        .toList();
    final proxy = _cfg['proxyServer']?.toString() ?? 'Auto';
    final proxyMode = ['Auto', 'Off'].contains(proxy) ? proxy : 'Custom';
    return _Section(
      title: '通用下载（Ghost）',
      children: [
        Text(
          '对应上游 GeneralDownload 配置；慢分片阈值、自动加速、全局限速、保留 Last-Modified、代理与证书校验已直接作用于 Ghost 下载执行层。',
          style: TextStyle(fontSize: 11.5, height: 1.6, color: hintColor),
        ),
        const SizedBox(height: 6),
        _SliderRow(
          label: '慢分片再拆分阈值（KB）',
          value: '$maxReassign KB',
          min: 64,
          max: 102400,
          divisions: 1599,
          current: maxReassign.toDouble(),
          onChanged: (v) => _setLocal('maxReassignSize', v.round()),
          onChangeEnd: (_) => _save(),
        ),
        _SliderRow(
          label: '预分配线程数',
          value: '$preBlock',
          min: 1,
          max: 256,
          divisions: 255,
          current: preBlock.toDouble(),
          onChanged: (v) => _setLocal('preBlockNum', v.round()),
          onChangeEnd: (_) => _save(),
        ),
        _SliderRow(
          label: '同时任务数',
          value: '$maxTask',
          min: 1,
          max: 10,
          divisions: 9,
          current: maxTask.toDouble(),
          onChanged: (v) => _setLocal('maxTaskNum', v.round()),
          onChangeEnd: (_) => _save(),
        ),
        _SwitchRow(
          title: '启用速度限制',
          subtitle:
              '所有 Ghost 任务共享 1 秒窗口汇总限速（isSpeedLimitEnabled / speedLimitation）',
          value: _bool('speedLimitEnabled', false),
          onChanged: (v) {
            _setLocal('speedLimitEnabled', v);
            _save();
          },
        ),
        _SliderRow(
          label: 'Ghost 全局限速（KB/s）',
          value: '$speedKb KB/s',
          min: 1,
          max: 102400,
          divisions: 1023,
          current: speedKb.toDouble(),
          onChanged: (v) =>
              _setLocal('speedLimitation', v.round().clamp(1, 102400) * 1024),
          onChangeEnd: (_) => _save(),
        ),
        _SwitchRow(
          title: '自动加速',
          subtitle: '速度稳定时自动拆分慢分片（autoSpeedUp）',
          value: _bool('autoSpeedUp', true),
          onChanged: (v) {
            _setLocal('autoSpeedUp', v);
            _save();
          },
        ),
        _SwitchRow(
          title: '保留文件修改时间',
          subtitle: '完成后回写 Last-Modified 到文件 mtime（shouldPreserveLastModified）',
          value: _bool('preserveLastModified', false),
          onChanged: (v) {
            _setLocal('preserveLastModified', v);
            _save();
          },
        ),
        Row(children: [
          Expanded(
            child:
                Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
              const Text('网络代理',
                  style:
                      TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
              Text(
                proxyMode == 'Custom' ? proxy : 'proxyServer（Auto / Off / 自定义）',
                style: TextStyle(fontSize: 10, color: hintColor),
              ),
            ]),
          ),
          DropdownButton<String>(
            value: proxyMode,
            items: const [
              DropdownMenuItem(value: 'Auto', child: Text('自动')),
              DropdownMenuItem(value: 'Off', child: Text('关闭')),
              DropdownMenuItem(value: 'Custom', child: Text('自定义')),
            ],
            onChanged: (v) {
              if (v == null) return;
              if (v == 'Custom') {
                _editProxy();
                return;
              }
              _setLocal('proxyServer', v);
              _save();
            },
          ),
          if (proxyMode == 'Custom')
            TextButton(onPressed: _editProxy, child: const Text('编辑')),
        ]),
        _SwitchRow(
          title: '验证 SSL 证书',
          subtitle: 'shouldVerifySsl（默认关闭，与上游一致）',
          value: _bool('verifySsl', false),
          onChanged: (v) {
            _setLocal('verifySsl', v);
            _save();
          },
        ),
        _SwitchRow(
          title: '自动移除缺失的已完成任务',
          subtitle: '文件被删除或移走后自动从列表移除（shouldRemoveMissingTasks）',
          value: _bool('shouldRemoveMissingTasks', false),
          onChanged: (v) {
            _setLocal('shouldRemoveMissingTasks', v);
            _save();
          },
        ),
        _SwitchRow(
          title: '移除任务时默认删除文件',
          subtitle: '删除确认框的默认勾选状态（shouldDeleteFilesOnRemove）',
          value: _bool('shouldDeleteFilesOnRemove', false),
          onChanged: (v) {
            _setLocal('shouldDeleteFilesOnRemove', v);
            _save();
          },
        ),
        _SwitchRow(
          title: '记住上次保存目录',
          subtitle: '新建 Ghost 任务默认填入上次保存目录（useLastFolder）',
          value: _bool('useLastFolder', false),
          onChanged: (v) {
            _setLocal('useLastFolder', v);
            _save();
          },
        ),
        Row(children: [
          Expanded(
            child:
                Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
              const Text('最近保存目录',
                  style:
                      TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
              Text(
                recentFolders.isEmpty
                    ? '暂无（新建 Ghost 任务后自动记录）'
                    : recentFolders.take(3).join(' · '),
                maxLines: 2,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(fontSize: 10, color: hintColor),
              ),
            ]),
          ),
          if (recentFolders.isNotEmpty)
            TextButton(
              onPressed: () {
                _setLocal('recentFolders', <String>[]);
                _save();
              },
              child: const Text('清空'),
            ),
        ]),
        Row(children: [
          Expanded(
            child:
                Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
              const Text('重名处理策略',
                  style:
                      TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
              Text('nameConflict（keepBoth / overwrite / ask）',
                  style: TextStyle(fontSize: 10, color: hintColor)),
            ]),
          ),
          DropdownButton<String>(
            value: ['keepBoth', 'overwrite', 'ask'].contains(conflict)
                ? conflict
                : 'keepBoth',
            items: const [
              DropdownMenuItem(value: 'keepBoth', child: Text('保留两者')),
              DropdownMenuItem(value: 'overwrite', child: Text('覆盖')),
              DropdownMenuItem(value: 'ask', child: Text('询问')),
            ],
            onChanged: (v) {
              if (v == null) return;
              _setLocal('nameConflict', v);
              _save();
            },
          ),
        ]),
      ],
    );
  }
}

class _CategorySection extends StatefulWidget {
  const _CategorySection();
  @override
  State<_CategorySection> createState() => _CategorySectionState();
}

class _CategorySectionState extends State<_CategorySection> {
  Map<String, dynamic> _cfg = {};
  bool _loaded = false;
  bool _available = true;

  @override
  void initState() {
    super.initState();
    final r = QwBridge.instance.categoryConfigGet();
    if (r['success'] == true && r['config'] is Map) {
      _cfg = Map<String, dynamic>.from(r['config'] as Map);
    } else {
      _available = false;
    }
    _loaded = true;
  }

  void _save(Map<String, dynamic> next) {
    final r = QwBridge.instance.categoryConfigSet(next);
    if (!mounted) return;
    if (r['success'] == true && r['config'] is Map) {
      setState(() => _cfg = Map<String, dynamic>.from(r['config'] as Map));
    } else {
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(content: Text(r['message']?.toString() ?? '保存分类配置失败')),
      );
    }
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_loaded || !_available) return const SizedBox.shrink();
    final hintColor = dark ? Colors.white54 : Colors.black45;
    final enabled = _cfg['isCategoryEnabled'] == true;
    final categories = ((_cfg['categories'] as List?) ?? const [])
        .whereType<Map>()
        .map((item) => Map<String, dynamic>.from(item))
        .toList();
    return _Section(
      title: '下载分类（Ghost）',
      children: [
        Text(
          '对应上游 Category / CategoryRules；启用后新建 Ghost 任务按扩展名归入分类子目录，用户自定义保存目录保持不动。',
          style: TextStyle(fontSize: 11.5, height: 1.6, color: hintColor),
        ),
        const SizedBox(height: 6),
        _SwitchRow(
          title: '按扩展名自动分类',
          subtitle: 'isCategoryEnabled（默认关闭，与上游一致）',
          value: enabled,
          onChanged: (v) {
            final next = Map<String, dynamic>.from(_cfg);
            next['isCategoryEnabled'] = v;
            _save(next);
          },
        ),
        if (enabled)
          for (final category in categories)
            Padding(
              padding: const EdgeInsets.only(top: 6),
              child: Row(children: [
                Expanded(
                  child: Text(
                    '${category['name'] ?? ''}',
                    style: const TextStyle(
                        fontSize: 12, fontWeight: FontWeight.w600),
                  ),
                ),
                Flexible(
                  child: Text(
                    (category['folder']?.toString() ?? '')
                        .replaceAll('{default}', '默认目录'),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: TextStyle(fontSize: 10.5, color: hintColor),
                  ),
                ),
              ]),
            ),
      ],
    );
  }
}

class _BiliSection extends StatefulWidget {
  const _BiliSection();
  @override
  State<_BiliSection> createState() => _BiliSectionState();
}

class _BiliSectionState extends State<_BiliSection> {
  Map<String, dynamic> _cfg = {};
  bool _loaded = false;
  bool _available = true;

  static const Map<String, String> _qualities = {
    '16': '360P',
    '32': '480P',
    '64': '720P',
    '74': '720P60',
    '80': '1080P',
    '112': '1080P+',
    '116': '1080P60',
    '120': '4K',
    '125': 'HDR',
    '126': '杜比视界',
    '127': '8K',
  };
  static const Map<String, String> _audioQualities = {
    '30216': '64K',
    '30232': '132K',
    '30280': '192K',
    '30250': '杜比全景声',
    '30251': 'Hi-Res',
  };
  static const Map<String, String> _danmaku = {
    'none': '不下载',
    'ass': 'ASS',
    'xml': 'XML'
  };
  static const Map<String, String> _alternative = {
    'max': '选择最高',
    'min': '选择最低'
  };

  @override
  void initState() {
    super.initState();
    final r = QwBridge.instance.biliConfigGet();
    if (r['success'] == true && r['config'] is Map) {
      _cfg = Map<String, dynamic>.from(r['config'] as Map);
    } else {
      _available = false;
    }
    _loaded = true;
  }

  void _save(Map<String, dynamic> next) {
    final r = QwBridge.instance.biliConfigSet(next);
    if (!mounted) return;
    if (r['success'] == true && r['config'] is Map) {
      setState(() => _cfg = Map<String, dynamic>.from(r['config'] as Map));
    } else {
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(content: Text(r['message']?.toString() ?? '保存 Bilibili 配置失败')),
      );
    }
  }

  Future<void> _editCookie() async {
    final ctrl =
        TextEditingController(text: _cfg['userCookie']?.toString() ?? '');
    final value = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Bilibili Cookie'),
        content: SizedBox(
          width: 460,
          child: TextField(
            controller: ctrl,
            maxLines: 4,
            decoration: const InputDecoration(
              labelText: '登录 Cookie（userCookie）',
              hintText: 'SESSDATA=...; bili_jct=...; buvid3=...',
              helperText:
                  '仅保存在本机 ghost_bili_config.json，对应上游 BilibiliConfig.userCookie',
            ),
          ),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, ctrl.text.trim()),
            child: const Text('保存'),
          ),
        ],
      ),
    );
    if (value == null) return;
    final next = Map<String, dynamic>.from(_cfg);
    next['userCookie'] = value;
    _save(next);
  }

  Widget _dropdownRow(
    String title,
    String subtitle,
    String value,
    Map<String, String> options,
    ValueChanged<String> onChanged,
  ) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final selected = options.containsKey(value) ? value : options.keys.first;
    return Padding(
      padding: const EdgeInsets.only(top: 8),
      child: Row(children: [
        Expanded(
          child:
              Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
            Text(title,
                style: const TextStyle(
                    fontSize: 12.5, fontWeight: FontWeight.w600)),
            Text(subtitle,
                style: TextStyle(
                    fontSize: 10,
                    color: dark ? Colors.white54 : Colors.black45)),
          ]),
        ),
        DropdownButton<String>(
          value: selected,
          items: [
            for (final entry in options.entries)
              DropdownMenuItem(value: entry.key, child: Text(entry.value)),
          ],
          onChanged: (v) {
            if (v != null) onChanged(v);
          },
        ),
      ]),
    );
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_loaded || !_available) return const SizedBox.shrink();
    final hintColor = dark ? Colors.white54 : Colors.black45;
    final cookie = _cfg['userCookie']?.toString() ?? '';
    final cookieHint = cookie.isEmpty
        ? '未设置（未登录时按游客可播放画质取流）'
        : '已设置（${cookie.length} 字符，仅保存在本机）';
    return _Section(
      title: 'Bilibili 下载（Ghost）',
      children: [
        Text(
          '对应上游 BilibiliConfig：画质/音质/弹幕/替代策略默认值；Bilibili 解析与取流尚未接入执行层。',
          style: TextStyle(fontSize: 11.5, height: 1.6, color: hintColor),
        ),
        Padding(
          padding: const EdgeInsets.only(top: 6),
          child: Row(children: [
            Expanded(
              child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    const Text('登录 Cookie',
                        style: TextStyle(
                            fontSize: 12.5, fontWeight: FontWeight.w600)),
                    Text(cookieHint,
                        style: TextStyle(fontSize: 10, color: hintColor)),
                  ]),
            ),
            TextButton(onPressed: _editCookie, child: const Text('设置')),
          ]),
        ),
        _dropdownRow(
          '默认画质',
          'defaultQuality（默认 80 / 1080P）',
          _cfg['defaultQuality']?.toString() ?? '80',
          _qualities,
          (v) {
            final next = Map<String, dynamic>.from(_cfg);
            next['defaultQuality'] = int.tryParse(v) ?? 80;
            _save(next);
          },
        ),
        _dropdownRow(
          '默认音质',
          'defaultAudioQuality（默认 30280 / 192K）',
          _cfg['defaultAudioQuality']?.toString() ?? '30280',
          _audioQualities,
          (v) {
            final next = Map<String, dynamic>.from(_cfg);
            next['defaultAudioQuality'] = int.tryParse(v) ?? 30280;
            _save(next);
          },
        ),
        _dropdownRow(
          '默认弹幕',
          'defaultDanmaku（none / ass / xml）',
          _cfg['defaultDanmaku']?.toString() ?? 'none',
          _danmaku,
          (v) {
            final next = Map<String, dynamic>.from(_cfg);
            next['defaultDanmaku'] = v;
            _save(next);
          },
        ),
        _dropdownRow(
          '画质或音质不可用时',
          'alternativeQuality（max / min）',
          _cfg['alternativeQuality']?.toString() ?? 'max',
          _alternative,
          (v) {
            final next = Map<String, dynamic>.from(_cfg);
            next['alternativeQuality'] = v;
            _save(next);
          },
        ),
      ],
    );
  }
}

class _YtDlpSection extends StatefulWidget {
  const _YtDlpSection();
  @override
  State<_YtDlpSection> createState() => _YtDlpSectionState();
}

class _YtDlpSectionState extends State<_YtDlpSection> {
  Map<String, dynamic> _cfg = {};
  bool _loaded = false;
  bool _available = true;

  static const List<int> _qualities = [0, 2160, 1440, 1080, 720, 480, 360];
  static const List<String> _qualityLabels = [
    '最高', '4K', '2K', '1080P', '720P', '480P', '360P'
  ];
  static const List<String> _codecs = ['auto', 'h264', 'vp9', 'av1'];
  static const List<String> _codecLabels = ['自动', 'H.264', 'VP9', 'AV1'];
  static const List<int> _audios = [0, 256, 160, 128, 64];
  static const List<String> _audioLabels = ['最高', '256K', '160K', '128K', '64K'];

  @override
  void initState() {
    super.initState();
    final r = QwBridge.instance.ytDlpConfigGet();
    if (r['success'] == true && r['config'] is Map) {
      _cfg = Map<String, dynamic>.from(r['config'] as Map);
    } else {
      _available = false;
    }
    _loaded = true;
  }

  void _save(Map<String, dynamic> next) {
    final r = QwBridge.instance.ytDlpConfigSet(next);
    if (!mounted) return;
    if (r['success'] == true && r['config'] is Map) {
      setState(() => _cfg = Map<String, dynamic>.from(r['config'] as Map));
    } else {
      ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(r['message']?.toString() ?? '保存 YouTube 配置失败')));
    }
  }

  Future<void> _editText(String title, String key, {int maxLines = 1}) async {
    final ctrl = TextEditingController(text: _cfg[key]?.toString() ?? '');
    final value = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(title),
        content: SizedBox(
          width: 460,
          child: TextField(
            controller: ctrl,
            maxLines: maxLines,
            decoration: const InputDecoration(isDense: true),
          ),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
              onPressed: () => Navigator.pop(ctx, ctrl.text.trim()),
              child: const Text('保存')),
        ],
      ),
    );
    if (value == null) return;
    final next = Map<String, dynamic>.from(_cfg);
    next[key] = value;
    _save(next);
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_available) {
      return const _Section(
        title: 'YouTube 下载（Ghost yt_dlp_pack）',
        children: [Text('YouTube 配置不可用', style: TextStyle(fontSize: 11.5))],
      );
    }
    if (!_loaded) {
      return const _Section(
        title: 'YouTube 下载（Ghost yt_dlp_pack）',
        children: [Text('正在读取 YouTube 配置...', style: TextStyle(fontSize: 11.5))],
      );
    }
    final quality = _qualities.contains(_cfg['defaultQuality']) ? _cfg['defaultQuality'] as int : 0;
    final codec = _codecs.contains(_cfg['videoCodec']) ? _cfg['videoCodec'] as String : 'auto';
    final audio = _audios.contains(_cfg['defaultAudioQuality']) ? _cfg['defaultAudioQuality'] as int : 0;
    final cookie = _cfg['userCookie']?.toString() ?? '';
    return _Section(
      title: 'YouTube 下载（Ghost yt_dlp_pack）',
      children: [
        Text(
          '对应上游 ytDlpConfig 与 YouTubeRuntime；Rust 侧调用官方独立 yt-dlp 可执行文件提取格式，再由 FFmpeg 合并（保留标题/作者/章节与裁剪）。',
          style: TextStyle(fontSize: 10.5, height: 1.5, color: dark ? Colors.white38 : Colors.black38),
        ),
        const SizedBox(height: 8),
        _SwitchRow(
          title: '嵌入元数据',
          subtitle: '下载完成后将标题、作者等信息写入文件（shouldEmbedMetadata）',
          value: _cfg['shouldEmbedMetadata'] != false,
          onChanged: (v) {
            final next = Map<String, dynamic>.from(_cfg);
            next['shouldEmbedMetadata'] = v;
            _save(next);
          },
        ),
        _SwitchRow(
          title: '嵌入章节',
          subtitle: '下载完成后将章节标记写入文件（shouldEmbedChapters）',
          value: _cfg['shouldEmbedChapters'] != false,
          onChanged: (v) {
            final next = Map<String, dynamic>.from(_cfg);
            next['shouldEmbedChapters'] = v;
            _save(next);
          },
        ),
        const SizedBox(height: 8),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('默认画质', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(_qualityLabels[_qualities.indexOf(quality)],
              style: const TextStyle(fontSize: 10.5)),
          trailing: DropdownButton<int>(
            value: quality,
            isDense: true,
            items: [
              for (var i = 0; i < _qualities.length; i++)
                DropdownMenuItem(value: _qualities[i], child: Text(_qualityLabels[i])),
            ],
            onChanged: (v) {
              if (v == null) return;
              final next = Map<String, dynamic>.from(_cfg);
              next['defaultQuality'] = v;
              _save(next);
            },
          ),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('首选视频编码', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(_codecLabels[_codecs.indexOf(codec)],
              style: const TextStyle(fontSize: 10.5)),
          trailing: DropdownButton<String>(
            value: codec,
            isDense: true,
            items: [
              for (var i = 0; i < _codecs.length; i++)
                DropdownMenuItem(value: _codecs[i], child: Text(_codecLabels[i])),
            ],
            onChanged: (v) {
              if (v == null) return;
              final next = Map<String, dynamic>.from(_cfg);
              next['videoCodec'] = v;
              _save(next);
            },
          ),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('默认音质', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(_audioLabels[_audios.indexOf(audio)],
              style: const TextStyle(fontSize: 10.5)),
          trailing: DropdownButton<int>(
            value: audio,
            isDense: true,
            items: [
              for (var i = 0; i < _audios.length; i++)
                DropdownMenuItem(value: _audios[i], child: Text(_audioLabels[i])),
            ],
            onChanged: (v) {
              if (v == null) return;
              final next = Map<String, dynamic>.from(_cfg);
              next['defaultAudioQuality'] = v;
              _save(next);
            },
          ),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('默认字幕语言', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(_cfg['subtitleLanguages']?.toString() ?? 'en',
              style: const TextStyle(fontSize: 10.5)),
          onTap: () => _editText('默认字幕语言（逗号分隔）', 'subtitleLanguages'),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('YouTube Cookie', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(
              cookie.isEmpty ? '未配置（可导入浏览器扩展或点此手动填写）' : '已配置 ${cookie.length} 字符',
              style: const TextStyle(fontSize: 10.5)),
          onTap: () => _editText('YouTube Cookie', 'userCookie', maxLines: 4),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('运行环境安装目录', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(_cfg['installFolder']?.toString() ?? '',
              style: const TextStyle(fontSize: 10.5)),
          onTap: () => _editText('yt-dlp 安装目录', 'installFolder'),
        ),
      ],
    );
  }
}

class _BitTorrentSection extends StatefulWidget {
  const _BitTorrentSection();
  @override
  State<_BitTorrentSection> createState() => _BitTorrentSectionState();
}

class _BitTorrentSectionState extends State<_BitTorrentSection> {
  Map<String, dynamic> _cfg = {};
  bool _loaded = false;
  bool _available = true;

  static const List<String> _encryptions = ['enabled', 'forced', 'disabled'];
  static const List<String> _encryptionLabels = ['优先加密', '强制加密', '关闭加密'];

  @override
  void initState() {
    super.initState();
    final r = QwBridge.instance.bittorrentConfigGet();
    if (r['success'] == true && r['config'] is Map) {
      _cfg = Map<String, dynamic>.from(r['config'] as Map);
    } else {
      _available = false;
    }
    _loaded = true;
  }

  void _save(Map<String, dynamic> next) {
    final r = QwBridge.instance.bittorrentConfigSet(next);
    if (!mounted) return;
    if (r['success'] == true && r['config'] is Map) {
      setState(() => _cfg = Map<String, dynamic>.from(r['config'] as Map));
    } else {
      ScaffoldMessenger.of(context)
          .showSnackBar(SnackBar(content: Text(r['message']?.toString() ?? '保存 BitTorrent 配置失败')));
    }
  }

  void _setBool(String key, bool value) {
    final next = Map<String, dynamic>.from(_cfg);
    next[key] = value;
    _save(next);
  }

  Future<void> _editNumber(String title, String key, int min, int max) async {
    final ctrl = TextEditingController(text: '${_cfg[key] ?? 0}');
    final value = await showDialog<int>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(title),
        content: SizedBox(
          width: 320,
          child: TextField(
            controller: ctrl,
            keyboardType: TextInputType.number,
            decoration: InputDecoration(
                isDense: true, helperText: '范围 $min – $max'),
          ),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, int.tryParse(ctrl.text.trim())),
            child: const Text('保存'),
          ),
        ],
      ),
    );
    if (value == null) return;
    final next = Map<String, dynamic>.from(_cfg);
    next[key] = value.clamp(min, max);
    _save(next);
  }

  Future<void> _editTrackers() async {
    final ctrl = TextEditingController(
        text: _cfg['webTrackerCustomList']?.toString() ?? '');
    final value = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('自定义 Web Tracker 列表'),
        content: SizedBox(
          width: 460,
          child: TextField(
            controller: ctrl,
            maxLines: 6,
            decoration: const InputDecoration(
              hintText: '每行一个 tracker 地址',
              isDense: true,
            ),
          ),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
              onPressed: () => Navigator.pop(ctx, ctrl.text),
              child: const Text('保存')),
        ],
      ),
    );
    if (value == null) return;
    final next = Map<String, dynamic>.from(_cfg);
    next['webTrackerCustomList'] = value;
    _save(next);
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_available) {
      return const _Section(
        title: 'BitTorrent（Ghost bittorrent_pack）',
        children: [Text('BitTorrent 配置不可用', style: TextStyle(fontSize: 11.5))],
      );
    }
    if (!_loaded) {
      return const _Section(
        title: 'BitTorrent（Ghost bittorrent_pack）',
        children: [Text('正在读取 BitTorrent 配置...', style: TextStyle(fontSize: 11.5))],
      );
    }
    final encryption = _encryptions.contains(_cfg['encryptionMode'])
        ? _cfg['encryptionMode'] as String
        : 'enabled';
    return _Section(
      title: 'BitTorrent（Ghost bittorrent_pack）',
      children: [
        Text(
          '对应上游 bittorrentConfig：magnet / .torrent 解析、Tracker 合并、做种上限与文件选择；网络后端复用仓库内 vendored risuko-bt。',
          style: TextStyle(fontSize: 10.5, height: 1.5, color: dark ? Colors.white38 : Colors.black38),
        ),
        const SizedBox(height: 8),
        _SwitchRow(
          title: 'DHT',
          subtitle: '启用 DHT 节点发现（enableDht）',
          value: _cfg['enableDht'] != false,
          onChanged: (v) => _setBool('enableDht', v),
        ),
        _SwitchRow(
          title: '本地服务发现（LSD）',
          subtitle: 'enableLsd',
          value: _cfg['enableLsd'] != false,
          onChanged: (v) => _setBool('enableLsd', v),
        ),
        _SwitchRow(
          title: 'uTP',
          subtitle: 'enableUtp',
          value: _cfg['enableUtp'] != false,
          onChanged: (v) => _setBool('enableUtp', v),
        ),
        _SwitchRow(
          title: '在线 Tracker 列表',
          subtitle: 'enableWebTrackers / autoRefreshWebTrackers',
          value: _cfg['enableWebTrackers'] != false,
          onChanged: (v) => _setBool('enableWebTrackers', v),
        ),
        _SwitchRow(
          title: '自动刷新 Tracker 列表',
          subtitle: 'autoRefreshWebTrackers',
          value: _cfg['autoRefreshWebTrackers'] != false,
          onChanged: (v) => _setBool('autoRefreshWebTrackers', v),
        ),
        _SwitchRow(
          title: '解析在线 .torrent 链接',
          subtitle: 'shouldParseOnlineTorrent',
          value: _cfg['shouldParseOnlineTorrent'] != false,
          onChanged: (v) => _setBool('shouldParseOnlineTorrent', v),
        ),
        _SwitchRow(
          title: '保存种子文件',
          subtitle: '下载时同时写出 <任务名>.torrent（saveMagnetFile）',
          value: _cfg['saveMagnetFile'] == true,
          onChanged: (v) => _setBool('saveMagnetFile', v),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('加密模式', style: TextStyle(fontSize: 12.5)),
          trailing: DropdownButton<String>(
            value: encryption,
            isDense: true,
            items: [
              for (var i = 0; i < _encryptions.length; i++)
                DropdownMenuItem(
                    value: _encryptions[i], child: Text(_encryptionLabels[i])),
            ],
            onChanged: (v) {
              if (v == null) return;
              final next = Map<String, dynamic>.from(_cfg);
              next['encryptionMode'] = v;
              _save(next);
            },
          ),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('最大上传速度（KB/s，0 不限）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['maxUploadSpeed'] ?? 0}'),
          onTap: () => _editNumber('最大上传速度（KB/s）', 'maxUploadSpeed', 0, 1048576),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('最大连接数', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['maxConnections'] ?? 500}'),
          onTap: () => _editNumber('最大连接数', 'maxConnections', 20, 2000),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('监听端口（0 自动）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['listenPort'] ?? 0}'),
          onTap: () => _editNumber('监听端口', 'listenPort', 0, 65535),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('元数据超时（秒）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['metadataTimeout'] ?? 60}'),
          onTap: () => _editNumber('元数据超时（秒）', 'metadataTimeout', 5, 600),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('做种分享率上限（%，0 不限）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['seedingRatioLimit'] ?? 0}'),
          onTap: () => _editNumber('做种分享率上限（%）', 'seedingRatioLimit', 0, 10000),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('做种时间上限（分钟，0 不限）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['seedingTimeLimit'] ?? 0}'),
          onTap: () => _editNumber('做种时间上限（分钟）', 'seedingTimeLimit', 0, 43200),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('自定义 Tracker 列表', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(
              (_cfg['webTrackerCustomList']?.toString() ?? '').trim().isEmpty
                  ? '未配置'
                  : '已配置 ${(_cfg['webTrackerCustomList']?.toString() ?? '').split('\n').length} 行'),
          onTap: _editTrackers,
        ),
      ],
    );
  }
}

class _Ed2kSection extends StatefulWidget {
  const _Ed2kSection();
  @override
  State<_Ed2kSection> createState() => _Ed2kSectionState();
}

class _Ed2kSectionState extends State<_Ed2kSection> {
  Map<String, dynamic> _cfg = {};
  bool _loaded = false;
  bool _available = true;

  @override
  void initState() {
    super.initState();
    final r = QwBridge.instance.ed2kConfigGet();
    if (r['success'] == true && r['config'] is Map) {
      _cfg = Map<String, dynamic>.from(r['config'] as Map);
    } else {
      _available = false;
    }
    _loaded = true;
  }

  void _save(Map<String, dynamic> next) {
    final r = QwBridge.instance.ed2kConfigSet(next);
    if (!mounted) return;
    if (r['success'] == true && r['config'] is Map) {
      setState(() => _cfg = Map<String, dynamic>.from(r['config'] as Map));
    } else {
      ScaffoldMessenger.of(context)
          .showSnackBar(SnackBar(content: Text(r['message']?.toString() ?? '保存 eD2k 配置失败')));
    }
  }

  void _setBool(String key, bool value) {
    final next = Map<String, dynamic>.from(_cfg);
    next[key] = value;
    _save(next);
  }

  Future<void> _editNumber(String title, String key, int min, int max) async {
    final ctrl = TextEditingController(text: '${_cfg[key] ?? 0}');
    final value = await showDialog<int>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(title),
        content: SizedBox(
          width: 320,
          child: TextField(
            controller: ctrl,
            keyboardType: TextInputType.number,
            decoration: InputDecoration(
                isDense: true, helperText: '范围 $min – $max'),
          ),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, int.tryParse(ctrl.text.trim())),
            child: const Text('保存'),
          ),
        ],
      ),
    );
    if (value == null) return;
    final next = Map<String, dynamic>.from(_cfg);
    next[key] = value.clamp(min, max);
    _save(next);
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_available) {
      return const _Section(
        title: 'eD2k / Kad（Ghost ed2k_pack）',
        children: [Text('eD2k 配置不可用', style: TextStyle(fontSize: 11.5))],
      );
    }
    if (!_loaded) {
      return const _Section(
        title: 'eD2k / Kad（Ghost ed2k_pack）',
        children: [Text('正在读取 eD2k 配置...', style: TextStyle(fontSize: 11.5))],
      );
    }
    return _Section(
      title: 'eD2k / Kad（Ghost ed2k_pack）',
      children: [
        Text(
          '对应上游 ed2kConfig：ed2k:// 链接解析、server.met/nodes.dat 列表解析与做种上限；网络后端复用仓库内 vendored risuko-ed2k。',
          style: TextStyle(fontSize: 10.5, height: 1.5, color: dark ? Colors.white38 : Colors.black38),
        ),
        const SizedBox(height: 8),
        _SwitchRow(
          title: 'Kad 网络',
          subtitle: 'enableKad',
          value: _cfg['enableKad'] != false,
          onChanged: (v) => _setBool('enableKad', v),
        ),
        _SwitchRow(
          title: 'UPnP 端口映射',
          subtitle: 'enableUpnp',
          value: _cfg['enableUpnp'] != false,
          onChanged: (v) => _setBool('enableUpnp', v),
        ),
        _SwitchRow(
          title: '刷新服务器/节点列表',
          subtitle: 'shouldRefreshLists：启动时按来源拉取 server.met 与 nodes.dat',
          value: _cfg['shouldRefreshLists'] != false,
          onChanged: (v) => _setBool('shouldRefreshLists', v),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('监听端口（0 自动）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['listenPort'] ?? 0}'),
          onTap: () => _editNumber('eD2k 监听端口', 'listenPort', 0, 65535),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('上传限速（KB/s，0 不限）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['uploadRateLimit'] ?? 0}'),
          onTap: () => _editNumber('上传限速（KB/s）', 'uploadRateLimit', 0, 1048576),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('做种分享率上限（%，0 不限）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['seedingRatioLimit'] ?? 0}'),
          onTap: () => _editNumber('做种分享率上限（%）', 'seedingRatioLimit', 0, 10000),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('做种时间上限（分钟，0 不限）', style: TextStyle(fontSize: 12.5)),
          subtitle: Text('${_cfg['seedingTimeLimit'] ?? 0}'),
          onTap: () => _editNumber('做种时间上限（分钟）', 'seedingTimeLimit', 0, 43200),
        ),
        ListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('安装目录', style: TextStyle(fontSize: 12.5)),
          subtitle: Text(_cfg['installFolder']?.toString() ?? 'kelpie',
              style: const TextStyle(fontSize: 10.5)),
        ),
      ],
    );
  }
}

class _HeadersPresetsSection extends StatefulWidget {
  const _HeadersPresetsSection();
  @override
  State<_HeadersPresetsSection> createState() => _HeadersPresetsSectionState();
}

class _HeadersPresetsSectionState extends State<_HeadersPresetsSection> {
  List<Map<String, dynamic>> _presets = [];
  int _current = 0;
  bool _loaded = false;
  bool _available = true;

  @override
  void initState() {
    super.initState();
    _load();
  }

  void _load() {
    final r = QwBridge.instance.headersPresetsGet();
    if (r['success'] == true && r['presets'] is List) {
      _presets = [
        for (final item in (r['presets'] as List))
          if (item is Map) Map<String, dynamic>.from(item),
      ];
      _current = r['currentIndex'] is int ? r['currentIndex'] as int : 0;
      if (_current >= _presets.length)
        _current = _presets.isEmpty ? 0 : _presets.length - 1;
    } else {
      _available = false;
    }
    _loaded = true;
  }

  void _toast(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(message)));
  }

  bool _save(List<Map<String, dynamic>> next, int current) {
    final safeCurrent = next.isEmpty ? 0 : current.clamp(0, next.length - 1);
    final r = QwBridge.instance.headersPresetsSet({
      'presets': next,
      'currentIndex': safeCurrent,
    });
    if (!mounted) return false;
    if (r['success'] == true && r['presets'] is List) {
      setState(() {
        _presets = [
          for (final item in (r['presets'] as List))
            if (item is Map) Map<String, dynamic>.from(item),
        ];
        _current = r['currentIndex'] is int ? r['currentIndex'] as int : 0;
      });
      return true;
    }
    _toast(r['message']?.toString() ?? '保存请求头预设失败');
    return false;
  }

  Map<String, String> _headersOf(Map<String, dynamic> preset) {
    final out = <String, String>{};
    final raw = preset['headers'];
    if (raw is Map) {
      for (final entry in raw.entries) {
        out[entry.key.toString()] = entry.value.toString();
      }
    }
    return out;
  }

  Future<Map<String, dynamic>?> _editPreset(
      [Map<String, dynamic>? existing]) async {
    final name =
        TextEditingController(text: existing?['name']?.toString() ?? '');
    final headers = _headersOf(existing ??
        {
          'headers': {
            'accept-encoding': 'deflate, br, gzip',
            'accept-language': 'zh-CN,zh;q=0.9',
            'cookie': 'down_ip=1',
            'sec-fetch-dest': 'document',
            'sec-fetch-mode': 'navigate',
            'sec-fetch-site': 'none',
            'sec-fetch-user': '?1',
            'upgrade-insecure-requests': '1',
          }
        });
    final lines = TextEditingController(
      text: headers.entries.map((e) => '${e.key}: ${e.value}').join('\n'),
    );
    final result = await showDialog<Map<String, dynamic>>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(existing == null ? '新增请求头预设' : '编辑请求头预设'),
        content: SizedBox(
          width: 480,
          child: SingleChildScrollView(
            child: Column(mainAxisSize: MainAxisSize.min, children: [
              TextField(
                controller: name,
                decoration:
                    const InputDecoration(labelText: '名称', hintText: '例如：默认'),
              ),
              const SizedBox(height: 8),
              TextField(
                controller: lines,
                maxLines: 10,
                minLines: 6,
                decoration: const InputDecoration(
                  labelText: '请求头（每行 名称: 值）',
                  hintText: 'accept-language: zh-CN,zh;q=0.9',
                ),
              ),
              const SizedBox(height: 6),
              const Align(
                alignment: Alignment.centerLeft,
                child: Text(
                  '任务未单独设置请求头时使用当前选中的预设。',
                  style: TextStyle(fontSize: 11),
                ),
              ),
            ]),
          ),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(
            onPressed: () {
              final parsed = <String, String>{};
              for (final line in lines.text.split('\n')) {
                final at = line.indexOf(':');
                if (at <= 0) continue;
                final key = line.substring(0, at).trim();
                if (key.isEmpty) continue;
                parsed[key] = line.substring(at + 1).trim();
              }
              Navigator.pop(ctx, <String, dynamic>{
                'name': name.text.trim().isEmpty ? '未命名预设' : name.text.trim(),
                'headers': parsed,
              });
            },
            child: const Text('保存'),
          ),
        ],
      ),
    );
    name.dispose();
    lines.dispose();
    return result;
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_loaded || !_available) return const SizedBox.shrink();
    final hintColor = dark ? Colors.white54 : Colors.black45;
    return _Section(
      title: '请求头预设',
      children: [
        Text(
          '对应 Ghost 网络设置 headersPresets / currentHeadersPreset；当前选中「${_presets.isNotEmpty && _current < _presets.length ? _presets[_current]['name'] : '默认'}」。',
          style: TextStyle(fontSize: 11.5, height: 1.6, color: hintColor),
        ),
        const SizedBox(height: 6),
        for (var i = 0; i < _presets.length; i++)
          Padding(
            padding: const EdgeInsets.symmetric(vertical: 4),
            child: Row(children: [
              Radio<int>(
                value: i,
                groupValue: _current,
                onChanged: (v) {
                  if (v == null) return;
                  _save(_presets, v);
                },
              ),
              Expanded(
                child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(_presets[i]['name']?.toString() ?? '',
                          style: const TextStyle(
                              fontSize: 13, fontWeight: FontWeight.w600)),
                      const SizedBox(height: 2),
                      Text(
                        _headersOf(_presets[i])
                                .entries
                                .map((e) => '${e.key}: ${e.value}')
                                .take(4)
                                .join(' · ') +
                            (_headersOf(_presets[i]).length > 4
                                ? ' · 共 ${_headersOf(_presets[i]).length} 项'
                                : ''),
                        maxLines: 2,
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(
                            fontSize: 11, height: 1.45, color: hintColor),
                      ),
                    ]),
              ),
              IconButton(
                tooltip: '编辑',
                icon: const Icon(Icons.edit_outlined, size: 18),
                onPressed: () async {
                  final updated = await _editPreset(_presets[i]);
                  if (updated == null) return;
                  final next = [
                    for (final p in _presets) Map<String, dynamic>.from(p)
                  ];
                  next[i] = updated;
                  _save(next, _current);
                },
              ),
              IconButton(
                tooltip: _presets.length <= 1 ? '至少保留一个预设' : '删除',
                icon: const Icon(Icons.delete_outline, size: 18),
                onPressed: _presets.length <= 1
                    ? null
                    : () {
                        final next = [
                          for (final p in _presets) Map<String, dynamic>.from(p)
                        ]..removeAt(i);
                        final current = i <= _current ? _current - 1 : _current;
                        _save(next, current < 0 ? 0 : current);
                      },
              ),
            ]),
          ),
        Align(
          alignment: Alignment.centerLeft,
          child: TextButton.icon(
            onPressed: () async {
              final created = await _editPreset();
              if (created == null) return;
              final next = [
                for (final p in _presets) Map<String, dynamic>.from(p),
                created
              ];
              _save(next, _current);
            },
            icon: const Icon(Icons.add, size: 18),
            label: const Text('新增预设'),
          ),
        ),
      ],
    );
  }
}

class _IdentityPresetsSection extends StatefulWidget {
  const _IdentityPresetsSection();
  @override
  State<_IdentityPresetsSection> createState() =>
      _IdentityPresetsSectionState();
}

class _IdentityPresetsSectionState extends State<_IdentityPresetsSection> {
  List<Map<String, dynamic>> _presets = [];
  bool _loaded = false;
  bool _available = true;

  @override
  void initState() {
    super.initState();
    _load();
  }

  void _load() {
    final r = QwBridge.instance.identityPresetsGet();
    if (r['success'] == true && r['presets'] is List) {
      _presets = [
        for (final item in (r['presets'] as List))
          if (item is Map) Map<String, dynamic>.from(item),
      ];
    } else {
      _available = false;
    }
    _loaded = true;
  }

  void _toast(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(message)));
  }

  bool _save(List<Map<String, dynamic>> next) {
    final r = QwBridge.instance.identityPresetsSet(next);
    if (!mounted) return false;
    if (r['success'] == true && r['presets'] is List) {
      setState(() {
        _presets = [
          for (final item in (r['presets'] as List))
            if (item is Map) Map<String, dynamic>.from(item),
        ];
      });
      return true;
    }
    _toast(r['message']?.toString() ?? '保存身份预设失败');
    return false;
  }

  Future<Map<String, dynamic>?> _editPreset(
      [Map<String, dynamic>? existing]) async {
    final name =
        TextEditingController(text: existing?['name']?.toString() ?? '');
    final profile = TextEditingController(
        text: existing?['clientProfile']?.toString() ?? '');
    final ua =
        TextEditingController(text: existing?['userAgent']?.toString() ?? '');
    final hosts = TextEditingController(
      text: existing?['hosts'] is List
          ? (existing!['hosts'] as List).join(', ')
          : '',
    );
    var enabled = existing?['isEnabled'] != false;
    final result = await showDialog<Map<String, dynamic>>(
      context: context,
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setLocal) => AlertDialog(
          title: Text(existing == null ? '新增身份预设' : '编辑身份预设'),
          content: SizedBox(
            width: 460,
            child: SingleChildScrollView(
              child: Column(mainAxisSize: MainAxisSize.min, children: [
                TextField(
                  controller: name,
                  decoration: const InputDecoration(
                      labelText: '名称', hintText: '例如：百度网盘客户端'),
                ),
                TextField(
                  controller: profile,
                  decoration: const InputDecoration(
                    labelText: '模拟身份 clientProfile',
                    hintText: 'raw / auto / chrome / firefox；留空则只覆盖 User-Agent',
                  ),
                ),
                TextField(
                  controller: ua,
                  decoration: const InputDecoration(
                    labelText: 'User-Agent',
                    hintText: '留空则不覆盖 User-Agent',
                  ),
                ),
                TextField(
                  controller: hosts,
                  decoration: const InputDecoration(
                    labelText: '生效主机',
                    hintText: '逗号分隔，支持 *.example.com 通配',
                  ),
                ),
                const SizedBox(height: 8),
                SwitchListTile(
                  contentPadding: EdgeInsets.zero,
                  title: const Text('启用'),
                  value: enabled,
                  onChanged: (v) => setLocal(() => enabled = v),
                ),
              ]),
            ),
          ),
          actions: [
            TextButton(
                onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
            FilledButton(
              onPressed: () {
                final list = hosts.text
                    .split(RegExp(r'[,，\s]+'))
                    .map((s) => s.trim())
                    .where((s) => s.isNotEmpty)
                    .toList();
                Navigator.pop(ctx, <String, dynamic>{
                  'name': name.text.trim(),
                  'clientProfile': profile.text.trim(),
                  'userAgent': ua.text.trim(),
                  'hosts': list,
                  'isEnabled': enabled,
                });
              },
              child: const Text('保存'),
            ),
          ],
        ),
      ),
    );
    name.dispose();
    profile.dispose();
    ua.dispose();
    hosts.dispose();
    return result;
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_loaded || !_available) return const SizedBox.shrink();
    final hintColor = dark ? Colors.white54 : Colors.black45;
    return _Section(
      title: '网络身份预设',
      children: [
        Text(
          '按目标主机自动切换模拟指纹与 User-Agent；仅当任务未显式指定 clientProfile 时生效。hosts 支持 *.example.com 通配。',
          style: TextStyle(fontSize: 11.5, height: 1.6, color: hintColor),
        ),
        const SizedBox(height: 6),
        if (_presets.isEmpty)
          Padding(
            padding: const EdgeInsets.symmetric(vertical: 8),
            child: Text('暂无身份预设，未命中时使用默认 auto 身份。',
                style: TextStyle(fontSize: 11.5, color: hintColor)),
          ),
        for (var i = 0; i < _presets.length; i++)
          Padding(
            padding: const EdgeInsets.symmetric(vertical: 4),
            child: Row(children: [
              Expanded(
                child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(_presets[i]['name']?.toString() ?? '',
                          style: const TextStyle(
                              fontSize: 13, fontWeight: FontWeight.w600)),
                      const SizedBox(height: 2),
                      Text(
                        'clientProfile: ${_presets[i]['clientProfile'] ?? ''} · UA: ${_presets[i]['userAgent'] ?? ''}\n'
                        'hosts: ${_presets[i]['hosts'] is List ? (_presets[i]['hosts'] as List).join(', ') : ''}',
                        style: TextStyle(
                            fontSize: 11, height: 1.45, color: hintColor),
                      ),
                    ]),
              ),
              Switch(
                value: _presets[i]['isEnabled'] != false,
                onChanged: (v) {
                  final next = [
                    for (final p in _presets) Map<String, dynamic>.from(p)
                  ];
                  next[i]['isEnabled'] = v;
                  _save(next);
                },
              ),
              IconButton(
                tooltip: '编辑',
                icon: const Icon(Icons.edit_outlined, size: 18),
                onPressed: () async {
                  final updated = await _editPreset(_presets[i]);
                  if (updated == null) return;
                  final next = [
                    for (final p in _presets) Map<String, dynamic>.from(p)
                  ];
                  next[i] = updated;
                  _save(next);
                },
              ),
              IconButton(
                tooltip: '删除',
                icon: const Icon(Icons.delete_outline, size: 18),
                onPressed: () {
                  final next = [
                    for (final p in _presets) Map<String, dynamic>.from(p)
                  ]..removeAt(i);
                  _save(next);
                },
              ),
            ]),
          ),
        Align(
          alignment: Alignment.centerLeft,
          child: TextButton.icon(
            onPressed: () async {
              final created = await _editPreset();
              if (created == null) return;
              final next = [
                for (final p in _presets) Map<String, dynamic>.from(p),
                created
              ];
              _save(next);
            },
            icon: const Icon(Icons.add, size: 18),
            label: const Text('新增预设'),
          ),
        ),
      ],
    );
  }
}

class _ParserChainSection extends StatefulWidget {
  const _ParserChainSection();
  @override
  State<_ParserChainSection> createState() => _ParserChainSectionState();
}

class _ParserChainSectionState extends State<_ParserChainSection> {
  Map<String, dynamic> _cfg = {};
  bool _loaded = false;
  bool _available = true;

  final TextEditingController _githubCustom = TextEditingController();
  final TextEditingController _hfCustom = TextEditingController();
  final TextEditingController _hfToken = TextEditingController();

  static const List<List<String>> _githubSites = [
    ['__auto__', '自动'],
    ['https://gh-proxy.com', 'gh-proxy.com'],
    ['https://gh-proxy.org', 'gh-proxy.org'],
    ['https://cdn.gh-proxy.org', 'cdn.gh-proxy.org'],
    ['https://edgeone.gh-proxy.org', 'edgeone.gh-proxy.org'],
    ['https://hk.gh-proxy.org', 'hk.gh-proxy.org'],
    ['https://ghfast.top', 'ghfast.top'],
    ['https://ghfile.geekertao.top', 'ghfile.geekertao.top'],
    ['https://gh.chjina.com', 'gh.chjina.com'],
    ['https://gh.monlor.com', 'gh.monlor.com'],
    ['https://gh.jasonzeng.dev', 'gh.jasonzeng.dev'],
    ['https://ghproxy.monkeyray.net', 'ghproxy.monkeyray.net'],
    ['https://github.ednovas.xyz', 'github.ednovas.xyz'],
    ['https://gh.nxnow.top', 'gh.nxnow.top'],
    ['https://ghproxy.cxkpro.top', 'ghproxy.cxkpro.top'],
    ['https://fastgit.cc', 'fastgit.cc'],
    ['https://gh.zwy.one', 'gh.zwy.one'],
    ['https://gitproxy.mrhjx.cn', 'gitproxy.mrhjx.cn'],
    ['https://github.boki.moe', 'github.boki.moe'],
    ['https://gh.xxooo.cf', 'gh.xxooo.cf'],
    ['https://gh.llkk.cc', 'gh.llkk.cc'],
    ['https://wget.la', 'wget.la'],
    ['__custom__', '自定义'],
  ];

  static const List<List<String>> _hfSites = [
    ['https://hf-mirror.com', 'hf-mirror.com'],
    ['__custom__', '自定义'],
  ];

  @override
  void initState() {
    super.initState();
    _load();
  }

  @override
  void dispose() {
    _githubCustom.dispose();
    _hfCustom.dispose();
    _hfToken.dispose();
    super.dispose();
  }

  Map<String, dynamic> _map(String key) => _cfg[key] is Map
      ? Map<String, dynamic>.from(_cfg[key] as Map)
      : <String, dynamic>{};

  void _syncControllers() {
    _githubCustom.text = _map('github')['custom_site']?.toString() ?? '';
    _hfCustom.text = _map('huggingface')['custom_site']?.toString() ?? '';
    _hfToken.text = _map('huggingface')['access_token']?.toString() ?? '';
  }

  void _load() {
    final r = QwBridge.instance.parserChainConfigGet();
    if (r['success'] == true && r['config'] is Map) {
      _cfg = Map<String, dynamic>.from(r['config'] as Map);
    } else {
      _available = false;
    }
    _syncControllers();
    _loaded = true;
  }

  void _toast(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(message)));
  }

  void _apply(Map<String, dynamic> next, {bool syncControllers = false}) {
    final r = QwBridge.instance.parserChainConfigSet(next);
    if (!mounted) return;
    if (r['success'] == true && r['config'] is Map) {
      setState(() {
        _cfg = Map<String, dynamic>.from(r['config'] as Map);
      });
      if (syncControllers) _syncControllers();
    } else {
      _toast(r['message']?.toString() ?? '保存解析器链配置失败');
      if (syncControllers) _syncControllers();
    }
  }

  void _setBool(String key, bool value) {
    final next = Map<String, dynamic>.from(_cfg);
    next[key] = value;
    _apply(next);
  }

  void _setNested(String section, String key, dynamic value) {
    final next = Map<String, dynamic>.from(_cfg);
    final child = Map<String, dynamic>.from(_map(section));
    child[key] = value;
    next[section] = child;
    _apply(next, syncControllers: true);
  }

  Widget _optionRow(String title, String sub, List<List<String>> options,
      String current, ValueChanged<String> onPick) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(title,
              style:
                  const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
          const SizedBox(height: 3),
          Text(sub,
              style: TextStyle(
                  fontSize: 10, color: dark ? Colors.white38 : Colors.black38)),
          const SizedBox(height: 6),
          Wrap(
            spacing: 8,
            runSpacing: 8,
            children: [
              for (final option in options)
                _Chip(
                  text: option[1],
                  selected: current == option[0],
                  onTap: () => onPick(option[0]),
                ),
            ],
          ),
        ],
      ),
    );
  }

  Widget _textRow(String title, String sub, TextEditingController controller,
      ValueChanged<String> onSubmitted,
      {String? hint}) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Padding(
      padding: const EdgeInsets.only(bottom: 10),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(title,
              style:
                  const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
          const SizedBox(height: 3),
          Text(sub,
              style: TextStyle(
                  fontSize: 10, color: dark ? Colors.white38 : Colors.black38)),
          const SizedBox(height: 6),
          TextField(
            controller: controller,
            style: const TextStyle(fontSize: 11.5),
            onSubmitted: onSubmitted,
            decoration: InputDecoration(
              isDense: true,
              hintText: hint ?? sub,
              hintStyle: TextStyle(
                  fontSize: 11, color: dark ? Colors.white24 : Colors.black26),
              contentPadding:
                  const EdgeInsets.symmetric(horizontal: 10, vertical: 9),
              border:
                  OutlineInputBorder(borderRadius: BorderRadius.circular(10)),
            ),
          ),
        ],
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_available) {
      return const _Section(
        title: '解析器链（Ghost 统一分发）',
        children: [Text('解析器链配置不可用', style: TextStyle(fontSize: 11.5))],
      );
    }
    if (!_loaded || _cfg.isEmpty) {
      return const _Section(
        title: '解析器链（Ghost 统一分发）',
        children: [Text('正在读取解析器链配置...', style: TextStyle(fontSize: 11.5))],
      );
    }
    final github = _map('github');
    final hf = _map('huggingface');
    final githubSite = github['selected_site']?.toString() ?? '__auto__';
    final hfSite = hf['selected_site']?.toString() ?? 'https://hf-mirror.com';
    return _Section(
      title: '解析器链（Ghost 统一分发）',
      children: [
        Text(
            '新增链接按上游 priority 匹配解析器：包裹链接 → eD2k → Bilibili → FFmpeg 合并 → YouTube → GitHub → arXiv → M3U8 → BitTorrent → HuggingFace → FTP → ZIP → 视频 → HTTP；未命中的链接按普通文件下载。',
            style: TextStyle(
                fontSize: 10.5,
                height: 1.5,
                color: dark ? Colors.white38 : Colors.black38)),
        const SizedBox(height: 10),
        _SwitchRow(
          title: 'GitHub 链接解析',
          subtitle:
              '识别 GitHub release / raw / archive 文件链接，走代理站探测与候选回退（上游默认关闭）',
          value: _cfg['github_enabled'] == true,
          onChanged: (v) => _setBool('github_enabled', v),
        ),
        const SizedBox(height: 6),
        _SwitchRow(
          title: 'arXiv 链接解析',
          subtitle: '识别 arXiv 编号与 abs/pdf 链接，抓取标题并下载 PDF（上游默认开启）',
          value: _cfg['arxiv_enabled'] != false,
          onChanged: (v) => _setBool('arxiv_enabled', v),
        ),
        const SizedBox(height: 6),
        _SwitchRow(
          title: '在线 .torrent 链接解析',
          subtitle: '已探测为 application/x-bittorrent 的 HTTP 链接交给 BitTorrent 解析器（上游 bittorrentConfig.shouldParseOnlineTorrent，默认开启）',
          value: (_map('bittorrent')['shouldParseOnlineTorrent'] != false),
          onChanged: (v) => _setNested('bittorrent', 'shouldParseOnlineTorrent', v),
        ),
        if (_cfg['github_enabled'] == true) ...[
          const SizedBox(height: 10),
          _optionRow('GitHub 代理站点', '自动模式逐个探测延迟；也可固定某个镜像或自定义', _githubSites,
              githubSite, (v) => _setNested('github', 'selected_site', v)),
          if (githubSite == '__custom__')
            _textRow('自定义代理站点', 'http/https 地址，不含查询参数与片段，回车保存', _githubCustom,
                (v) => _setNested('github', 'custom_site', v.trim()),
                hint: 'https://ghproxy.example'),
        ],
        const SizedBox(height: 10),
        _SwitchRow(
          title: 'HuggingFace 镜像站',
          subtitle:
              '识别 HuggingFace 模型/数据集/Space 链接（保留上游 huggingfaceConfig.isEnabled 配置项）',
          value: hf['is_enabled'] != false,
          onChanged: (v) => _setNested('huggingface', 'is_enabled', v),
        ),
        const SizedBox(height: 10),
        _optionRow('HuggingFace 站点', '默认走 hf-mirror.com 镜像，也可自定义站点', _hfSites,
            hfSite, (v) => _setNested('huggingface', 'selected_site', v)),
        if (hfSite == '__custom__')
          _textRow('自定义镜像站点', 'http/https 地址，回车保存', _hfCustom,
              (v) => _setNested('huggingface', 'custom_site', v.trim()),
              hint: 'https://hf-mirror.com'),
        _textRow(
            'HuggingFace Access Token',
            '访问受限（gated）仓库时需要，留空表示不鉴权',
            _hfToken,
            (v) => _setNested('huggingface', 'access_token', v.trim()),
            hint: 'hf_xxxxxxxx'),
      ],
    );
  }
}

class _Tag extends StatelessWidget {
  final String text;
  const _Tag({required this.text});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 9, vertical: 5),
      decoration: BoxDecoration(
        borderRadius: BorderRadius.circular(8),
        color: dark
            ? Colors.white.withOpacity(0.06)
            : Colors.black.withOpacity(0.04),
      ),
      child: Text(text,
          style: TextStyle(
              fontSize: 10, color: dark ? Colors.white60 : Colors.black54)),
    );
  }
}

class _Section extends StatelessWidget {
  final String title;
  final List<Widget> children;
  const _Section({required this.title, required this.children});

  @override
  Widget build(BuildContext context) {
    return LiquidGlass(
      radius: 20,
      padding: const EdgeInsets.all(18),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(title,
              style:
                  const TextStyle(fontSize: 14, fontWeight: FontWeight.w700)),
          const SizedBox(height: 14),
          ...children,
        ],
      ),
    );
  }
}

class _RowLabel extends StatelessWidget {
  final String title;
  final String sub;
  const _RowLabel(this.title, this.sub);
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Padding(
      padding: const EdgeInsets.only(bottom: 10),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(title,
              style:
                  const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
          const SizedBox(height: 3),
          Text(sub,
              style: TextStyle(
                  fontSize: 10, color: dark ? Colors.white38 : Colors.black38)),
        ],
      ),
    );
  }
}

class _EngineChip extends StatelessWidget {
  final EngineDef engine;
  final bool selected;
  final VoidCallback? onTap;
  const _EngineChip({required this.engine, required this.selected, this.onTap});

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final enabled = onTap != null;
    final accent = const Color(0xFF4B96FF);
    return GestureDetector(
      onTap: onTap,
      child: AnimatedContainer(
        duration: const Duration(milliseconds: 180),
        padding: const EdgeInsets.all(10),
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(12),
          color: selected
              ? accent.withOpacity(dark ? 0.20 : 0.10)
              : (dark
                  ? Colors.white.withOpacity(0.035)
                  : Colors.black.withOpacity(0.03)),
          border: Border.all(
            color: selected
                ? accent.withOpacity(0.55)
                : (dark ? Colors.white10 : Colors.black12),
            width: 1,
          ),
        ),
        child: Row(
          children: [
            Container(
              width: 28,
              height: 28,
              alignment: Alignment.center,
              decoration: BoxDecoration(
                borderRadius: BorderRadius.circular(8),
                color: selected
                    ? accent.withOpacity(0.22)
                    : (dark
                        ? Colors.white.withOpacity(0.06)
                        : Colors.black.withOpacity(0.05)),
              ),
              child: Text(engine.letter,
                  style: TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w800,
                    color: selected
                        ? accent
                        : (dark ? Colors.white54 : Colors.black45),
                  )),
            ),
            const SizedBox(width: 10),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(engine.name,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                          fontSize: 11.5,
                          fontWeight: FontWeight.w600,
                          color: enabled
                              ? (dark ? Colors.white : Colors.black87)
                              : (dark ? Colors.white38 : Colors.black38))),
                  const SizedBox(height: 2),
                  Row(
                    children: [
                      Container(
                          width: 5,
                          height: 5,
                          decoration: BoxDecoration(
                              shape: BoxShape.circle,
                              color: engine.ready
                                  ? const Color(0xFF33C47A)
                                  : (engine.approx
                                      ? const Color(0xFFE0A23A)
                                      : (engine.compat
                                          ? const Color(0xFFE0A23A)
                                          : (dark
                                              ? Colors.white24
                                              : Colors.black26))))),
                      const SizedBox(width: 5),
                      Expanded(
                          child: Text(
                              engine.ready
                                  ? '可用'
                                  : (engine.approx
                                      ? (engine.compat ? '兼容近似' : '近似可用')
                                      : (engine.compat ? '仅兼容' : '移植中')),
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                              style: TextStyle(
                                  fontSize: 9.5,
                                  color:
                                      dark ? Colors.white38 : Colors.black38))),
                    ],
                  ),
                  if (engine.caps.isNotEmpty) ...[
                    const SizedBox(height: 4),
                    Text(engine.caps.join(' · '),
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: TextStyle(
                            fontSize: 8.5,
                            height: 1.2,
                            color: enabled
                                ? (dark ? Colors.white38 : Colors.black38)
                                : (dark ? Colors.white24 : Colors.black26))),
                  ],
                ],
              ),
            ),
            if (selected)
              const Icon(Icons.check_circle_rounded,
                  size: 15, color: Color(0xFF4B96FF)),
          ],
        ),
      ),
    );
  }
}

class _Chip extends StatelessWidget {
  final String text;
  final bool selected;
  final VoidCallback? onTap;
  const _Chip(
      {required this.text, required this.selected, required this.onTap});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return GestureDetector(
      onTap: onTap,
      child: AnimatedContainer(
        duration: const Duration(milliseconds: 180),
        padding: const EdgeInsets.symmetric(horizontal: 13, vertical: 8),
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(10),
          color: selected
              ? const Color(0xFF2F7BFF).withOpacity(dark ? 0.22 : 0.11)
              : (dark
                  ? Colors.white.withOpacity(0.04)
                  : Colors.black.withOpacity(0.035)),
          border: Border.all(
            color: selected
                ? const Color(0xFF4B96FF).withOpacity(0.6)
                : Colors.transparent,
            width: 1,
          ),
        ),
        child: Text(text,
            style: TextStyle(
              fontSize: 11.5,
              fontWeight: selected ? FontWeight.w700 : FontWeight.w400,
              color: selected
                  ? const Color(0xFF4B96FF)
                  : (dark ? Colors.white60 : Colors.black54),
            )),
      ),
    );
  }
}

class _SwitchChip extends StatelessWidget {
  final String text;
  final bool on;
  final VoidCallback onTap;
  const _SwitchChip(
      {required this.text, required this.on, required this.onTap});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return GestureDetector(
      onTap: onTap,
      child: AnimatedContainer(
        duration: const Duration(milliseconds: 160),
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 7),
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(9),
          color: on
              ? const Color(0xFF2F7BFF).withOpacity(dark ? 0.18 : 0.09)
              : (dark
                  ? Colors.white.withOpacity(0.035)
                  : Colors.black.withOpacity(0.03)),
          border: Border.all(
              color: on
                  ? const Color(0xFF4B96FF).withOpacity(0.35)
                  : Colors.transparent),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Container(
              width: 5,
              height: 5,
              decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: on
                      ? const Color(0xFF4B96FF)
                      : (dark ? Colors.white24 : Colors.black26)),
            ),
            const SizedBox(width: 7),
            Text(text,
                style: TextStyle(
                    fontSize: 10.5,
                    color: on
                        ? (dark ? Colors.white70 : Colors.black87)
                        : (dark ? Colors.white38 : Colors.black38))),
          ],
        ),
      ),
    );
  }
}

class _SwitchRow extends StatelessWidget {
  final String title;
  final String subtitle;
  final bool value;
  final ValueChanged<bool> onChanged;
  const _SwitchRow(
      {required this.title,
      required this.subtitle,
      required this.value,
      required this.onChanged});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Row(
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(title,
                  style: const TextStyle(
                      fontSize: 12.5, fontWeight: FontWeight.w600)),
              Text(subtitle,
                  style: TextStyle(
                      fontSize: 10,
                      color: dark ? Colors.white38 : Colors.black38)),
            ],
          ),
        ),
        Switch.adaptive(value: value, onChanged: onChanged),
      ],
    );
  }
}

class _SliderRow extends StatelessWidget {
  final String label;
  final String value;
  final double min, max, current;
  final int divisions;
  final ValueChanged<double> onChanged;
  final ValueChanged<double>? onChangeEnd;
  const _SliderRow(
      {required this.label,
      required this.value,
      required this.min,
      required this.max,
      required this.divisions,
      required this.current,
      required this.onChanged,
      this.onChangeEnd});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(children: [
          Text(label,
              style:
                  const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
          const Spacer(),
          Text(value,
              style: TextStyle(
                  fontSize: 11.5,
                  fontWeight: FontWeight.w700,
                  color: dark ? Colors.white70 : Colors.black54)),
        ]),
        Slider(
            value: current,
            min: min,
            max: max,
            divisions: divisions,
            onChanged: onChanged,
            onChangeEnd: onChangeEnd),
      ],
    );
  }
}

class _FlatAction extends StatelessWidget {
  final String text;
  final IconData icon;
  final VoidCallback onTap;
  const _FlatAction(
      {required this.text, required this.icon, required this.onTap});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return InkWell(
      borderRadius: BorderRadius.circular(10),
      onTap: onTap,
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
        child: Row(children: [
          Icon(icon, size: 15, color: dark ? Colors.white54 : Colors.black45),
          const SizedBox(width: 5),
          Text(text,
              style: TextStyle(
                  fontSize: 11, color: dark ? Colors.white54 : Colors.black45)),
        ]),
      ),
    );
  }
}

class _ConfirmDialog extends StatelessWidget {
  final String title, body, okText;
  const _ConfirmDialog(
      {required this.title, required this.body, required this.okText});
  @override
  Widget build(BuildContext context) {
    return Dialog(
      backgroundColor: Colors.transparent,
      elevation: 0,
      child: SizedBox(
        width: 380,
        child: LiquidGlass(
          radius: 22,
          padding: const EdgeInsets.all(22),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(title,
                  style: const TextStyle(
                      fontSize: 16, fontWeight: FontWeight.w700)),
              const SizedBox(height: 8),
              Text(body,
                  style: TextStyle(
                      fontSize: 12,
                      height: 1.6,
                      color: Theme.of(context).brightness == Brightness.dark
                          ? Colors.white54
                          : Colors.black45)),
              const SizedBox(height: 18),
              Row(
                mainAxisAlignment: MainAxisAlignment.end,
                children: [
                  TextButton(
                      onPressed: () => Navigator.pop(context, false),
                      child: const Text('再想想')),
                  const SizedBox(width: 8),
                  LiquidButton(
                      text: okText, onTap: () => Navigator.pop(context, true)),
                ],
              ),
            ],
          ),
        ),
      ),
    );
  }
}

/// 新建任务弹窗
class NewTaskDialog extends StatefulWidget {
  final String? initialUrl;
  const NewTaskDialog({super.key, this.initialUrl});
  @override
  State<NewTaskDialog> createState() => _NewTaskDialogState();
}

class _NewTaskDialogState extends State<NewTaskDialog> {
  late final TextEditingController _url =
      TextEditingController(text: widget.initialUrl ?? '');
  late final TextEditingController _name = TextEditingController();
  late final TextEditingController _dir = TextEditingController(
      text: Ui.downloadDir.value.isEmpty ? '' : Ui.downloadDir.value);
  int _conns = Ui.conns.value;
  String _kind = 'http';
  String _engine = Ui.engine.value;
  bool _inspecting = false;
  int _inspectSeq = 0;
  Timer? _inspectTimer;
  bool _xdmInspecting = false;
  int _xdmInspectSeq = 0;
  Timer? _xdmInspectTimer;
  Map<String, dynamic>? _xdmOptions;
  String _xdmSummary = '';
  String _xdmUrl = '';
  Map<String, dynamic>? _m3u8Options;
  String _m3u8Summary = '';
  String _m3u8Url = '';
  Map<String, dynamic>? _biliOptions;
  String _biliSummary = '';
  String _biliUrl = '';
  bool _ytDlpInspecting = false;
  int _ytDlpInspectSeq = 0;
  Timer? _ytDlpInspectTimer;
  Map<String, dynamic>? _ytDlpOptions;
  String _ytDlpSummary = '';
  String _ytDlpUrl = '';
  List<QueueInfo> _queues = const [];
  int _queueChoice = -1;
  Map<String, dynamic> _ghostGeneralCfg = const {};
  List<String> _recentFolders = const [];

  @override
  void initState() {
    super.initState();
    _queues = QwBridge.instance.queueList();
    final cfgRes = QwBridge.instance.generalConfigGet();
    if (cfgRes['success'] == true && cfgRes['config'] is Map) {
      _ghostGeneralCfg = Map<String, dynamic>.from(cfgRes['config'] as Map);
      _recentFolders =
          ((_ghostGeneralCfg['recentFolders'] as List?) ?? const [])
              .whereType<String>()
              .where((folder) => folder.trim().isNotEmpty)
              .toList();
      if (_engine == 'ghost') {
        if (_ghostGeneralCfg['useLastFolder'] == true) {
          final last =
              _ghostGeneralCfg['lastOutputFolder']?.toString().trim() ?? '';
          if (last.isNotEmpty) _dir.text = last;
        }
        // 对应上游 TaskOptions.subworkerCount 默认 cfg.preBlockNum（1–256）。
        final preBlock = _ghostGeneralCfg['preBlockNum'];
        if (preBlock is num) _conns = preBlock.toInt().clamp(1, 1024);
      }
    }
  }

  String _normFolder(String folder) {
    var value = folder.trim().replaceAll('\\', '/');
    while (value.length > 1 && value.endsWith('/')) {
      value = value.substring(0, value.length - 1);
    }
    return value;
  }

  void _rememberOutputFolder(String folder) {
    if (_engine != 'ghost' || _ghostGeneralCfg.isEmpty) return;
    final normalized = _normFolder(folder);
    final next = Map<String, dynamic>.from(_ghostGeneralCfg);
    next['lastOutputFolder'] = folder;
    final old =
        ((next['recentFolders'] as List?) ?? const []).whereType<String>();
    final merged = <String>[folder];
    for (final item in old) {
      if (_normFolder(item) != normalized) merged.add(item);
    }
    next['recentFolders'] = merged.take(20).toList();
    final res = QwBridge.instance.generalConfigSet(next);
    if (res['success'] == true && res['config'] is Map) {
      _ghostGeneralCfg = Map<String, dynamic>.from(res['config'] as Map);
      _recentFolders =
          ((_ghostGeneralCfg['recentFolders'] as List?) ?? const [])
              .whereType<String>()
              .toList();
    }
  }

  @override
  void dispose() {
    _inspectSeq++;
    _inspectTimer?.cancel();
    _xdmInspectSeq++;
    _xdmInspectTimer?.cancel();
    _ytDlpInspectSeq++;
    _ytDlpInspectTimer?.cancel();
    _url.dispose();
    _name.dispose();
    _dir.dispose();
    super.dispose();
  }

  Future<String> _resolveDir() async {
    var dir = _dir.text.trim();
    if (dir.isEmpty) {
      final d = await getDownloadsDirectory();
      dir = d?.path ?? Directory.current.path;
      Ui.downloadDir.value = dir;
      _dir.text = dir;
    }
    return dir;
  }

  Future<void> _inspectM3u8() async {
    final url = _url.text.trim();
    if (url.isEmpty ||
        !(url.startsWith('http://') || url.startsWith('https://'))) {
      ScaffoldMessenger.of(context)
          .showSnackBar(const SnackBar(content: Text('请输入 http/https 开头的链接')));
      return;
    }
    final dir = await _resolveDir();
    if (!mounted) return;
    var name = _name.text.trim();
    if (name.isEmpty) name = _guessName(url);
    final start = QwBridge.instance.m3u8InspectStart(url, dir, name);
    if (start['success'] != true) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(start['message']?.toString() ?? '解析启动失败')));
      }
      return;
    }
    _inspectSeq++;
    final seq = _inspectSeq;
    _inspectTimer?.cancel();
    setState(() {
      _inspecting = true;
      _m3u8Options = null;
      _m3u8Summary = '';
      _m3u8Url = '';
    });
    var ticks = 0;
    _inspectTimer =
        Timer.periodic(const Duration(milliseconds: 250), (timer) async {
      if (!mounted || seq != _inspectSeq) {
        timer.cancel();
        return;
      }
      ticks++;
      if (ticks > 120) {
        timer.cancel();
        setState(() => _inspecting = false);
        ScaffoldMessenger.of(context)
            .showSnackBar(const SnackBar(content: Text('解析清单超时，请稍后重试')));
        return;
      }
      final poll = QwBridge.instance.m3u8InspectPoll();
      if (poll['success'] != true || poll['running'] == true) return;
      timer.cancel();
      final result = poll['result'];
      if (!mounted || seq != _inspectSeq) return;
      setState(() => _inspecting = false);
      if (result is! Map) return;
      final res = result.cast<String, dynamic>();
      if (res['success'] == true && res['matched'] == true) {
        final picked = await showM3u8OptionsDialog(context, res);
        if (picked == null || !mounted) return;
        final draft = res['draft'] is Map
            ? (res['draft'] as Map).cast<String, dynamic>()
            : const <String, dynamic>{};
        final summary = draft['summary']?.toString() ?? '';
        setState(() {
          _m3u8Options = picked;
          _m3u8Summary = summary;
          _m3u8Url = url;
        });
      } else if (res['matched'] == false) {
        ScaffoldMessenger.of(context).showSnackBar(
            const SnackBar(content: Text('未识别为 M3U8/DASH 链接，将按普通任务处理')));
      } else {
        ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(res['message']?.toString() ?? '解析失败')));
      }
    });
  }

  bool _isYouTubeUrl(String url) {
    final host = Uri.tryParse(url.trim())?.host.toLowerCase() ?? '';
    return host == 'youtube.com' ||
        host.endsWith('.youtube.com') ||
        host == 'youtu.be';
  }

  Future<void> _inspectYtDlp() async {
    final url = _url.text.trim();
    if (url.isEmpty || !_isYouTubeUrl(url)) {
      ScaffoldMessenger.of(context)
          .showSnackBar(const SnackBar(content: Text('请输入 YouTube 视频链接')));
      return;
    }
    final start = QwBridge.instance.ytDlpInspectStart(url);
    if (start['success'] != true) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(start['message']?.toString() ?? '解析启动失败')));
      }
      return;
    }
    _ytDlpInspectSeq++;
    final seq = _ytDlpInspectSeq;
    _ytDlpInspectTimer?.cancel();
    setState(() {
      _ytDlpInspecting = true;
      _ytDlpOptions = null;
      _ytDlpSummary = '';
      _ytDlpUrl = '';
    });
    var ticks = 0;
    _ytDlpInspectTimer =
        Timer.periodic(const Duration(milliseconds: 300), (timer) async {
      if (!mounted || seq != _ytDlpInspectSeq) {
        timer.cancel();
        return;
      }
      ticks++;
      if (ticks > 300) {
        timer.cancel();
        setState(() => _ytDlpInspecting = false);
        ScaffoldMessenger.of(context)
            .showSnackBar(const SnackBar(content: Text('解析 YouTube 格式超时，请稍后重试')));
        return;
      }
      final poll = QwBridge.instance.ytDlpInspectPoll();
      if (poll['success'] != true || poll['running'] == true) return;
      timer.cancel();
      final result = poll['result'];
      if (!mounted || seq != _ytDlpInspectSeq) return;
      setState(() => _ytDlpInspecting = false);
      if (result is! Map) return;
      final res = result.cast<String, dynamic>();
      if (res['success'] == true && res['inspection'] is Map) {
        final picked = await showYtDlpOptionsDialog(context, res);
        if (picked == null || !mounted) return;
        final options = picked['options'] is Map
            ? (picked['options'] as Map).cast<String, dynamic>()
            : const <String, dynamic>{};
        setState(() {
          _ytDlpOptions = options;
          _ytDlpSummary = picked['summary']?.toString() ?? '';
          _ytDlpUrl = url;
        });
      } else {
        ScaffoldMessenger.of(context).showSnackBar(SnackBar(
            content: Text(res['message']?.toString() ?? '解析失败（请确认已安装 yt-dlp 与 FFmpeg）')));
      }
    });
  }

  Future<void> _inspectXdm() async {
    final url = _url.text.trim();
    if (url.isEmpty ||
        !(url.startsWith('http://') || url.startsWith('https://'))) {
      ScaffoldMessenger.of(context)
          .showSnackBar(const SnackBar(content: Text('请输入 http/https 开头的链接')));
      return;
    }
    final start = QwBridge.instance.xdmStreamInspectStart(url);
    if (start['success'] != true) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(start['message']?.toString() ?? '解析启动失败')));
      }
      return;
    }
    _xdmInspectSeq++;
    final seq = _xdmInspectSeq;
    _xdmInspectTimer?.cancel();
    setState(() {
      _xdmInspecting = true;
      _xdmOptions = null;
      _xdmSummary = '';
      _xdmUrl = '';
    });
    var ticks = 0;
    _xdmInspectTimer =
        Timer.periodic(const Duration(milliseconds: 250), (timer) async {
      if (!mounted || seq != _xdmInspectSeq) {
        timer.cancel();
        return;
      }
      ticks++;
      if (ticks > 240) {
        timer.cancel();
        setState(() => _xdmInspecting = false);
        ScaffoldMessenger.of(context)
            .showSnackBar(const SnackBar(content: Text('解析 XDM 清单超时，请稍后重试')));
        return;
      }
      final poll = QwBridge.instance.xdmStreamInspectPoll();
      if (poll['success'] != true || poll['running'] == true) return;
      timer.cancel();
      final result = poll['result'];
      if (!mounted || seq != _xdmInspectSeq) return;
      setState(() => _xdmInspecting = false);
      if (result is! Map) return;
      final res = result.cast<String, dynamic>();
      if (res['success'] == true && res['inspection'] is Map) {
        final picked = await showXdmOptionsDialog(context, res);
        if (picked == null || !mounted) return;
        final options = picked['options'] is Map
            ? (picked['options'] as Map).cast<String, dynamic>()
            : const <String, dynamic>{};
        setState(() {
          _xdmOptions = options;
          _xdmSummary = picked['summary']?.toString() ?? '';
          _xdmUrl = url;
        });
      } else {
        ScaffoldMessenger.of(context).showSnackBar(SnackBar(
            content:
                Text(res['message']?.toString() ?? '解析失败（仅 HLS/DASH 支持画质选择）')));
      }
    });
  }

  bool _isBiliUrl(String url) {
    final host = Uri.tryParse(url.trim())?.host.toLowerCase() ?? '';
    return host == 'bilibili.com' ||
        host.endsWith('.bilibili.com') ||
        host == 'b23.tv' ||
        host.endsWith('.b23.tv') ||
        host == 'bili2233.cn' ||
        host.endsWith('.bili2233.cn');
  }

  Future<void> _inspectBili() async {
    final url = _url.text.trim();
    if (url.isEmpty ||
        !(url.startsWith('http://') || url.startsWith('https://'))) {
      ScaffoldMessenger.of(context)
          .showSnackBar(const SnackBar(content: Text('请输入 http/https 开头的链接')));
      return;
    }
    final dir = await _resolveDir();
    if (!mounted) return;
    final name = _name.text.trim();
    final start = QwBridge.instance.biliInspectStart(url, dir, name);
    if (start['success'] != true) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(start['message']?.toString() ?? '解析启动失败')));
      }
      return;
    }
    _inspectSeq++;
    final seq = _inspectSeq;
    _inspectTimer?.cancel();
    setState(() {
      _inspecting = true;
      _biliOptions = null;
      _biliSummary = '';
      _biliUrl = '';
    });
    var ticks = 0;
    _inspectTimer =
        Timer.periodic(const Duration(milliseconds: 250), (timer) async {
      if (!mounted || seq != _inspectSeq) {
        timer.cancel();
        return;
      }
      ticks++;
      if (ticks > 160) {
        timer.cancel();
        setState(() => _inspecting = false);
        ScaffoldMessenger.of(context).showSnackBar(
            const SnackBar(content: Text('解析 Bilibili 链接超时，请稍后重试')));
        return;
      }
      final poll = QwBridge.instance.biliInspectPoll();
      if (poll['success'] != true || poll['running'] == true) return;
      timer.cancel();
      final result = poll['result'];
      if (!mounted || seq != _inspectSeq) return;
      setState(() => _inspecting = false);
      if (result is! Map) return;
      final res = result.cast<String, dynamic>();
      if (res['success'] == true && res['matched'] == true) {
        final picked = await showBiliOptionsDialog(context, res);
        if (picked == null || !mounted) return;
        final pages =
            picked['pages'] is List ? picked['pages'] as List : const [];
        final selected =
            pages.where((p) => p is Map && p['selected'] == true).length;
        final baseName = picked['baseName']?.toString() ?? '';
        setState(() {
          _biliOptions = picked;
          _biliSummary =
              '${baseName.isEmpty ? (res['name']?.toString() ?? '') : baseName} · 已选 $selected/${pages.length}';
          _biliUrl = url;
        });
      } else if (res['matched'] == false) {
        ScaffoldMessenger.of(context).showSnackBar(
            const SnackBar(content: Text('未识别为 Bilibili 链接，将按普通任务处理')));
      } else {
        ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(res['message']?.toString() ?? '解析失败')));
      }
    });
  }

  String _guessName(String url) {
    final p = Uri.tryParse(url.trim());
    if (p == null) return '';
    final last = p.pathSegments.isEmpty ? '' : p.pathSegments.last;
    return last.isEmpty ? '' : Uri.decodeComponent(last);
  }

  String _engineLabel(String id) {
    final e = Ui.engines
        .firstWhere((x) => x.id == id, orElse: () => Ui.engines.first);
    return '${e.letter} · ${e.name}';
  }

  Future<void> _submit() async {
    final url = _url.text.trim();
    if (url.isEmpty ||
        !(url.startsWith('http://') || url.startsWith('https://'))) {
      ScaffoldMessenger.of(context)
          .showSnackBar(const SnackBar(content: Text('请输入 http/https 开头的链接')));
      return;
    }
    final dir = await _resolveDir();
    if (!mounted) return;
    var name = _name.text.trim();
    if (name.isEmpty) name = _guessName(url);
    if (name.isEmpty)
      name = 'download-${DateTime.now().millisecondsSinceEpoch}';
    final useBili = _engine == 'ghost' &&
        _kind == 'http' &&
        _biliOptions != null &&
        _biliUrl == url;
    final useYtDlp = _engine == 'ghost' &&
        _kind == 'http' &&
        !useBili &&
        _ytDlpOptions != null &&
        _ytDlpUrl == url;
    final useM3u8 = _engine == 'ghost' &&
        _kind == 'http' &&
        !useBili &&
        !useYtDlp &&
        _m3u8Options != null &&
        _m3u8Url == url;
    final useXdm = _engine == 'xdm' &&
        _kind == 'http' &&
        _xdmOptions != null &&
        _xdmUrl == url;
    if (useXdm) {
      final res = QwBridge.instance.addXdmTask(
        url: url,
        dir: dir,
        name: name,
        conns: _conns,
        kind: _kind,
        options: _xdmOptions,
        queueId: _queueChoice >= 0 ? _queueChoice : null,
      );
      if (res['ok'] != true) {
        if (mounted) {
          ScaffoldMessenger.of(context).showSnackBar(
              SnackBar(content: Text(res['error']?.toString() ?? '创建任务失败')));
        }
        return;
      }
    } else if (useYtDlp) {
      final res = QwBridge.instance.addGhostYtDlpTask(
        url: url,
        dir: dir,
        name: name,
        conns: _conns,
        options: _ytDlpOptions!,
        queueId: _queueChoice >= 0 ? _queueChoice : null,
      );
      if (res['ok'] != true) {
        if (mounted) {
          ScaffoldMessenger.of(context).showSnackBar(
              SnackBar(content: Text(res['error']?.toString() ?? '创建任务失败')));
        }
        return;
      }
    } else if (useBili) {
      final res = QwBridge.instance.addGhostBiliTask(
        url: url,
        dir: dir,
        name: name,
        conns: _conns,
        options: _biliOptions!,
        queueId: _queueChoice >= 0 ? _queueChoice : null,
      );
      if (res['ok'] != true) {
        if (mounted) {
          ScaffoldMessenger.of(context).showSnackBar(
              SnackBar(content: Text(res['error']?.toString() ?? '创建任务失败')));
        }
        return;
      }
    } else if (useM3u8) {
      final res = QwBridge.instance.addGhostM3u8Task(
        url: url,
        dir: dir,
        name: name,
        conns: _conns,
        options: _m3u8Options!,
        queueId: _queueChoice >= 0 ? _queueChoice : null,
      );
      if (res['ok'] != true) {
        if (mounted) {
          ScaffoldMessenger.of(context).showSnackBar(
              SnackBar(content: Text(res['error']?.toString() ?? '创建任务失败')));
        }
        return;
      }
    } else if (_engine == 'idm') {
      final res = QwBridge.instance.addIdmTask(
        url: url,
        dir: dir,
        name: name,
        conns: _conns,
        kind: _kind,
        options: const <String, dynamic>{},
        queueId: _queueChoice >= 0 ? _queueChoice : null,
      );
      if (res['ok'] != true) {
        if (mounted) {
          ScaffoldMessenger.of(context).showSnackBar(
              SnackBar(content: Text(res['error']?.toString() ?? '创建 IDM 任务失败')));
        }
        return;
      }
    } else if (_queueChoice >= 0) {
      final res = QwBridge.instance.addQueued(
        url: url,
        dir: dir,
        name: name,
        conns: _conns,
        kind: _kind,
        engine: _engine,
        queueId: _queueChoice,
      );
      if (res['ok'] != true) {
        if (mounted) {
          ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(res['error']?.toString() ?? '加入队列失败')),
          );
        }
        return;
      }
    } else {
      QwBridge.instance.add(
          url: url,
          dir: dir,
          name: name,
          conns: _conns,
          kind: _kind,
          engine: _engine);
    }
    _rememberOutputFolder(dir);
    if (mounted) Navigator.pop(context, true);
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final hint = dark ? Colors.white38 : Colors.black38;
    InputDecoration deco(String label) => InputDecoration(
          labelText: label,
          labelStyle: TextStyle(fontSize: 11.5, color: hint),
          isDense: true,
          contentPadding:
              const EdgeInsets.symmetric(horizontal: 12, vertical: 13),
          enabledBorder: OutlineInputBorder(
            borderRadius: BorderRadius.circular(11),
            borderSide: BorderSide(
                color: dark
                    ? Colors.white.withOpacity(0.10)
                    : Colors.black.withOpacity(0.09)),
          ),
          focusedBorder: OutlineInputBorder(
            borderRadius: BorderRadius.circular(11),
            borderSide: const BorderSide(color: Color(0xFF4B96FF), width: 1.2),
          ),
        );

    return Dialog(
      backgroundColor: Colors.transparent,
      elevation: 0,
      child: SizedBox(
        width: 500,
        child: LiquidGlass(
          radius: 24,
          padding: const EdgeInsets.all(22),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(children: [
                const Icon(Icons.add_circle_outline_rounded,
                    size: 18, color: Color(0xFF4B96FF)),
                const SizedBox(width: 8),
                const Text('新建下载任务',
                    style:
                        TextStyle(fontSize: 17, fontWeight: FontWeight.w700)),
                const Spacer(),
                IconButton(
                    onPressed: () => Navigator.pop(context),
                    icon: const Icon(Icons.close_rounded, size: 17)),
              ]),
              const SizedBox(height: 14),
              TextField(
                  controller: _url,
                  autofocus: true,
                  decoration: deco('下载链接（http / https）'),
                  style: const TextStyle(fontSize: 12),
                  onChanged: (v) {
                    if (_name.text.isEmpty) {
                      final g = _guessName(v);
                      if (g.isNotEmpty) _name.text = g;
                    }
                    if (_m3u8Options != null && _m3u8Url != v.trim()) {
                      _m3u8Options = null;
                      _m3u8Summary = '';
                      _m3u8Url = '';
                    }
                    if (_biliOptions != null && _biliUrl != v.trim()) {
                      _biliOptions = null;
                      _biliSummary = '';
                      _biliUrl = '';
                    }
                    if (_xdmOptions != null && _xdmUrl != v.trim()) {
                      _xdmOptions = null;
                      _xdmSummary = '';
                      _xdmUrl = '';
                    }
                    if (_ytDlpOptions != null && _ytDlpUrl != v.trim()) {
                      _ytDlpOptions = null;
                      _ytDlpSummary = '';
                      _ytDlpUrl = '';
                    }
                    setState(() {});
                  }),
              const SizedBox(height: 10),
              Row(children: [
                Expanded(
                    child: TextField(
                        controller: _name,
                        decoration: deco('文件名（留空自动识别）'),
                        style: const TextStyle(fontSize: 12))),
                const SizedBox(width: 10),
                Expanded(
                    child: TextField(
                        controller: _dir,
                        decoration: deco('保存目录'),
                        style: const TextStyle(fontSize: 12))),
              ]),
              if (_engine == 'ghost' && _recentFolders.isNotEmpty)
                Padding(
                  padding: const EdgeInsets.only(top: 8),
                  child: SizedBox(
                    height: 30,
                    child: ListView.separated(
                      scrollDirection: Axis.horizontal,
                      itemCount:
                          _recentFolders.length > 5 ? 5 : _recentFolders.length,
                      separatorBuilder: (_, __) => const SizedBox(width: 6),
                      itemBuilder: (_, index) {
                        final folder = _recentFolders[index];
                        return InkWell(
                          borderRadius: BorderRadius.circular(8),
                          onTap: () => setState(() => _dir.text = folder),
                          child: Container(
                            constraints: const BoxConstraints(maxWidth: 210),
                            padding: const EdgeInsets.symmetric(horizontal: 8),
                            alignment: Alignment.center,
                            decoration: BoxDecoration(
                              borderRadius: BorderRadius.circular(8),
                              border: Border.all(
                                  color:
                                      dark ? Colors.white12 : Colors.black12),
                            ),
                            child:
                                Row(mainAxisSize: MainAxisSize.min, children: [
                              Icon(Icons.folder_outlined,
                                  size: 13, color: hint),
                              const SizedBox(width: 4),
                              Flexible(
                                  child: Text(folder,
                                      maxLines: 1,
                                      overflow: TextOverflow.ellipsis,
                                      style: TextStyle(
                                          fontSize: 10.5,
                                          color: dark
                                              ? Colors.white60
                                              : Colors.black54))),
                            ]),
                          ),
                        );
                      },
                    ),
                  ),
                ),
              const SizedBox(height: 14),
              Row(children: [
                _KindChip(
                    text: '普通直链',
                    selected: _kind == 'http',
                    onTap: () => setState(() => _kind = 'http')),
                const SizedBox(width: 8),
                _KindChip(
                    text: '视频（yt-dlp）',
                    selected: _kind == 'video',
                    onTap: () => setState(() => _kind = 'video')),
                const Spacer(),
                Text(_engineLabel(_engine),
                    style: TextStyle(
                        fontSize: 11,
                        color: dark ? Colors.white60 : Colors.black54)),
              ]),
              Padding(
                padding: const EdgeInsets.only(top: 10),
                child: Row(children: [
                  Icon(Icons.queue_rounded, size: 14, color: hint),
                  const SizedBox(width: 6),
                  Expanded(
                    child: DropdownButton<int>(
                      value: _queueChoice,
                      isExpanded: true,
                      isDense: true,
                      underline: const SizedBox.shrink(),
                      style: TextStyle(
                          fontSize: 11.5,
                          color: dark ? Colors.white : Colors.black87),
                      dropdownColor:
                          dark ? const Color(0xFF1B1F27) : Colors.white,
                      items: [
                        const DropdownMenuItem(
                          value: -1,
                          child: Text('立即下载（不加入队列）'),
                        ),
                        ..._queues.map((q) => DropdownMenuItem(
                              value: q.id,
                              child: Text(
                                '加入队列：${q.name}${q.isActive ? '（运行中）' : '（未启动，等待队列开始）'}',
                                overflow: TextOverflow.ellipsis,
                              ),
                            )),
                      ],
                      onChanged: (v) => setState(() => _queueChoice = v ?? -1),
                    ),
                  ),
                ]),
              ),
              if (_kind == 'http')
                Slider(
                    value: _conns.toDouble(),
                    min: 1,
                    max: 1024,
                    divisions: 127,
                    onChanged: (v) => setState(() => _conns = v.round())),
              if (_engine == 'ghost' && _kind == 'http') ...[
                Builder(builder: (context) {
                  final urlText = _url.text.trim();
                  final biliUrl = _isBiliUrl(urlText);
                  final ytDlpUrl = _isYouTubeUrl(urlText);
                  final activeOptions = biliUrl
                      ? _biliOptions
                      : (ytDlpUrl ? _ytDlpOptions : _m3u8Options);
                  final summary = biliUrl
                      ? _biliSummary
                      : (ytDlpUrl ? _ytDlpSummary : _m3u8Summary);
                  final inspecting =
                      biliUrl ? false : (ytDlpUrl ? _ytDlpInspecting : _inspecting);
                  final hintText = biliUrl
                      ? 'Bilibili 链接可先解析，编辑选集、画质音质、字幕弹幕与裁剪。'
                      : (ytDlpUrl
                          ? 'YouTube 链接可先解析，选择视频/音频格式、字幕、封面与裁剪区间。'
                          : 'M3U8 / DASH / 直播链接可先解析，编辑轨道、字幕、裁剪、解密密钥与录制限制。');
                  final statusText = biliUrl
                      ? (activeOptions != null
                          ? '已配置 Bilibili 选项${summary.isEmpty ? '' : '：$summary'}'
                          : hintText)
                      : (ytDlpUrl
                          ? (activeOptions != null
                              ? '已配置 YouTube 选项${summary.isEmpty ? '' : '：$summary'}'
                              : hintText)
                          : (activeOptions != null
                              ? '已配置 M3U8 选项${summary.isEmpty ? '' : '：$summary'}'
                              : hintText));
                  return Row(children: [
                    Expanded(
                      child: Text(
                        statusText,
                        style: TextStyle(
                            fontSize: 10,
                            color: activeOptions != null
                                ? const Color(0xFF4B96FF)
                                : hint),
                      ),
                    ),
                    const SizedBox(width: 8),
                    if (inspecting)
                      const Padding(
                        padding: EdgeInsets.symmetric(horizontal: 10),
                        child: SizedBox(
                            width: 16,
                            height: 16,
                            child: CircularProgressIndicator(strokeWidth: 2)),
                      )
                    else
                      TextButton.icon(
                        onPressed: biliUrl
                            ? _inspectBili
                            : (ytDlpUrl ? _inspectYtDlp : _inspectM3u8),
                        icon: const Icon(Icons.tune_rounded, size: 14),
                        label: Text(
                          activeOptions == null
                              ? (biliUrl
                                  ? '解析 Bili 选项'
                                  : (ytDlpUrl ? '解析 YouTube 选项' : '解析选项'))
                              : '重编选项',
                          style: const TextStyle(fontSize: 11),
                        ),
                        style: TextButton.styleFrom(
                          padding: const EdgeInsets.symmetric(
                              horizontal: 8, vertical: 4),
                          minimumSize: const Size(0, 30),
                          tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                        ),
                      ),
                  ]);
                }),
              ],
              if (_engine == 'xdm' && _kind == 'http') ...[
                Row(children: [
                  Expanded(
                    child: Text(
                      _xdmOptions != null
                          ? '已选择 XDM 画质${_xdmSummary.isEmpty ? '' : '：$_xdmSummary'}'
                          : 'XDM 支持 HLS / DASH 流式任务，可先解析并选择画质与音轨（默认自动最高）。',
                      style: TextStyle(
                        fontSize: 10,
                        color: _xdmOptions != null
                            ? const Color(0xFF4B96FF)
                            : hint,
                      ),
                    ),
                  ),
                  const SizedBox(width: 8),
                  if (_xdmInspecting)
                    const Padding(
                      padding: EdgeInsets.symmetric(horizontal: 10),
                      child: SizedBox(
                          width: 16,
                          height: 16,
                          child: CircularProgressIndicator(strokeWidth: 2)),
                    )
                  else
                    TextButton.icon(
                      onPressed: _inspectXdm,
                      icon: const Icon(Icons.high_quality_rounded, size: 14),
                      label: Text(_xdmOptions == null ? '解析画质' : '重选画质',
                          style: const TextStyle(fontSize: 11)),
                      style: TextButton.styleFrom(
                        padding: const EdgeInsets.symmetric(
                            horizontal: 8, vertical: 4),
                        minimumSize: const Size(0, 30),
                        tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                      ),
                    ),
                ]),
              ],
              const SizedBox(height: 4),
              Row(children: [
                Text(
                    _kind == 'video'
                        ? '视频任务由 yt-dlp 处理，支持 B 站/YouTube 等上千站点。'
                        : '8～16 最稳；64 以上属于极限档，只有服务器不限流才有意义，1024 基本一定会被限流或封 IP。',
                    style: TextStyle(fontSize: 10, color: hint)),
                const Spacer(),
                LiquidButton(
                    text: '开始下载',
                    icon: Icons.arrow_downward_rounded,
                    onTap: _submit),
              ]),
            ],
          ),
        ),
      ),
    );
  }
}

class _KindChip extends StatelessWidget {
  final String text;
  final bool selected;
  final VoidCallback onTap;
  const _KindChip(
      {required this.text, required this.selected, required this.onTap});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return GestureDetector(
      onTap: onTap,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(8),
          color: selected
              ? const Color(0xFF2F7BFF).withOpacity(dark ? 0.2 : 0.10)
              : Colors.transparent,
          border: Border.all(
              color: selected
                  ? const Color(0xFF4B96FF).withOpacity(0.5)
                  : (dark ? Colors.white12 : Colors.black12)),
        ),
        child: Text(text,
            style: TextStyle(
                fontSize: 10.5,
                color: selected
                    ? const Color(0xFF4B96FF)
                    : (dark ? Colors.white54 : Colors.black54))),
      ),
    );
  }
}

/// 主壳：背景、页面容器、悬浮 Dock
class MainShell extends StatefulWidget {
  const MainShell({super.key});
  @override
  State<MainShell> createState() => _MainShellState();
}

class _MainShellState extends State<MainShell> with WindowListener {
  Timer? _tickerTimer;
  Timer? _roundTimer;
  final Stopwatch _clock = Stopwatch();
  bool _animPaused = false;
  final PageController _page = PageController();
  int _index = 0;
  Timer? _clip;
  Timer? _queueEvents;
  String _lastClip = '';

  @override
  void initState() {
    super.initState();
    _clock.start();
    _syncTicker();
    for (final a in Ui.anims) {
      Ui.on(a.key).addListener(_onAnimChanged);
    }
    if (Platform.isWindows) {
      try {
        windowManager.addListener(this);
      } catch (_) {}
    }
    _clip =
        Timer.periodic(const Duration(seconds: 2), (_) => _watchClipboard());
    _queueEvents = Timer.periodic(
        const Duration(milliseconds: 700), (_) => _watchQueueEvents());
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || !Platform.isWindows) return;
      QwBridge.instance.roundWindow(34);
    });
    WidgetsBinding.instance.addPostFrameCallback((_) => _startupPasswordGate());
  }

  /// 管家同款：密码保护开启后，每次打开主程序先验证身份。
  Future<void> _startupPasswordGate() async {
    final st = QwBridge.instance.passwordState();
    if (st['success'] != true || st['data'] is! Map) return;
    final enabled = (st['data'] as Map)['enabled'] == true;
    if (!enabled || !mounted) return;
    final ctrl = TextEditingController();
    var err = '';
    final ok = await showDialog<bool>(
      context: context,
      barrierDismissible: false,
      builder: (ctx) => StatefulBuilder(
        builder: (ctx, setS) => AlertDialog(
          title: const Text('需要验证身份'),
          content: Column(mainAxisSize: MainAxisSize.min, children: [
            const Text('密码保护已开启，请输入密码打开 QW 下载管理器。'),
            const SizedBox(height: 10),
            TextField(
              controller: ctrl,
              obscureText: true,
              autofocus: true,
              decoration: InputDecoration(
                  hintText: '输入密码',
                  isDense: true,
                  errorText: err.isEmpty ? null : err),
            ),
          ]),
          actions: [
            TextButton(
                onPressed: () => Navigator.pop(ctx, false),
                child: const Text('退出')),
            FilledButton(
              onPressed: () {
                final r = QwBridge.instance.passwordVerify(ctrl.text);
                if (r['success'] == true) {
                  Navigator.pop(ctx, true);
                } else {
                  setS(() => err = r['message']?.toString() ?? '密码错误');
                }
              },
              child: const Text('验证'),
            ),
          ],
        ),
      ),
    );
    ctrl.dispose();
    if (ok != true && mounted) exit(0);
  }

  bool _allowClose = false;

  @override
  void onWindowClose() async {
    if (_allowClose) return;
    final st = QwBridge.instance.passwordState();
    final enabled = st['success'] == true &&
        st['data'] is Map &&
        (st['data'] as Map)['enabled'] == true;
    if (enabled && mounted) {
      final ctrl = TextEditingController();
      var err = '';
      final ok = await showDialog<bool>(
        context: context,
        barrierDismissible: false,
        builder: (ctx) => StatefulBuilder(
          builder: (ctx, setS) => AlertDialog(
            title: const Text('退出需要验证'),
            content: Column(mainAxisSize: MainAxisSize.min, children: [
              const Text('密码保护已开启，输入密码后才能退出。'),
              const SizedBox(height: 10),
              TextField(
                controller: ctrl,
                obscureText: true,
                autofocus: true,
                decoration: InputDecoration(
                    hintText: '输入密码',
                    isDense: true,
                    errorText: err.isEmpty ? null : err),
              ),
            ]),
            actions: [
              TextButton(
                  onPressed: () => Navigator.pop(ctx, false),
                  child: const Text('取消')),
              FilledButton(
                onPressed: () {
                  final r = QwBridge.instance.passwordVerify(ctrl.text);
                  if (r['success'] == true) {
                    Navigator.pop(ctx, true);
                  } else {
                    setS(() => err = r['message']?.toString() ?? '密码错误');
                  }
                },
                child: const Text('退出'),
              ),
            ],
          ),
        ),
      );
      ctrl.dispose();
      if (ok != true) return;
    }
    _allowClose = true;
    try {
      await windowManager.setPreventClose(false);
      await windowManager.destroy();
    } catch (_) {}
    exit(0);
  }

  void _watchQueueEvents() {
    if (!mounted) return;
    final events = QwBridge.instance.queueTakeEvents();
    if (events.isEmpty) return;
    final names = {
      for (final q in QwBridge.instance.queueList()) q.id: q.name,
    };
    final messages = <String>[];
    for (final event in events) {
      final name = names[event.queueId] ?? '队列 ${event.queueId}';
      if (event.startTimeReached) {
        messages.add(event.wasActive
            ? '队列「$name」到达定时开始时间（已处于激活状态）'
            : '队列「$name」到达定时开始时间，已自动启动');
      } else if (event.endTimeReached) {
        messages.add(event.wasActive
            ? '队列「$name」到达定时结束时间，已自动停止'
            : '队列「$name」到达定时结束时间（未激活）');
      } else if (event.becameEmpty) {
        messages.add('队列「$name」已变空');
      }
    }
    if (messages.isEmpty) return;
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(messages.join('\n'))));
  }

  void _watchClipboard() {
    if (!Ui.clipboardWatch.value) return;
    if (_index != 0) return;
    final t = QwBridge.instance.clipboard().trim();
    if (t.isEmpty || t == _lastClip) return;
    if (!(t.startsWith('http://') || t.startsWith('https://'))) return;
    _lastClip = t;
    if (!mounted) return;
    ScaffoldMessenger.of(context).showSnackBar(
      SnackBar(
        duration: const Duration(seconds: 5),
        content:
            Text('剪贴板里有一个链接：${t.length > 48 ? '${t.substring(0, 48)}…' : t}'),
        action: SnackBarAction(label: '下载', onPressed: () => _newTask(t)),
      ),
    );
  }

  Future<void> _newTask([String? url]) async {
    final ok = await showDialog<bool>(
      context: context,
      barrierColor: Colors.black.withOpacity(0.36),
      builder: (c) => NewTaskDialog(initialUrl: url),
    );
    if (ok == true) setState(() {});
  }

  /// 管家同款：不再用 Ticker，改成按需定时器。
  /// Ticker 一旦 start，引擎会持续按刷新率出帧，动画全关也停不下来；
  /// 这里只在真正有「按帧动画」开着、且窗口在前台时才走一格。
  /// 30fps 对这些 6–60 秒级的慢变化足够，整窗重绘次数直接减半。
  void _syncTicker() {
    final need = Ui.perFrameActive && !_animPaused;
    if (need && _tickerTimer == null) {
      _tickerTimer = Timer.periodic(const Duration(milliseconds: 33), (_) {
        if (!Ui.tick.hasSubscribers) return;
        Ui.tick.value = _clock.elapsedMicroseconds / 1000000.0;
      });
    } else if (!need && _tickerTimer != null) {
      _tickerTimer!.cancel();
      _tickerTimer = null;
    }
  }

  void _onAnimChanged() {
    _syncTicker();
    if (mounted) setState(() {});
  }

  void _resumeAnim() {
    final v = _clock.elapsedMicroseconds / 1000000.0;
    if ((v - Ui.tick.value).abs() > 0.001) Ui.tick.value = v;
    if (mounted) setState(() {});
  }

  @override
  void onWindowMinimize() {
    _animPaused = true;
    _syncTicker();
  }

  @override
  void onWindowBlur() {
    _animPaused = true;
    _syncTicker();
  }

  @override
  void onWindowRestore() {
    _animPaused = false;
    _resumeAnim();
    _syncTicker();
  }

  @override
  void onWindowFocus() {
    _animPaused = false;
    _resumeAnim();
    _syncTicker();
  }

  /// 窗口大小变化后重新裁 HWND region；120ms 防抖，拖动边缘时不会每帧建 region。
  void _roundWindowSoon() {
    if (!Platform.isWindows) return;
    _roundTimer?.cancel();
    _roundTimer = Timer(const Duration(milliseconds: 120), () {
      if (!mounted) return;
      QwBridge.instance.roundWindow(34);
    });
  }

  @override
  void onWindowResize() => _roundWindowSoon();

  @override
  void onWindowResized() => _roundWindowSoon();

  @override
  void onWindowMaximize() {
    if (Platform.isWindows) QwBridge.instance.clearWindowRegion();
  }

  @override
  void onWindowUnmaximize() => _roundWindowSoon();

  void _go(int i) {
    setState(() => _index = i);
    if (Ui.isOn('pageTransition')) {
      _page.animateToPage(i,
          duration: const Duration(milliseconds: 300), curve: Ui.soft);
    } else {
      _page.jumpToPage(i);
    }
  }

  @override
  void dispose() {
    _tickerTimer?.cancel();
    _roundTimer?.cancel();
    _clock.stop();
    for (final a in Ui.anims) {
      Ui.on(a.key).removeListener(_onAnimChanged);
    }
    if (Platform.isWindows) {
      try {
        windowManager.removeListener(this);
      } catch (_) {}
    }
    _clip?.cancel();
    _queueEvents?.cancel();
    _page.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final mat = Ui.material.value;
    final translucent =
        mat == 'auto' || mat == 'mica' || mat == 'glass' || mat == 'aero';
    final bg = dark
        ? const [Color(0xFF0E1219), Color(0xFF101722), Color(0xFF0B1016)]
        : const [Color(0xFFF3F6FB), Color(0xFFEDF2FA), Color(0xFFF7F9FC)];
    return Scaffold(
      backgroundColor: Colors.transparent,
      body: Stack(
        children: [
          Positioned.fill(
            child: DecoratedBox(
              decoration: BoxDecoration(
                gradient: LinearGradient(
                  begin: Alignment.topLeft,
                  end: Alignment.bottomRight,
                  colors: translucent
                      ? bg
                          .map((c) => c.withOpacity(dark ? 0.78 : 0.86))
                          .toList()
                      : bg,
                ),
              ),
            ),
          ),
          const Positioned.fill(child: AuroraFlow()),
          const Positioned(
              top: -90,
              left: -60,
              child:
                  FloatingBlob(color: Color(0xFF2F7BFF), size: 340, phase: 0)),
          const Positioned(
              bottom: -110,
              right: -50,
              child: FloatingBlob(
                  color: Color(0xFF8A6BFF), size: 380, phase: 2.2)),
          Positioned(
            top: 36,
            left: 0,
            right: 0,
            bottom: 0,
            child: PageView(
              controller: _page,
              physics: const NeverScrollableScrollPhysics(),
              onPageChanged: (i) => setState(() => _index = i),
              children: [
                TickerMode(
                  enabled: _index == 0,
                  child: HomePage(onNewTask: _newTask),
                ),
                TickerMode(
                  enabled: _index == 1,
                  child: const YunxPage(),
                ),
                TickerMode(
                  enabled: _index == 2,
                  child: const CompletedPage(),
                ),
                TickerMode(
                  enabled: _index == 3,
                  child: const SettingsPage(),
                ),
                TickerMode(
                  enabled: _index == 4,
                  child: const AboutPage(),
                ),
              ],
            ),
          ),
          const Positioned.fill(child: IgnorePointer(child: WaterRipple())),
          // 无边框窗口的自绘标题栏：拖动区 + 最小化/最大化/关闭。
          const Positioned(top: 0, left: 0, right: 0, child: _WindowBar()),
          Positioned(
            bottom: 18,
            left: 0,
            right: 0,
            child: Center(
              child: QwDock(
                index: _index,
                icons: const [
                  Icons.download_rounded,
                  Icons.auto_awesome_rounded,
                  Icons.check_circle_rounded,
                  Icons.tune_rounded,
                  Icons.info_outline_rounded
                ],
                labels: const ['下载', '云析', '已完成', '设置', '关于'],
                onTap: _go,
              ),
            ),
          ),
        ],
      ),
    );
  }
}

/// 无边框窗口的自绘标题栏。
/// 只保留拖动区和三键；窗口圆角由 native 的 SetWindowRgn 负责。
class _WindowBar extends StatelessWidget {
  const _WindowBar();

  @override
  Widget build(BuildContext context) {
    final isDark = Theme.of(context).brightness == Brightness.dark;
    Widget btn(IconData icon, VoidCallback onTap) => InkWell(
          onTap: onTap,
          borderRadius: BorderRadius.circular(7),
          child: Padding(
            padding: const EdgeInsets.all(7),
            child: Icon(icon, size: 14),
          ),
        );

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
                onDoubleTap: () async {
                  if (!Platform.isWindows) return;
                  if (await windowManager.isMaximized()) {
                    await windowManager.unmaximize();
                  } else {
                    await windowManager.maximize();
                  }
                },
                child: Align(
                  alignment: Alignment.centerLeft,
                  child: Padding(
                    padding: const EdgeInsets.only(left: 16),
                    child: Text(
                      'QW 多线程下载管理器',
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
          if (Platform.isWindows) ...[
            btn(Icons.remove_rounded, () => windowManager.minimize()),
            btn(Icons.crop_square_rounded, () async {
              if (await windowManager.isMaximized()) {
                await windowManager.unmaximize();
              } else {
                await windowManager.maximize();
              }
            }),
            btn(Icons.close_rounded, () => windowManager.close()),
            const SizedBox(width: 8),
          ],
        ],
      ),
    );
  }
}

class _MotrixTaskTrackerDialog extends StatefulWidget {
  final TaskItem task;
  const _MotrixTaskTrackerDialog({required this.task});
  @override
  State<_MotrixTaskTrackerDialog> createState() =>
      _MotrixTaskTrackerDialogState();
}

class _MotrixTaskTrackerDialogState extends State<_MotrixTaskTrackerDialog> {
  bool _busy = true;
  bool _seeded = false;
  String? _error;
  Map<String, dynamic> _state = const {};
  Map<String, dynamic> _plan = const {};
  final TextEditingController _ctrl = TextEditingController();

  String get _gid => widget.task.engineTaskId;

  @override
  void initState() {
    super.initState();
    _load();
  }

  @override
  void dispose() {
    _ctrl.dispose();
    super.dispose();
  }

  List<String> _strings(dynamic value) {
    if (value is! List) return const [];
    return value.map((e) => e.toString()).toList();
  }

  void _toast(String text) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(SnackBar(content: Text(text)));
  }

  Future<void> _load() async {
    if (!mounted) return;
    setState(() => _busy = true);
    await Future<void>.delayed(const Duration(milliseconds: 30));
    final bridge = QwBridge.instance;
    Map<String, dynamic> state = const {};
    Map<String, dynamic> plan = const {};
    String? error;
    final st = bridge.motrixTaskTrackerStateGet(widget.task.id);
    if (st['success'] == true && st['state'] is Map) {
      state = (st['state'] as Map).cast<String, dynamic>();
    } else if (st['message'] != null) {
      error = st['message'].toString();
    }
    if (_gid.isNotEmpty) {
      final pl = bridge.motrixTaskTrackerPlan(widget.task.id, _gid);
      if (pl['success'] == true && pl['plan'] is Map) {
        plan = (pl['plan'] as Map).cast<String, dynamic>();
      } else if (pl['message'] != null) {
        error ??= pl['message'].toString();
      }
    } else {
      error ??= '任务尚未分配 aria2 GID';
    }
    if (!mounted) return;
    setState(() {
      _state = state;
      _plan = plan;
      _error = error;
      _busy = false;
      if (!_seeded && state.isNotEmpty) {
        _ctrl.text = _strings(state['manual']).join('\n');
        _seeded = true;
      }
    });
  }

  Future<void> _applyPlan() async {
    final fp = _plan['fingerprint']?.toString() ?? '';
    if (fp.isEmpty) {
      _toast('当前没有可应用的计划，请先刷新');
      return;
    }
    setState(() => _busy = true);
    await Future<void>.delayed(const Duration(milliseconds: 30));
    final r = QwBridge.instance.motrixTaskTrackerApply(widget.task.id, _gid, fp);
    _toast(r['success'] == true
        ? 'Tracker 计划已应用到任务'
        : (r['message']?.toString() ?? '应用失败'));
    await _load();
  }

  Future<void> _saveManual() async {
    final seen = <String>{};
    final urls = <String>[];
    for (final line in _ctrl.text.split('\n')) {
      final v = line.trim();
      if (v.isEmpty || !seen.add(v)) continue;
      urls.add(v);
    }
    setState(() => _busy = true);
    await Future<void>.delayed(const Duration(milliseconds: 30));
    final r = QwBridge.instance.motrixTaskTrackerEdit(widget.task.id, _gid, urls);
    _toast(r['success'] == true
        ? '自定义 Tracker 已保存并写入任务'
        : (r['message']?.toString() ?? '保存失败'));
    await _load();
  }

  Widget _line(String label, dynamic value) => Padding(
        padding: const EdgeInsets.only(bottom: 4),
        child: Text('$label：$value',
            style: const TextStyle(fontSize: 12.8, height: 1.35)),
      );

  Widget _trackerBox(String title, List<String> items) {
    if (items.isEmpty) return const SizedBox.shrink();
    return Padding(
      padding: const EdgeInsets.only(top: 8),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text('$title（${items.length}）',
              style: const TextStyle(fontWeight: FontWeight.w700, fontSize: 12.5)),
          const SizedBox(height: 4),
          Container(
            width: double.infinity,
            padding: const EdgeInsets.all(8),
            decoration: BoxDecoration(
              color: const Color(0xFFF4F6FA),
              borderRadius: BorderRadius.circular(8),
            ),
            child: Text(items.join('\n'),
                style: const TextStyle(fontSize: 11.5, height: 1.35)),
          ),
        ],
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final protected = _plan['protected'] == true;
    final isPrivate = _state['isPrivate'];
    final manual = _strings(_state['manual']);
    final managed = _strings(_state['managed']);
    final original = _strings(_state['original']);
    final excluded = _strings(_state['excluded']);
    final added = _strings(_plan['added']);
    final removed = _strings(_plan['removed']);
    final retained = _strings(_plan['retained']);
    final lastError = _state['lastError'];
    return AlertDialog(
      title: const Text('Tracker 任务归属'),
      content: SizedBox(
        width: 620,
        child: _busy
            ? const SizedBox(
                height: 160,
                child: Center(child: CircularProgressIndicator()))
            : SingleChildScrollView(
                child: Column(
                  mainAxisSize: MainAxisSize.min,
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(widget.task.name,
                        maxLines: 2,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(fontWeight: FontWeight.w700)),
                    const SizedBox(height: 8),
                    _line('aria2 GID', _gid.isEmpty ? '未分配' : _gid),
                    _line(
                        '种子类型',
                        isPrivate == true
                            ? '私有（只保留原始 tracker）'
                            : (isPrivate == false
                                ? '公开（可叠加全局公共 tracker）'
                                : '未知（磁力元数据未就绪时受保护）')),
                    _line('原始 ${original.length} / 自定义 ${manual.length} / 托管 ${managed.length} / 排除 ${excluded.length}', ''),
                    if (lastError is Map)
                      _line(
                          '上次失败',
                          '${lastError['phase'] ?? ''} · ${lastError['message'] ?? lastError['code'] ?? ''}'),
                    if (_error != null) ...[
                      const SizedBox(height: 6),
                      Text(_error!,
                          style: const TextStyle(
                              color: Color(0xFFC4372D), fontSize: 12.5)),
                    ],
                    const SizedBox(height: 10),
                    const Text('下一步计划（基于当前全局 Tracker 选择重新计算）',
                        style: TextStyle(fontWeight: FontWeight.w700)),
                    const SizedBox(height: 4),
                    _line('新增', '${added.length}'),
                    _line('移除', '${removed.length}'),
                    _line('保留', '${retained.length}'),
                    if (protected)
                      const Padding(
                        padding: EdgeInsets.only(top: 4),
                        child: Text('私有种子或元数据未知，受保护，不会写入公共 tracker。',
                            style: TextStyle(
                                color: Color(0xFFB26A00), fontSize: 12.5)),
                      ),
                    _trackerBox('计划新增', added),
                    _trackerBox('计划移除', removed),
                    _trackerBox('计划保留', retained),
                    _trackerBox('原始 Tracker', original),
                    const SizedBox(height: 12),
                    const Text('自定义 Tracker（每行一个，保存后替换“自定义”归属，不覆盖原始 Tracker）',
                        style: TextStyle(fontWeight: FontWeight.w700)),
                    const SizedBox(height: 6),
                    TextField(
                      controller: _ctrl,
                      minLines: 3,
                      maxLines: 6,
                      style: const TextStyle(fontSize: 12.5),
                      decoration: InputDecoration(
                        isDense: true,
                        border: OutlineInputBorder(
                            borderRadius: BorderRadius.circular(8)),
                        hintText:
                            'udp://tracker.example.com:6969/announce\nhttps://tracker.example.org/announce',
                      ),
                    ),
                  ],
                ),
              ),
      ),
      actions: [
        TextButton(
            onPressed: _busy ? null : _load,
            child: const Text('重新计算')),
        OutlinedButton(
            onPressed: _busy || _gid.isEmpty ? null : _saveManual,
            child: const Text('保存自定义')),
        FilledButton(
            onPressed: _busy || protected || _plan['fingerprint'] == null
                ? null
                : _applyPlan,
            child: const Text('应用计划')),
        TextButton(
            onPressed: () => Navigator.of(context).pop(),
            child: const Text('关闭')),
      ],
    );
  }
}

class _MotrixSection extends StatefulWidget {
  const _MotrixSection();
  @override
  State<_MotrixSection> createState() => _MotrixSectionState();
}

class _MotrixSectionState extends State<_MotrixSection> {
  bool _loaded = false;
  final _rpcPort = TextEditingController(text: '16800');
  final _rpcSecret = TextEditingController();
  final _listenPort = TextEditingController(text: '21301');
  final _maxConcurrent = TextEditingController(text: '10');
  final _maxConnPerServer = TextEditingController(text: '64');
  final _split = TextEditingController(text: '16');
  final _minSplitMb = TextEditingController(text: '4');
  final _btMaxPeers = TextEditingController(text: '128');
  final _seedRatio = TextEditingController(text: '1');
  final _seedTime = TextEditingController(text: '60');
  bool _dhtEnabled = true;
  bool _sqlitePersistence = true;
  final _trackerInterval = TextEditingController(text: '12');
  final _trackerMaxCount = TextEditingController(text: '50');
  final _trackerProbeTimeout = TextEditingController(text: '5000');
  bool _trackerAutoSync = true;
  bool _trackerSourcesEnabled = true;
  bool _trackerProbeEnabled = true;
  bool _trackerBlacklistEnabled = true;
  String _trackerSummary = '正在读取 Tracker 状态...';

  @override
  void initState() {
    super.initState();
    _load();
  }

  @override
  void dispose() {
    for (final c in [
      _rpcPort,
      _rpcSecret,
      _listenPort,
      _maxConcurrent,
      _maxConnPerServer,
      _split,
      _minSplitMb,
      _btMaxPeers,
      _seedRatio,
      _seedTime,
      _trackerInterval,
      _trackerMaxCount,
      _trackerProbeTimeout,
    ]) {
      c.dispose();
    }
    super.dispose();
  }

  void _load() {
    final r = QwBridge.instance.motrixSettingsGet();
    if (r['success'] == true && r['settings'] is Map) {
      final s = Map<String, dynamic>.from(r['settings'] as Map);
      _rpcPort.text = (s['rpcPort'] ?? 16800).toString();
      _rpcSecret.text = s['rpcSecret']?.toString() ?? '';
      _listenPort.text = (s['listenPort'] ?? 21301).toString();
      _maxConcurrent.text = (s['maxConcurrentDownloads'] ?? 10).toString();
      _maxConnPerServer.text =
          (s['maxConnectionPerServer'] ?? 64).toString();
      _split.text = (s['split'] ?? 16).toString();
      final minSplit = (s['minSplitSize'] as num?)?.toInt() ?? 4194304;
      _minSplitMb.text = (minSplit ~/ (1024 * 1024)).toString();
      _btMaxPeers.text = (s['btMaxPeers'] ?? 128).toString();
      _seedRatio.text = (s['seedRatio'] ?? 1).toString();
      _seedTime.text = (s['seedTime'] ?? 60).toString();
      _dhtEnabled = s['dhtEnabled'] != false;
      _sqlitePersistence = s['sqlite3Persistence'] != false;
    }
    _loadTracker();
    _loaded = true;
  }

  String _formatTrackerTime(dynamic value) {
    if (value is! num || value <= 0) return '尚未同步';
    final ms = value > 100000000000 ? value.toInt() : (value * 1000).toInt();
    final dt = DateTime.fromMillisecondsSinceEpoch(ms).toLocal();
    String two(int n) => n.toString().padLeft(2, '0');
    return '${dt.year}-${two(dt.month)}-${two(dt.day)} ${two(dt.hour)}:${two(dt.minute)}';
  }

  void _loadTracker() {
    final r = QwBridge.instance.motrixTrackerSettingsGet();
    if (r['success'] == true && r['settings'] is Map) {
      final t = Map<String, dynamic>.from(r['settings'] as Map);
      _trackerAutoSync = t['autoSync'] != false;
      _trackerSourcesEnabled = t['sourcesEnabled'] != false;
      _trackerProbeEnabled = t['probeEnabled'] != false;
      _trackerBlacklistEnabled = t['blacklistEnabled'] != false;
      _trackerInterval.text = (t['syncIntervalHours'] ?? 12).toString();
      _trackerMaxCount.text = (t['maxTrackerCount'] ?? 50).toString();
      _trackerProbeTimeout.text = (t['probeTimeoutMs'] ?? 5000).toString();
    }
    final st = QwBridge.instance.motrixTrackerStateGet();
    if (st['success'] == true) {
      final state = st['state'] is Map
          ? Map<String, dynamic>.from(st['state'] as Map)
          : const <String, dynamic>{};
      final effective = (state['effective'] as List?)?.length ?? 0;
      final blacklist = (state['blacklist'] as List?)?.length ?? 0;
      final status = st['syncStatus']?.toString() ?? 'idle';
      final engineReady = st['engineReady'] == true;
      final lastError = st['lastError'];
      _trackerSummary =
          '有效 ${effective} 个 · 黑名单 ${blacklist} 个 · 状态 $status · 引擎${engineReady ? '已连接' : '未连接'} · 最近同步 ${_formatTrackerTime(state['lastSyncAt'])}'
          '${lastError != null && lastError.toString().isNotEmpty ? ' · 上次错误：$lastError' : ''}';
    } else {
      _trackerSummary = st['message']?.toString() ?? 'Tracker 状态读取失败';
    }
  }

  Map<String, dynamic> _trackerPayload() {
    final interval = _intOf(_trackerInterval);
    final maxCount = _intOf(_trackerMaxCount);
    final timeout = _intOf(_trackerProbeTimeout);
    if (interval == null || maxCount == null || timeout == null) {
      return {'success': false, 'message': 'Tracker 设置中存在无效数字'};
    }
    return {
      'success': true,
      'payload': {
        'autoSync': _trackerAutoSync,
        'syncIntervalHours': interval,
        'sourcesEnabled': _trackerSourcesEnabled,
        'probeEnabled': _trackerProbeEnabled,
        'probeTimeoutMs': timeout,
        'maxTrackerCount': maxCount,
        'blacklistEnabled': _trackerBlacklistEnabled,
      },
    };
  }

  void _refreshTrackerState() {
    setState(_loadTracker);
  }

  void _trackerSyncNow() {
    final r = QwBridge.instance.motrixTrackerSyncNow();
    _toast(r['success'] == true
        ? 'Tracker 同步已排队，稍后刷新查看结果'
        : (r['message']?.toString() ?? '同步启动失败'));
    setState(_loadTracker);
  }

  void _trackerRecover() {
    final r = QwBridge.instance.motrixTrackerRecover();
    _toast(r['success'] == true
        ? '已触发任务 Tracker 归属恢复'
        : (r['message']?.toString() ?? '恢复失败'));
  }

  int? _intOf(TextEditingController c) => int.tryParse(c.text.trim());
  double? _doubleOf(TextEditingController c) => double.tryParse(c.text.trim());

  void _save() {
    final rpcPort = _intOf(_rpcPort);
    final listenPort = _intOf(_listenPort);
    final maxConcurrent = _intOf(_maxConcurrent);
    final maxConn = _intOf(_maxConnPerServer);
    final split = _intOf(_split);
    final minSplitMb = _intOf(_minSplitMb);
    final btMaxPeers = _intOf(_btMaxPeers);
    final seedRatio = _doubleOf(_seedRatio);
    final seedTime = _intOf(_seedTime);
    final secret = _rpcSecret.text.trim();
    if (rpcPort == null ||
        listenPort == null ||
        maxConcurrent == null ||
        maxConn == null ||
        split == null ||
        minSplitMb == null ||
        btMaxPeers == null ||
        seedRatio == null ||
        seedTime == null) {
      _toast('Motrix 设置中存在无效数字');
      return;
    }
    final trackerCheck = _trackerPayload();
    if (trackerCheck['success'] != true) {
      _toast(trackerCheck['message']?.toString() ?? 'Tracker 设置中存在无效数字');
      return;
    }
    final r = QwBridge.instance.motrixSettingsSet({
      'rpcPort': rpcPort,
      'rpcSecret': secret,
      'listenPort': listenPort,
      'maxConcurrentDownloads': maxConcurrent,
      'maxConnectionPerServer': maxConn,
      'split': split,
      'minSplitSize': minSplitMb * 1024 * 1024,
      'btMaxPeers': btMaxPeers,
      'seedRatio': seedRatio,
      'seedTime': seedTime,
      'dhtEnabled': _dhtEnabled,
      'sqlite3Persistence': _sqlitePersistence,
    });
    if (r['success'] != true) {
      _toast(r['message']?.toString() ?? '保存 Motrix 设置失败');
      return;
    }
    final tr = QwBridge.instance
        .motrixTrackerSettingsSet(Map<String, dynamic>.from(trackerCheck['payload'] as Map));
    if (tr['success'] != true) {
      setState(_load);
      _toast(tr['message']?.toString() ?? 'Motrix 设置已保存，但 Tracker 设置保存失败');
      return;
    }
    setState(_load);
    _toast('Motrix 设置与 Tracker 订阅设置已保存');
  }

  void _toast(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
        .showSnackBar(SnackBar(content: Text(message)));
  }

  Widget _numField(String label, TextEditingController c) {
    return Expanded(
      child: TextField(
        controller: c,
        keyboardType: const TextInputType.numberWithOptions(decimal: true),
        decoration: InputDecoration(
          labelText: label,
          isDense: true,
          border: const OutlineInputBorder(),
        ),
        style: const TextStyle(fontSize: 11.5),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    if (!_loaded) {
      return const _Section(
        title: 'Motrix（aria2 引擎设置）',
        children: [Text('正在读取 Motrix 设置...', style: TextStyle(fontSize: 11.5))],
      );
    }
    return _Section(
      title: 'Motrix（aria2 引擎设置）',
      children: [
        Row(children: [
          _numField('RPC 端口', _rpcPort),
          const SizedBox(width: 6),
          _numField('BT 监听端口', _listenPort),
        ]),
        const SizedBox(height: 8),
        TextField(
          controller: _rpcSecret,
          obscureText: true,
          decoration: const InputDecoration(
            labelText: 'RPC 密钥（rpc-secret）',
            isDense: true,
            border: OutlineInputBorder(),
          ),
          style: const TextStyle(fontSize: 11.5),
        ),
        const SizedBox(height: 8),
        Row(children: [
          _numField('最大并发下载数', _maxConcurrent),
          const SizedBox(width: 6),
          _numField('每服务器连接数', _maxConnPerServer),
        ]),
        const SizedBox(height: 8),
        Row(children: [
          _numField('单任务分片数', _split),
          const SizedBox(width: 6),
          _numField('最小分片 MB', _minSplitMb),
        ]),
        const SizedBox(height: 8),
        Row(children: [
          _numField('BT 最大连接数', _btMaxPeers),
          const SizedBox(width: 6),
          _numField('做种比率', _seedRatio),
        ]),
        const SizedBox(height: 8),
        Row(children: [
          _numField('做种时间（分）', _seedTime),
        ]),
        SwitchListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('启用 DHT', style: TextStyle(fontSize: 12)),
          value: _dhtEnabled,
          onChanged: (v) => setState(() => _dhtEnabled = v),
        ),
        SwitchListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('SQLite 持久化', style: TextStyle(fontSize: 12)),
          value: _sqlitePersistence,
          onChanged: (v) => setState(() => _sqlitePersistence = v),
        ),
        const Divider(height: 22),
        const Text('Tracker 订阅与探活（Motrix 2.7.3）',
            style: TextStyle(fontWeight: FontWeight.w700, fontSize: 12.5)),
        SwitchListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('自动同步公共 Tracker', style: TextStyle(fontSize: 12)),
          value: _trackerAutoSync,
          onChanged: (v) => setState(() => _trackerAutoSync = v),
        ),
        SwitchListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('启用在线 Tracker 订阅源', style: TextStyle(fontSize: 12)),
          value: _trackerSourcesEnabled,
          onChanged: (v) => setState(() => _trackerSourcesEnabled = v),
        ),
        SwitchListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('同步前探活并筛选健康 Tracker', style: TextStyle(fontSize: 12)),
          value: _trackerProbeEnabled,
          onChanged: (v) => setState(() => _trackerProbeEnabled = v),
        ),
        SwitchListTile(
          dense: true,
          contentPadding: EdgeInsets.zero,
          title: const Text('启用 Tracker 黑名单', style: TextStyle(fontSize: 12)),
          value: _trackerBlacklistEnabled,
          onChanged: (v) => setState(() => _trackerBlacklistEnabled = v),
        ),
        const SizedBox(height: 6),
        Row(children: [
          _numField('同步间隔（小时）', _trackerInterval),
          const SizedBox(width: 6),
          _numField('保留 Tracker 数', _trackerMaxCount),
        ]),
        const SizedBox(height: 8),
        Row(children: [
          _numField('探活超时（毫秒）', _trackerProbeTimeout),
        ]),
        const SizedBox(height: 8),
        Wrap(spacing: 6, runSpacing: 4, children: [
          OutlinedButton(
            onPressed: _trackerSyncNow,
            child: const Text('立即同步', style: TextStyle(fontSize: 11.5)),
          ),
          OutlinedButton(
            onPressed: _trackerRecover,
            child: const Text('恢复任务归属', style: TextStyle(fontSize: 11.5)),
          ),
          OutlinedButton(
            onPressed: _refreshTrackerState,
            child: const Text('刷新状态', style: TextStyle(fontSize: 11.5)),
          ),
        ]),
        const SizedBox(height: 6),
        Text(_trackerSummary,
            style: TextStyle(
                fontSize: 11,
                color: dark ? Colors.white70 : Colors.black54)),
        Align(
          alignment: Alignment.centerRight,
          child: TextButton(onPressed: _save, child: const Text('保存 Motrix 设置')),
        ),
        Text(
          'Motrix 核心引擎逐行移植中：aria2 RPC/配置/进程/恢复层与 Tracker 宿主/任务归属已落 Rust，设置写入 motrix_settings.json 与 motrix_tracker_settings.json。',
          style: TextStyle(
              fontSize: 10.5, color: dark ? Colors.white54 : Colors.black45),
        ),
      ],
    );
  }
}

