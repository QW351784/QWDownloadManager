import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:window_manager/legacy.dart';
import 'package:path_provider/path_provider.dart';

import 'bridge.dart';
import 'state.dart';
import 'theme.dart';
import 'update_util.dart';
import 'widgets.dart';
import 'window_fx.dart';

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
    for (final t in list) { speed += t.speed; }
    _wave.push(speed.toDouble());
    if (mounted) setState(() => _tasks = list);
  }

  @override
  void dispose() { _timer?.cancel(); super.dispose(); }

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
    final ok = await showDialog<bool>(
      context: context,
      barrierColor: Colors.black.withOpacity(0.35),
      builder: (c) => _ConfirmDialog(
        title: t.doneAll ? '从列表移除？' : '取消这个下载？',
        body: t.doneAll ? '文件已经下载完成，只会从列表移除，不会删除文件。' : '未完成的临时文件会保留，下次可以继续。',
        okText: t.doneAll ? '移除' : '取消下载',
      ),
    );
    if (ok == true) {
      QwBridge.instance.remove(t.id);
      _poll();
    }
  }

  void _pauseAll() {
    final running = _tasks.where((t) => t.running).toList();
    for (final t in running) { QwBridge.instance.pause(t.id); }
    _poll();
  }

  @override
  Widget build(BuildContext context) {
    final running = _tasks.where((t) => t.running).length;
    final done = _tasks.where((t) => t.doneAll).length;
    var speed = 0;
    for (final t in _tasks) { speed += t.speed; }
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
              StatPill(label: '正在下载', value: '$running', color: const Color(0xFF2F7BFF)),
              const SizedBox(width: 8),
              StatPill(label: '已完成', value: '$done', color: const Color(0xFF1FAF62)),
              const SizedBox(width: 8),
              StatPill(label: '总速度', value: Ui.formatSpeed(speed), color: const Color(0xFF8A6BFF)),
              const Spacer(),
              if (running > 0)
                _FlatAction(text: '全部暂停', icon: Icons.pause_circle_outline_rounded, onTap: _pauseAll),
              const SizedBox(width: 8),
              LiquidButton(text: '新建任务', icon: Icons.add_rounded, onTap: widget.onNewTask),
            ],
          ),
          const SizedBox(height: 16),
          Expanded(
            child: _tasks.isEmpty
                ? EmptyHint(
                    icon: Icons.cloud_download_rounded,
                    title: '还没有下载任务',
                    body: '复制一个直链，点「新建任务」；或把链接直接粘进来。\n浏览器扩展装好后会自动接管下载。',
                    action: LiquidButton(text: '新建第一个任务', icon: Icons.add_rounded, onTap: widget.onNewTask),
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
                          segments: t.segments.map((s) => SegmentItemView(start: s.start, end: s.end, written: s.written, done: s.done)).toList(),
                          running: t.running,
                          done: t.doneAll,
                          paused: t.paused,
                          error: t.statusCode == 4,
                          errorText: t.error.isEmpty ? '下载失败' : t.error,
                          speed: Ui.formatSpeed(t.speed),
                          eta: Ui.formatEta(t.eta),
                          sizeText: '${Ui.formatBytes(t.done)} / ${Ui.formatBytes(t.total)}',
                          conns: t.conns,
                          kind: t.kind,
                          onPause: () { QwBridge.instance.pause(t.id); _poll(); },
                          onResume: () { QwBridge.instance.resume(t.id); _poll(); },
                          onOpenFolder: () => _openFolder(t),
                          onRemove: () => _remove(t),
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
    setState(() => _done = QwBridge.instance.list().where((t) => t.doneAll).toList());
  }

  @override
  void dispose() { _timer?.cancel(); super.dispose(); }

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
                ? const EmptyHint(icon: Icons.check_circle_outline_rounded, title: '这里还很干净', body: '下载完成的任务会自动归档到这里。')
                : ListView.separated(
                    padding: const EdgeInsets.only(bottom: 120),
                    itemCount: _done.length,
                    separatorBuilder: (_, __) => const SizedBox(height: 9),
                    itemBuilder: (c, i) {
                      final t = _done[i];
                      return Entrance(
                        index: i,
                        child: TaskCard(
                          name: t.name, url: t.url, progress: 1, done: true,
                          speed: '', eta: '', sizeText: Ui.formatBytes(t.total), conns: t.conns, kind: t.kind,
                          onPause: () {}, onResume: () {},
                          onOpenFolder: () async {
                            if (Platform.isWindows) { await Process.run('explorer.exe', ['/select,', '${t.dir}\\${t.name}']); }
                          },
                          onRemove: () { QwBridge.instance.remove(t.id); _load(); },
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
    if (d != null) { setState(() => Ui.downloadDir.value = d.path); Ui.save(); }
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
    await Process.start(dst, ['--setup', '--silent', '--dir=$dir', '--asset-time=$stamp'],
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
          TextButton(onPressed: () => Navigator.pop(ctx), child: const Text('取消')),
          FilledButton(onPressed: () => Navigator.pop(ctx, _pwdCtrl.text), child: const Text('确定')),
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
      ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(r['message']?.toString() ?? '设置失败')));
    }
  }

  Future<void> _changePwd() async {
    final old = await _askPwd('验证旧密码', '输入当前密码');
    if (old == null || !mounted) return;
    final v = QwBridge.instance.passwordVerify(old);
    if (v['success'] != true) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(v['message']?.toString() ?? '密码错误')));
      }
      return;
    }
    final np = await _askPwd('设置新密码', '至少 8 位');
    if (np == null || !mounted) return;
    final r = QwBridge.instance.passwordSet(np);
    if (mounted) {
      ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(r['message']?.toString() ?? '修改失败')));
    }
  }

  Future<void> _disablePwd() async {
    final p = await _askPwd('验证密码后关闭', '输入当前密码');
    if (p == null || !mounted) return;
    final v = QwBridge.instance.passwordVerify(p);
    if (v['success'] != true) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(v['message']?.toString() ?? '密码错误')));
      }
      return;
    }
    final r = QwBridge.instance.passwordClear();
    if (r['success'] == true) {
      setState(() => _pwdOn = false);
    } else if (mounted) {
      ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(r['message']?.toString() ?? '关闭失败')));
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
            _RowLabel('窗口材质', '管家 1.1 同款五档：智能混搭 / Win11 云母 / Win7 Aero / 液态玻璃 / 纯色'),
            Wrap(
              spacing: 8, runSpacing: 8,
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
                      text: m[1], selected: v == m[0],
                      onTap: () {
                        Ui.material.value = m[0];
                        applyMaterial(m[0], dark: Theme.of(context).brightness == Brightness.dark);
                        Ui.save();
                        setState(() {});
                      },
                    ),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            Text('默认智能混搭：按钮和选项是液态玻璃，窗口背景是 Win11 云母。想整窗云母、Win7 Aero 通透感或最省性能的纯色，再手动切。',
              style: TextStyle(fontSize: 10, height: 1.5, color: dark ? Colors.white38 : Colors.black38)),
            const SizedBox(height: 14),
            ValueListenableBuilder<ThemeMode>(
              valueListenable: Ui.themeMode,
              builder: (c, v, _) => Row(
                children: [
                  for (final t in const [[ThemeMode.system, '跟随系统'], [ThemeMode.light, '浅色'], [ThemeMode.dark, '深色']])
                    Expanded(
                      child: Padding(
                        padding: const EdgeInsets.only(right: 8),
                        child: _Chip(
                          text: t[1] as String, selected: v == t[0],
                          onTap: () {
                            Ui.themeMode.value = t[0] as ThemeMode;
                            applyMaterial(Ui.material.value, dark: (t[0] as ThemeMode) == ThemeMode.dark || ((t[0] as ThemeMode) == ThemeMode.system && Theme.of(context).brightness == Brightness.dark));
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
              spacing: 8, runSpacing: 8,
              children: [
                for (final a in Ui.anims)
                  ValueListenableBuilder<bool>(
                    valueListenable: Ui.on(a.key),
                    builder: (c, v, _) => _SwitchChip(
                      text: a.zh, on: v,
                      onTap: () async { Ui.on(a.key).value = !v; await Ui.save(); setState(() {}); },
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
            _RowLabel('引擎顺序', 'A 默认且永远第一；C/D 已换成 1:1 移植执行层，B、E–M 仍走统一 HTTP 近似核心'),
            Wrap(
              spacing: 8, runSpacing: 8,
              children: [
                for (final e in Ui.engines)
                  SizedBox(
                    width: 214,
                    child: ValueListenableBuilder<String>(
                      valueListenable: Ui.engine,
                      builder: (c, v, _) => _EngineChip(
                        engine: e, selected: v == e.id,
                        onTap: e.available ? () { Ui.engine.value = e.id; Ui.save(); setState(() {}); } : null,
                      ),
                    ),
                  ),
              ],
            ),
            const SizedBox(height: 10),
            Text('绿色表示 1:1 完成；黄色表示已接近似核心、可下载；灰色表示尚未接入。默认引擎始终是 A，不会因为排序被挤到后面。',
              style: TextStyle(fontSize: 10, height: 1.5, color: dark ? Colors.white38 : Colors.black38)),
          ],
        ),
        const SizedBox(height: 12),
        _Section(
          title: '下载',
          children: [
            _SliderRow(
              label: '默认连接数',
              value: '${Ui.conns.value}',
              min: 1, max: 1024, divisions: 127,
              current: Ui.conns.value.toDouble(),
              onChanged: (v) { Ui.conns.value = v.round(); Ui.save(); setState(() {}); },
            ),
            const SizedBox(height: 12),
            _SliderRow(
              label: '全局限速',
              value: Ui.speedLimit.value == 0 ? '不限速' : '${Ui.speedLimit.value} KB/s',
              min: 0, max: 102400, divisions: 20,
              current: Ui.speedLimit.value.toDouble(),
              onChanged: (v) { Ui.speedLimit.value = v.round(); QwBridge.instance.setLimit(Ui.speedLimit.value); Ui.save(); setState(() {}); },
            ),
            const SizedBox(height: 12),
            _RowLabel('保存目录', Ui.downloadDir.value.isEmpty ? '默认：系统下载文件夹' : Ui.downloadDir.value),
            Row(children: [
              Expanded(child: Text(Ui.downloadDir.value, maxLines: 1, overflow: TextOverflow.ellipsis,
                style: TextStyle(fontSize: 11, color: dark ? Colors.white38 : Colors.black38))),
              TextButton(onPressed: _pickDir, child: const Text('选择')),
            ]),
            const SizedBox(height: 6),
            ValueListenableBuilder<bool>(
              valueListenable: Ui.clipboardWatch,
              builder: (c, v, _) => _SwitchRow(
                title: '监听剪贴板', subtitle: '复制下载链接后自动提示',
                value: v, onChanged: (x) { Ui.clipboardWatch.value = x; Ui.save(); },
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
            _RowLabel('软件更新', '当前 ${QwBridge.instance.version()} · GitHub QW351784/QWDownloadManager'),
            Row(children: [
              Expanded(child: Text(_updateMsg.isEmpty ? '需要时手动检查一次' : _updateMsg,
                style: TextStyle(fontSize: 11, color: dark ? Colors.white54 : Colors.black45))),
              if (_updateData != null)
                TextButton(onPressed: _installUpdate, child: const Text('下载并安装')),
              TextButton(
                onPressed: _checking ? null : _manualCheck,
                child: Text(_checking ? '检查中' : '检查更新'),
              ),
            ]),
          ],
        ),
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
                Expanded(child: Text('已启用。修改密码前会先验证旧密码。',
                  style: TextStyle(fontSize: 11.5, color: dark ? Colors.white54 : Colors.black45))),
                TextButton(onPressed: _changePwd, child: const Text('修改密码')),
              ]),
            ],
          ],
        ),
        const SizedBox(height: 12),
        _Section(
          title: '关于引擎',
          children: [
            Text('Rust 核心  ${QwBridge.instance.version()}  ·  1024 线程上限  ·  HTTP/HTTPS + yt-dlp',
              style: TextStyle(fontSize: 11.5, height: 1.6, color: dark ? Colors.white54 : Colors.black45)),
            const SizedBox(height: 6),
            Text('动态分段：初始按连接数均分；某线程提前完成后，从剩余最多的段“窃取”一半，避免长尾。',
              style: TextStyle(fontSize: 11.5, height: 1.6, color: dark ? Colors.white54 : Colors.black45)),
          ],
        ),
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
                    width: 46, height: 46,
                    decoration: BoxDecoration(
                      borderRadius: BorderRadius.circular(14),
                      gradient: const LinearGradient(colors: [Color(0xFF7FB4FF), Color(0xFF2F7BFF)]),
                    ),
                    child: const Icon(Icons.downloading_rounded, color: Colors.white, size: 24),
                  ),
                  const SizedBox(width: 13),
                  const Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text('QW Download Manager', style: TextStyle(fontSize: 17, fontWeight: FontWeight.w700)),
                      SizedBox(height: 3),
                      Text('QW 多线程下载管理器 · 1.1.0', style: TextStyle(fontSize: 11.5)),
                    ],
                  ),
                ],
              ),
              const SizedBox(height: 16),
              Text(
                '把开源下载器真正好用的部分合成一个：FluxDown 的 Rust 引擎与工作窃取、Ghost 的抗劣化连接思路、'
                'MDM 的多连接与 IDM 列表兼容、IDM 的浏览器接管与队列。界面沿用 QW 安全电脑管家的设计语言：'
                '云母底、液态玻璃、连续曲率柔边、折射与光追、水纹与呼吸光、悬浮 Dock。',
                style: TextStyle(fontSize: 11.5, height: 1.75, color: textColor),
              ),
              const SizedBox(height: 16),
              Wrap(
                spacing: 8, runSpacing: 8,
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
                  Text(line, style: TextStyle(fontSize: 11.5, color: textColor)),
                ]),
              ),
          ],
        ),
        const SizedBox(height: 12),
        _Section(
          title: '项目',
          children: [
            SelectableText('https://github.com/QW351784/QWDownloadManager',
              style: TextStyle(fontSize: 11.5, color: dark ? Colors.white70 : Colors.black54)),
            const SizedBox(height: 6),
            Text('构建由 GitHub Actions 在 windows-latest 上完成，本地不产 Windows 二进制。',
              style: TextStyle(fontSize: 11, color: textColor)),
          ],
        ),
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
        color: dark ? Colors.white.withOpacity(0.06) : Colors.black.withOpacity(0.04),
      ),
      child: Text(text, style: TextStyle(fontSize: 10, color: dark ? Colors.white60 : Colors.black54)),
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
          Text(title, style: const TextStyle(fontSize: 14, fontWeight: FontWeight.w700)),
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
          Text(title, style: const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
          const SizedBox(height: 3),
          Text(sub, style: TextStyle(fontSize: 10, color: dark ? Colors.white38 : Colors.black38)),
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
              : (dark ? Colors.white.withOpacity(0.035) : Colors.black.withOpacity(0.03)),
          border: Border.all(
            color: selected ? accent.withOpacity(0.55) : (dark ? Colors.white10 : Colors.black12),
            width: 1,
          ),
        ),
        child: Row(
          children: [
            Container(
              width: 28, height: 28,
              alignment: Alignment.center,
              decoration: BoxDecoration(
                borderRadius: BorderRadius.circular(8),
                color: selected ? accent.withOpacity(0.22) : (dark ? Colors.white.withOpacity(0.06) : Colors.black.withOpacity(0.05)),
              ),
              child: Text(engine.letter, style: TextStyle(
                fontSize: 13, fontWeight: FontWeight.w800,
                color: selected ? accent : (dark ? Colors.white54 : Colors.black45),
              )),
            ),
            const SizedBox(width: 10),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(engine.name, maxLines: 1, overflow: TextOverflow.ellipsis,
                    style: TextStyle(fontSize: 11.5, fontWeight: FontWeight.w600,
                      color: enabled ? (dark ? Colors.white : Colors.black87) : (dark ? Colors.white38 : Colors.black38))),
                  const SizedBox(height: 2),
                  Row(
                    children: [
                      Container(width: 5, height: 5, decoration: BoxDecoration(shape: BoxShape.circle,
                        color: engine.ready ? const Color(0xFF33C47A) : (engine.approx ? const Color(0xFFE0A23A) : (engine.compat ? const Color(0xFFE0A23A) : (dark ? Colors.white24 : Colors.black26))))),
                      const SizedBox(width: 5),
                      Expanded(child: Text(engine.ready ? '可用' : (engine.approx ? (engine.compat ? '兼容近似' : '近似可用') : (engine.compat ? '仅兼容' : '移植中')), maxLines: 1, overflow: TextOverflow.ellipsis,
                        style: TextStyle(fontSize: 9.5, color: dark ? Colors.white38 : Colors.black38))),
                    ],
                  ),
                  if (engine.caps.isNotEmpty) ...[
                    const SizedBox(height: 4),
                    Text(engine.caps.join(' · '), maxLines: 1, overflow: TextOverflow.ellipsis,
                      style: TextStyle(fontSize: 8.5, height: 1.2,
                        color: enabled ? (dark ? Colors.white38 : Colors.black38) : (dark ? Colors.white24 : Colors.black26))),
                  ],
                ],
              ),
            ),
            if (selected)
              const Icon(Icons.check_circle_rounded, size: 15, color: Color(0xFF4B96FF)),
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
  const _Chip({required this.text, required this.selected, required this.onTap});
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
              : (dark ? Colors.white.withOpacity(0.04) : Colors.black.withOpacity(0.035)),
          border: Border.all(
            color: selected ? const Color(0xFF4B96FF).withOpacity(0.6) : Colors.transparent, width: 1,
          ),
        ),
        child: Text(text, style: TextStyle(
          fontSize: 11.5,
          fontWeight: selected ? FontWeight.w700 : FontWeight.w400,
          color: selected ? const Color(0xFF4B96FF) : (dark ? Colors.white60 : Colors.black54),
        )),
      ),
    );
  }
}

class _SwitchChip extends StatelessWidget {
  final String text;
  final bool on;
  final VoidCallback onTap;
  const _SwitchChip({required this.text, required this.on, required this.onTap});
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
              : (dark ? Colors.white.withOpacity(0.035) : Colors.black.withOpacity(0.03)),
          border: Border.all(color: on ? const Color(0xFF4B96FF).withOpacity(0.35) : Colors.transparent),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Container(
              width: 5, height: 5,
              decoration: BoxDecoration(shape: BoxShape.circle, color: on ? const Color(0xFF4B96FF) : (dark ? Colors.white24 : Colors.black26)),
            ),
            const SizedBox(width: 7),
            Text(text, style: TextStyle(fontSize: 10.5, color: on ? (dark ? Colors.white70 : Colors.black87) : (dark ? Colors.white38 : Colors.black38))),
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
  const _SwitchRow({required this.title, required this.subtitle, required this.value, required this.onChanged});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Row(
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(title, style: const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
              Text(subtitle, style: TextStyle(fontSize: 10, color: dark ? Colors.white38 : Colors.black38)),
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
  const _SliderRow({required this.label, required this.value, required this.min, required this.max, required this.divisions, required this.current, required this.onChanged});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(children: [
          Text(label, style: const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600)),
          const Spacer(),
          Text(value, style: TextStyle(fontSize: 11.5, fontWeight: FontWeight.w700, color: dark ? Colors.white70 : Colors.black54)),
        ]),
        Slider(value: current, min: min, max: max, divisions: divisions, onChanged: onChanged),
      ],
    );
  }
}

class _FlatAction extends StatelessWidget {
  final String text;
  final IconData icon;
  final VoidCallback onTap;
  const _FlatAction({required this.text, required this.icon, required this.onTap});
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
          Text(text, style: TextStyle(fontSize: 11, color: dark ? Colors.white54 : Colors.black45)),
        ]),
      ),
    );
  }
}

class _ConfirmDialog extends StatelessWidget {
  final String title, body, okText;
  const _ConfirmDialog({required this.title, required this.body, required this.okText});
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
              Text(title, style: const TextStyle(fontSize: 16, fontWeight: FontWeight.w700)),
              const SizedBox(height: 8),
              Text(body, style: TextStyle(fontSize: 12, height: 1.6, color: Theme.of(context).brightness == Brightness.dark ? Colors.white54 : Colors.black45)),
              const SizedBox(height: 18),
              Row(
                mainAxisAlignment: MainAxisAlignment.end,
                children: [
                  TextButton(onPressed: () => Navigator.pop(context, false), child: const Text('再想想')),
                  const SizedBox(width: 8),
                  LiquidButton(text: okText, onTap: () => Navigator.pop(context, true)),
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
  late final TextEditingController _url = TextEditingController(text: widget.initialUrl ?? '');
  late final TextEditingController _name = TextEditingController();
  late final TextEditingController _dir = TextEditingController(
      text: Ui.downloadDir.value.isEmpty ? '' : Ui.downloadDir.value);
  int _conns = Ui.conns.value;
  String _kind = 'http';
  String _engine = Ui.engine.value;

  @override
  void dispose() { _url.dispose(); _name.dispose(); _dir.dispose(); super.dispose(); }

  String _guessName(String url) {
    final p = Uri.tryParse(url.trim());
    if (p == null) return '';
    final last = p.pathSegments.isEmpty ? '' : p.pathSegments.last;
    return last.isEmpty ? '' : Uri.decodeComponent(last);
  }

  String _engineLabel(String id) {
    final e = Ui.engines.firstWhere((x) => x.id == id, orElse: () => Ui.engines.first);
    return '${e.letter} · ${e.name}';
  }

  Future<void> _submit() async {
    final url = _url.text.trim();
    if (url.isEmpty || !(url.startsWith('http://') || url.startsWith('https://'))) {
      ScaffoldMessenger.of(context).showSnackBar(const SnackBar(content: Text('请输入 http/https 开头的链接')));
      return;
    }
    var dir = _dir.text.trim();
    if (dir.isEmpty) {
      final d = await getDownloadsDirectory();
      dir = d?.path ?? Directory.current.path;
      Ui.downloadDir.value = dir;
    }
    var name = _name.text.trim();
    if (name.isEmpty) name = _guessName(url);
    if (name.isEmpty) name = 'download-${DateTime.now().millisecondsSinceEpoch}';
    QwBridge.instance.add(url: url, dir: dir, name: name, conns: _conns, kind: _kind, engine: _engine);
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
      contentPadding: const EdgeInsets.symmetric(horizontal: 12, vertical: 13),
      enabledBorder: OutlineInputBorder(
        borderRadius: BorderRadius.circular(11),
        borderSide: BorderSide(color: dark ? Colors.white.withOpacity(0.10) : Colors.black.withOpacity(0.09)),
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
                const Icon(Icons.add_circle_outline_rounded, size: 18, color: Color(0xFF4B96FF)),
                const SizedBox(width: 8),
                const Text('新建下载任务', style: TextStyle(fontSize: 17, fontWeight: FontWeight.w700)),
                const Spacer(),
                IconButton(onPressed: () => Navigator.pop(context), icon: const Icon(Icons.close_rounded, size: 17)),
              ]),
              const SizedBox(height: 14),
              TextField(controller: _url, autofocus: true, decoration: deco('下载链接（http / https）'),
                style: const TextStyle(fontSize: 12), onChanged: (v) {
                  if (_name.text.isEmpty) {
                    final g = _guessName(v);
                    if (g.isNotEmpty) _name.text = g;
                  }
                  setState(() {});
                }),
              const SizedBox(height: 10),
              Row(children: [
                Expanded(child: TextField(controller: _name, decoration: deco('文件名（留空自动识别）'), style: const TextStyle(fontSize: 12))),
                const SizedBox(width: 10),
                Expanded(child: TextField(controller: _dir, decoration: deco('保存目录'), style: const TextStyle(fontSize: 12))),
              ]),
              const SizedBox(height: 14),
              Row(children: [
                _KindChip(text: '普通直链', selected: _kind == 'http', onTap: () => setState(() => _kind = 'http')),
                const SizedBox(width: 8),
                _KindChip(text: '视频（yt-dlp）', selected: _kind == 'video', onTap: () => setState(() => _kind = 'video')),
                const Spacer(),
                Text(_engineLabel(_engine), style: TextStyle(fontSize: 11, color: dark ? Colors.white60 : Colors.black54)),
              ]),
              if (_kind == 'http')
                Slider(value: _conns.toDouble(), min: 1, max: 1024, divisions: 127,
                  onChanged: (v) => setState(() => _conns = v.round())),
              const SizedBox(height: 4),
              Row(children: [
                Text(_kind == 'video' ? '视频任务由 yt-dlp 处理，支持 B 站/YouTube 等上千站点。' : '8～16 最稳；64 以上属于极限档，只有服务器不限流才有意义，1024 基本一定会被限流或封 IP。',
                  style: TextStyle(fontSize: 10, color: hint)),
                const Spacer(),
                LiquidButton(text: '开始下载', icon: Icons.arrow_downward_rounded, onTap: _submit),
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
  const _KindChip({required this.text, required this.selected, required this.onTap});
  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    return GestureDetector(
      onTap: onTap,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(8),
          color: selected ? const Color(0xFF2F7BFF).withOpacity(dark ? 0.2 : 0.10) : Colors.transparent,
          border: Border.all(color: selected ? const Color(0xFF4B96FF).withOpacity(0.5) : (dark ? Colors.white12 : Colors.black12)),
        ),
        child: Text(text, style: TextStyle(fontSize: 10.5, color: selected ? const Color(0xFF4B96FF) : (dark ? Colors.white54 : Colors.black54))),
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
      try { windowManager.addListener(this); } catch (_) {}
    }
    _clip = Timer.periodic(const Duration(seconds: 2), (_) => _watchClipboard());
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
              decoration: InputDecoration(hintText: '输入密码', isDense: true, errorText: err.isEmpty ? null : err),
            ),
          ]),
          actions: [
            TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('退出')),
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
                decoration: InputDecoration(hintText: '输入密码', isDense: true, errorText: err.isEmpty ? null : err),
              ),
            ]),
            actions: [
              TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('取消')),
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
        content: Text('剪贴板里有一个链接：${t.length > 48 ? '${t.substring(0, 48)}…' : t}'),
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
  void onWindowMinimize() { _animPaused = true; _syncTicker(); }

  @override
  void onWindowBlur() { _animPaused = true; _syncTicker(); }

  @override
  void onWindowRestore() { _animPaused = false; _resumeAnim(); _syncTicker(); }

  @override
  void onWindowFocus() { _animPaused = false; _resumeAnim(); _syncTicker(); }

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
      _page.animateToPage(i, duration: const Duration(milliseconds: 300), curve: Ui.soft);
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
      try { windowManager.removeListener(this); } catch (_) {}
    }
    _clip?.cancel();
    _page.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final mat = Ui.material.value;
    final translucent = mat == 'auto' || mat == 'mica' || mat == 'glass' || mat == 'aero';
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
                  begin: Alignment.topLeft, end: Alignment.bottomRight,
                  colors: translucent
                      ? bg.map((c) => c.withOpacity(dark ? 0.78 : 0.86)).toList()
                      : bg,
                ),
              ),
            ),
          ),
          const Positioned.fill(child: AuroraFlow()),
          const Positioned(top: -90, left: -60, child: FloatingBlob(color: Color(0xFF2F7BFF), size: 340, phase: 0)),
          const Positioned(bottom: -110, right: -50, child: FloatingBlob(color: Color(0xFF8A6BFF), size: 380, phase: 2.2)),
          Positioned(
            top: 36, left: 0, right: 0, bottom: 0,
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
                  child: const CompletedPage(),
                ),
                TickerMode(
                  enabled: _index == 2,
                  child: const SettingsPage(),
                ),
                TickerMode(
                  enabled: _index == 3,
                  child: const AboutPage(),
                ),
              ],
            ),
          ),
          const Positioned.fill(child: IgnorePointer(child: WaterRipple())),
          // 无边框窗口的自绘标题栏：拖动区 + 最小化/最大化/关闭。
          const Positioned(top: 0, left: 0, right: 0, child: _WindowBar()),
          Positioned(
            bottom: 18, left: 0, right: 0,
            child: Center(
              child: QwDock(
                index: _index,
                icons: const [Icons.download_rounded, Icons.check_circle_rounded, Icons.tune_rounded, Icons.info_outline_rounded],
                labels: const ['下载', '已完成', '设置', '关于'],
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
