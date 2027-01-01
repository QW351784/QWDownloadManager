import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'bridge.dart';
import 'state.dart';
import 'theme.dart';
import 'widgets.dart';

/// 云析（YunX）合入页：网盘分享 / 视频链接识别，解析历史、收藏与账号管理。
///
/// 逻辑全部走 Rust 侧 `native/src/yunx/`（由 YunX-Unified 逐行移植，AGPL-3.0-or-later，
/// Copyright (C) 2026 CYQawa and YunX contributors），Dart 只负责展示与调用 FFI。
class YunxPage extends StatefulWidget {
  const YunxPage({super.key});

  @override
  State<YunxPage> createState() => _YunxPageState();
}

class _YunxPageState extends State<YunxPage> {
  int _tab = 0;
  static const _tabLabels = ['识别', '历史', '收藏', '账号'];
  static const _tabIcons = [
    Icons.auto_awesome_rounded,
    Icons.history_rounded,
    Icons.bookmark_rounded,
    Icons.manage_accounts_rounded,
  ];

  final _input = TextEditingController();
  final _search = TextEditingController();
  final _nameCtrl = TextEditingController();
  final _accNick = TextEditingController();
  final _accCred = TextEditingController();
  final _accRemark = TextEditingController();

  Map<String, dynamic>? _catalog;
  Map<String, dynamic>? _detect;
  Map<String, dynamic>? _parse;
  String _nameOut = '';

  List<Map<String, dynamic>> _history = [];
  String _histSource = '';
  List<Map<String, dynamic>> _bookmarks = [];
  List<String> _categories = [];
  String _bookmarkCat = '';
  List<Map<String, dynamic>> _accounts = [];
  String _accPlatform = '';

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addPostFrameCallback((_) => _bootstrap());
  }

  @override
  void dispose() {
    _input.dispose();
    _search.dispose();
    _nameCtrl.dispose();
    _accNick.dispose();
    _accCred.dispose();
    _accRemark.dispose();
    super.dispose();
  }

  void _bootstrap() {
    final cat = QwBridge.instance.yunxCatalog();
    if (cat['ok'] == true) {
      final list = ((cat['accountPlatforms'] as List?) ?? [])
          .map((e) => Map<String, dynamic>.from(e as Map))
          .toList();
      setState(() {
        _catalog = cat;
        if (_accPlatform.isEmpty && list.isNotEmpty) _accPlatform = list.first['key'] as String;
      });
    }
    _loadHistory();
    _loadBookmarks();
    _loadAccounts();
  }

  void _toast(String message) {
    if (!mounted) return;
    ScaffoldMessenger.maybeOf(context)?.showSnackBar(SnackBar(content: Text(message)));
  }

  String _platformName(String key) {
    final cat = _catalog;
    if (cat != null) {
      for (final p in (cat['cloudPlatforms'] as List? ?? const [])) {
        if ((p as Map)['key'] == key) return p['name'] as String? ?? key;
      }
      for (final s in (cat['videoSites'] as List? ?? const [])) {
        if ((s as Map)['key'] == key) return s['name'] as String? ?? key;
      }
    }
    if (key.startsWith('video:')) {
      final site = key.substring(6).toLowerCase();
      for (final s in (_catalog?['videoSites'] as List? ?? const [])) {
        if ((s as Map)['key'] == site) return s['name'] as String? ?? key;
      }
    }
    return key;
  }

  String _fmtTime(int ms) {
    if (ms <= 0) return '';
    final d = DateTime.fromMillisecondsSinceEpoch(ms);
    String two(int n) => n.toString().padLeft(2, '0');
    return '${d.year}-${two(d.month)}-${two(d.day)} ${two(d.hour)}:${two(d.minute)}';
  }

  // -------------------------------------------------------------------------
  // 识别
  // -------------------------------------------------------------------------

  void _liveDetect(String text) {
    final t = text.trim();
    if (t.isEmpty) {
      setState(() {
        _detect = null;
        _parse = null;
      });
      return;
    }
    final res = QwBridge.instance.yunxDetect(t);
    setState(() {
      _detect = res['ok'] == true ? res : null;
      _parse = null;
    });
  }

  void _doParse() {
    final t = _input.text.trim();
    if (t.isEmpty) {
      _toast('请先粘贴分享文案或链接');
      return;
    }
    final res = QwBridge.instance.yunxParse(t);
    if (res['ok'] != true) {
      _toast(res['error']?.toString() ?? '解析失败');
      return;
    }
    setState(() {
      _parse = res;
      _detect = {'ok': true, 'input': res['input']};
    });
    _loadHistory();
    final support = res['support'];
    if (support is Map) _toast(support['message']?.toString() ?? '已识别');
  }

  Future<void> _addDownload() async {
    final t = _input.text.trim();
    if (t.isEmpty) return;
    final res = QwBridge.instance.yunxAddDownload(
      t,
      dir: Ui.downloadDir.value,
      conns: Ui.conns.value,
      engine: '',
    );
    if (res['ok'] == true) {
      _toast('已添加到下载队列（任务 #${res['id']}，引擎 ${res['engine']}）');
    } else {
      _toast(res['error']?.toString() ?? '添加下载失败');
    }
  }

  Future<void> _bookmarkFromResult() async {
    final input = (_parse?['input'] ?? _detect?['input']) as Map?;
    if (input == null || input['kind'] != 'cloudShare') return;
    final res = QwBridge.instance.yunxBookmarkSave({
      'id': 0,
      'link': input['url'] ?? '',
      'title': '',
      'platform': input['platform'] ?? '',
      'pwd': input['pwd'] ?? '',
      'category': '未分类',
      'homePinned': false,
      'homeLabel': '',
      'createTime': 0,
    });
    if (res['ok'] == true) {
      _toast('已加入收藏');
      _loadBookmarks();
    } else {
      _toast(res['error']?.toString() ?? '收藏失败');
    }
  }

  void _nameTool(bool sanitize) {
    final raw = _nameCtrl.text;
    if (raw.trim().isEmpty) {
      setState(() => _nameOut = '');
      return;
    }
    final out = sanitize
        ? QwBridge.instance.yunxSanitizeName(raw)
        : QwBridge.instance.yunxNormalizeName(raw);
    setState(() => _nameOut = out);
  }

  // -------------------------------------------------------------------------
  // 历史 / 收藏 / 账号
  // -------------------------------------------------------------------------

  void _loadHistory() {
    final res = QwBridge.instance.yunxHistoryList(
      query: _search.text.trim(),
      sourceType: _histSource,
    );
    if (res['ok'] != true) return;
    final list = ((res['data'] as List?) ?? [])
        .map((e) => Map<String, dynamic>.from(e as Map))
        .toList();
    if (!mounted) return;
    setState(() => _history = list);
  }

  Future<void> _deleteHistory(String id) async {
    final res = QwBridge.instance.yunxHistoryDelete([id]);
    if (res['ok'] == true) {
      _loadHistory();
    } else {
      _toast(res['error']?.toString() ?? '删除失败');
    }
  }

  Future<void> _clearHistory() async {
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => QDialog(
        icon: Icons.delete_sweep_rounded,
        title: '清空解析历史',
        body: '将删除全部 ${_history.length} 条解析历史，操作不可撤销。',
        okText: '清空',
        cancelText: '取消',
        onOk: () => Navigator.of(ctx).pop(true),
      ),
    );
    if (ok != true) return;
    final res = QwBridge.instance.yunxHistoryClear();
    if (res['ok'] == true) {
      _loadHistory();
      _toast('解析历史已清空');
    } else {
      _toast(res['error']?.toString() ?? '清空失败');
    }
  }

  void _reuseHistory(Map<String, dynamic> entry) {
    _input.text = (entry['link'] ?? '').toString();
    setState(() => _tab = 0);
    _liveDetect(_input.text);
  }

  void _loadBookmarks() {
    final res = QwBridge.instance.yunxBookmarksList();
    if (res['ok'] != true) return;
    final data = res['data'];
    if (data is! Map) return;
    final list = ((data['bookmarks'] as List?) ?? [])
        .map((e) => Map<String, dynamic>.from(e as Map))
        .toList();
    final cats = ((data['categories'] as List?) ?? []).map((e) => e.toString()).toList();
    if (!mounted) return;
    setState(() {
      _bookmarks = list;
      _categories = cats;
    });
  }

  Future<void> _togglePin(Map<String, dynamic> b) async {
    final id = (b['id'] as num).toInt();
    final pinned = b['homePinned'] == true;
    String label = '';
    if (!pinned) {
      final ctrl = TextEditingController(text: (b['homeLabel'] ?? '').toString());
      final value = await showDialog<String>(
        context: context,
        builder: (ctx) => QDialog(
          icon: Icons.push_pin_rounded,
          title: '置顶到首页',
          body: '可填 1~2 个字的首页标签（可留空沿用原值）。',
          okText: '置顶',
          cancelText: '取消',
          child: TextField(
            controller: ctrl,
            maxLength: 2,
            decoration: const InputDecoration(hintText: '首页标签（最多 2 字）'),
          ),
          onOk: () => Navigator.of(ctx).pop(ctrl.text),
        ),
      );
      ctrl.dispose();
      if (value == null) return;
      label = value;
    }
    final res = QwBridge.instance.yunxBookmarkTogglePin(id, label: label);
    if (res['ok'] == true) {
      _loadBookmarks();
    } else {
      _toast(res['error']?.toString() ?? '置顶失败');
    }
  }

  Future<void> _deleteBookmark(int id) async {
    final res = QwBridge.instance.yunxBookmarkDelete(id);
    if (res['ok'] == true) {
      _loadBookmarks();
      if (mounted) setState(() {});
    } else {
      _toast(res['error']?.toString() ?? '删除失败');
    }
  }

  void _loadAccounts() {
    if (_accPlatform.isEmpty) {
      if (mounted) setState(() => _accounts = []);
      return;
    }
    final res = QwBridge.instance.yunxAccountsList(platform: _accPlatform);
    if (res['ok'] != true) return;
    final data = res['data'];
    final list = data is Map
        ? ((data['accounts'] as List?) ?? [])
            .map((e) => Map<String, dynamic>.from(e as Map))
            .toList()
        : <Map<String, dynamic>>[];
    if (!mounted) return;
    setState(() => _accounts = list);
  }

  String _credKeyFor(String platform) {
    if (platform.startsWith('video:')) return 'cookie';
    if (platform == 'xunlei' || platform == 'pan123' || platform == 'guangya') {
      return 'accessToken';
    }
    if (platform == 'ilanzou') return 'appToken';
    return 'cookie';
  }

  Future<void> _saveAccount() async {
    if (_accPlatform.isEmpty) {
      _toast('请先选择平台');
      return;
    }
    final cred = _accCred.text.trim();
    if (cred.isEmpty) {
      _toast('请填写凭据（Cookie / Token）');
      return;
    }
    final key = _credKeyFor(_accPlatform);
    final res = QwBridge.instance.yunxAccountSave({
      'id': '$_accPlatform:${DateTime.now().millisecondsSinceEpoch}',
      'platform': _accPlatform,
      'nickname': _accNick.text.trim().isEmpty ? _platformName(_accPlatform) : _accNick.text.trim(),
      'isPrimary': false,
      'remark': _accRemark.text.trim(),
      'updatedAt': 0,
      'credentials': {key: cred},
      'extra': <String, String>{},
    });
    if (res['ok'] == true) {
      _accNick.clear();
      _accCred.clear();
      _accRemark.clear();
      _loadAccounts();
      _toast('账号已保存');
    } else {
      _toast(res['error']?.toString() ?? '保存失败');
    }
  }

  Future<void> _setPrimary(String id) async {
    final res = QwBridge.instance.yunxAccountSetPrimary(id);
    if (res['ok'] == true) {
      _loadAccounts();
    } else {
      _toast(res['error']?.toString() ?? '设置主账号失败');
    }
  }

  Future<void> _removeAccount(String id) async {
    final res = QwBridge.instance.yunxAccountRemove(id);
    if (res['ok'] == true) {
      _loadAccounts();
      _toast('账号已移除');
    } else {
      _toast(res['error']?.toString() ?? '移除失败');
    }
  }

  // -------------------------------------------------------------------------
  // 构建
  // -------------------------------------------------------------------------

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.fromLTRB(24, 20, 24, 0),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          PageTitle(
            title: '云析',
            subtitle: 'YunX 合入 · 网盘分享 / 视频链接 1:1 识别 · 解析历史 / 收藏 / 账号',
            trailing: _tabBar(context),
          ),
          const SizedBox(height: 14),
          Expanded(child: _buildTab()),
        ],
      ),
    );
  }

  Widget _tabBar(BuildContext context) {
    final primary = Theme.of(context).colorScheme.primary;
    return Wrap(
      spacing: 6,
      children: [
        for (var i = 0; i < _tabLabels.length; i++)
          Padding(
            padding: const EdgeInsets.only(left: 4),
            child: InkWell(
              borderRadius: BorderRadius.circular(20),
              onTap: () => setState(() => _tab = i),
              child: Container(
                padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 7),
                decoration: BoxDecoration(
                  borderRadius: BorderRadius.circular(20),
                  color: _tab == i ? primary.withOpacity(0.16) : Colors.transparent,
                  border: Border.all(
                    color: _tab == i ? primary.withOpacity(0.55) : primary.withOpacity(0.16),
                  ),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Icon(_tabIcons[i], size: 15, color: _tab == i ? primary : null),
                    const SizedBox(width: 5),
                    Text(
                      _tabLabels[i],
                      style: TextStyle(
                        fontSize: 12.5,
                        fontWeight: _tab == i ? FontWeight.w700 : FontWeight.w500,
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ),
      ],
    );
  }

  Widget _buildTab() {
    switch (_tab) {
      case 1:
        return _buildHistory();
      case 2:
        return _buildBookmarks();
      case 3:
        return _buildAccounts();
      default:
        return _buildRecognize();
    }
  }

  // ---- 识别 ----

  Widget _buildRecognize() {
    final input = (_parse?['input'] ?? _detect?['input']) as Map?;
    final support = _parse?['support'] as Map?;
    final historySaved = _parse?['history'];
    return ListView(
      padding: const EdgeInsets.only(bottom: 130),
      children: [
        LiquidGlass(
          radius: 22,
          padding: const EdgeInsets.all(18),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              TextField(
                controller: _input,
                maxLines: 3,
                minLines: 2,
                onChanged: _liveDetect,
                decoration: const InputDecoration(
                  hintText: '粘贴分享文案、网盘链接或视频链接…\n例如：https://pan.quark.cn/s/xxxx?pwd=abcd',
                  border: OutlineInputBorder(),
                ),
              ),
              const SizedBox(height: 12),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                children: [
                  LiquidButton(
                    text: '识别并解析',
                    icon: Icons.auto_awesome_rounded,
                    onTap: _doParse,
                  ),
                  LiquidButton(
                    text: '清空',
                    icon: Icons.clear_rounded,
                    primary: false,
                    onTap: () {
                      _input.clear();
                      setState(() {
                        _detect = null;
                        _parse = null;
                      });
                    },
                  ),
                ],
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        if (input != null)
          LiquidGlass(
            radius: 22,
            padding: const EdgeInsets.all(18),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  children: [
                    Icon(_kindIcon(input['kind']?.toString() ?? ''), size: 18),
                    const SizedBox(width: 8),
                    Expanded(
                      child: Text(
                        '${input['kindLabel'] ?? '识别结果'}',
                        style: const TextStyle(fontSize: 15, fontWeight: FontWeight.w700),
                      ),
                    ),
                    _badge(
                      _primaryTag(input),
                      color: Theme.of(context).colorScheme.primary,
                    ),
                  ],
                ),
                const SizedBox(height: 10),
                _kv('原始文本', input['rawText']?.toString() ?? ''),
                if (input['platformName'] != null) _kv('平台', input['platformName'].toString()),
                if (input['siteName'] != null) _kv('站点', input['siteName'].toString()),
                if (input['shareId'] != null) _kv('分享 ID', input['shareId'].toString()),
                if (input['pwd'] != null) _kv('提取码', input['pwd'].toString()),
                if (input['videoKind'] != null) _kv('视频类型', input['videoKind'].toString()),
                if (input['url'] != null) _kv('链接', input['url'].toString()),
                if (input['fileName'] != null) _kv('文件名', input['fileName'].toString()),
                if (input['mime'] != null) _kv('MIME', input['mime'].toString()),
                if (input['code'] != null) _kv('口令', input['code'].toString()),
                if (input['codeType'] != null)
                  _kv('口令类型', input['codeType'] == 2 ? '全中文口令' : '混合口令'),
                if (input['keyword'] != null) _kv('关键词', input['keyword'].toString()),
                if (input['isShortLink'] == true) _kv('短链', '是'),
                if (support != null) ...[
                  const SizedBox(height: 10),
                  Container(
                    width: double.infinity,
                    padding: const EdgeInsets.all(10),
                    decoration: BoxDecoration(
                      borderRadius: BorderRadius.circular(12),
                      color: (support['downloadable'] == true
                              ? Colors.green
                              : Colors.orange)
                          .withOpacity(0.12),
                    ),
                    child: Text(
                      support['message']?.toString() ?? '',
                      style: const TextStyle(fontSize: 12, height: 1.5),
                    ),
                  ),
                ],
                if (historySaved is Map && historySaved['saved'] == true)
                  Padding(
                    padding: const EdgeInsets.only(top: 8),
                    child: Text(
                      '已写入解析历史',
                      style: TextStyle(
                        fontSize: 11.5,
                        color: Theme.of(context).colorScheme.primary,
                      ),
                    ),
                  ),
                const SizedBox(height: 12),
                Wrap(
                  spacing: 8,
                  runSpacing: 8,
                  children: [
                    if (support?['downloadable'] == true)
                      LiquidButton(
                        text: '添加到下载',
                        icon: Icons.download_rounded,
                        onTap: _addDownload,
                      ),
                    if (input['kind'] == 'cloudShare')
                      LiquidButton(
                        text: '收藏此分享',
                        icon: Icons.bookmark_add_rounded,
                        primary: false,
                        onTap: _bookmarkFromResult,
                      ),
                    LiquidButton(
                      text: '复制链接',
                      icon: Icons.copy_rounded,
                      primary: false,
                      onTap: () {
                        final url = (input['url'] ?? '').toString();
                        if (url.isEmpty) return;
                        Clipboard.setData(ClipboardData(text: url));
                        _toast('链接已复制');
                      },
                    ),
                  ],
                ),
              ],
            ),
          ),
        const SizedBox(height: 12),
        LiquidGlass(
          radius: 22,
          padding: const EdgeInsets.all(18),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Row(
                children: [
                  Icon(Icons.drive_file_rename_outline_rounded, size: 17),
                  SizedBox(width: 7),
                  Text('下载命名工具', style: TextStyle(fontSize: 14, fontWeight: FontWeight.w700)),
                ],
              ),
              const SizedBox(height: 4),
              Text(
                '规范化重名后缀（a.apk (1) → a (1).apk）与净化 Windows 非法字符。',
                style: TextStyle(
                  fontSize: 11.5,
                  color: Theme.of(context).brightness == Brightness.dark
                      ? Colors.white54
                      : Colors.black45,
                ),
              ),
              const SizedBox(height: 10),
              Row(
                children: [
                  Expanded(
                    child: TextField(
                      controller: _nameCtrl,
                      decoration: const InputDecoration(
                        hintText: '输入文件名预览',
                        border: OutlineInputBorder(),
                        isDense: true,
                      ),
                      onChanged: (_) => _nameTool(false),
                    ),
                  ),
                  const SizedBox(width: 8),
                  LiquidButton(text: '规范化', primary: false, onTap: () => _nameTool(false)),
                  const SizedBox(width: 6),
                  LiquidButton(text: '净化', primary: false, onTap: () => _nameTool(true)),
                ],
              ),
              if (_nameOut.isNotEmpty) ...[
                const SizedBox(height: 10),
                SelectableText(_nameOut, style: const TextStyle(fontSize: 12.5)),
              ],
            ],
          ),
        ),
      ],
    );
  }

  IconData _kindIcon(String kind) {
    switch (kind) {
      case 'cloudShare':
        return Icons.cloud_rounded;
      case 'video':
        return Icons.smart_display_rounded;
      case 'c139Kouling':
      case 'xunleiKouling':
      case 'starSeaCommand':
        return Icons.key_rounded;
      case 'directUrl':
        return Icons.link_rounded;
      default:
        return Icons.help_outline_rounded;
    }
  }

  String _primaryTag(Map input) {
    if (input['platformName'] != null) return input['platformName'].toString();
    if (input['siteName'] != null) return input['siteName'].toString();
    return input['kindLabel']?.toString() ?? '';
  }

  Widget _kv(String k, String v) {
    if (v.isEmpty) return const SizedBox.shrink();
    return Padding(
      padding: const EdgeInsets.only(bottom: 5),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          SizedBox(
            width: 68,
            child: Text(
              k,
              style: TextStyle(
                fontSize: 12,
                color: Theme.of(context).brightness == Brightness.dark
                    ? Colors.white54
                    : Colors.black45,
              ),
            ),
          ),
          Expanded(
            child: SelectableText(v, style: const TextStyle(fontSize: 12.5, height: 1.45)),
          ),
        ],
      ),
    );
  }

  Widget _badge(String text, {Color? color}) {
    final c = color ?? Theme.of(context).colorScheme.primary;
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 9, vertical: 3),
      decoration: BoxDecoration(
        borderRadius: BorderRadius.circular(20),
        color: c.withOpacity(0.14),
      ),
      child: Text(text, style: TextStyle(fontSize: 11, fontWeight: FontWeight.w700, color: c)),
    );
  }

  Widget _smallIconButton(IconData icon, String tip, VoidCallback onTap, {bool danger = false}) {
    final c = danger ? Colors.redAccent : null;
    return Tooltip(
      message: tip,
      child: InkWell(
        borderRadius: BorderRadius.circular(10),
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.all(6),
          child: Icon(icon, size: 17, color: c),
        ),
      ),
    );
  }

  // ---- 历史 ----

  Widget _buildHistory() {
    return Column(
      children: [
        Row(
          children: [
            Expanded(
              child: TextField(
                controller: _search,
                decoration: const InputDecoration(
                  hintText: '搜索标题 / 作者 / 平台 / 链接',
                  prefixIcon: Icon(Icons.search_rounded, size: 18),
                  border: OutlineInputBorder(),
                  isDense: true,
                ),
                onChanged: (_) => _loadHistory(),
              ),
            ),
            const SizedBox(width: 8),
            DropdownButton<String>(
              value: _histSource,
              underline: const SizedBox.shrink(),
              items: const [
                DropdownMenuItem(value: '', child: Text('全部来源', style: TextStyle(fontSize: 12.5))),
                DropdownMenuItem(value: 'DRIVE', child: Text('网盘', style: TextStyle(fontSize: 12.5))),
                DropdownMenuItem(value: 'VIDEO', child: Text('视频', style: TextStyle(fontSize: 12.5))),
                DropdownMenuItem(value: 'GITHUB', child: Text('GitHub', style: TextStyle(fontSize: 12.5))),
              ],
              onChanged: (v) {
                _histSource = v ?? '';
                _loadHistory();
              },
            ),
            const SizedBox(width: 4),
            LiquidButton(text: '清空', primary: false, onTap: _history.isEmpty ? null : _clearHistory),
          ],
        ),
        const SizedBox(height: 10),
        Expanded(
          child: _history.isEmpty
              ? const EmptyHint(
                  icon: Icons.history_rounded,
                  title: '还没有解析历史',
                  body: '在「识别」页解析网盘分享或视频链接后，会自动记录到这里（同一链接只保留最新一次）。',
                )
              : ListView.separated(
                  padding: const EdgeInsets.only(bottom: 120),
                  itemCount: _history.length,
                  separatorBuilder: (_, __) => const SizedBox(height: 8),
                  itemBuilder: (ctx, i) => _historyTile(_history[i]),
                ),
        ),
      ],
    );
  }

  Widget _historyTile(Map<String, dynamic> e) {
    final source = (e['sourceType'] ?? '').toString();
    final isVideo = source == 'VIDEO';
    final title = (e['title'] ?? '').toString();
    final link = (e['link'] ?? '').toString();
    final pwd = (e['pwd'] ?? '').toString();
    final platform = (e['platform'] ?? '').toString();
    final time = _fmtTime((e['lastResolvedAt'] as num?)?.toInt() ?? 0);
    return LiquidGlass(
      radius: 18,
      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 11),
      child: Row(
        children: [
          Icon(isVideo ? Icons.smart_display_rounded : Icons.cloud_rounded, size: 18),
          const SizedBox(width: 10),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  children: [
                    _badge(_platformName(platform)),
                    const SizedBox(width: 6),
                    if (title.isNotEmpty)
                      Expanded(
                        child: Text(
                          title,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
                        ),
                      ),
                  ],
                ),
                const SizedBox(height: 3),
                Text(
                  link,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 11.5,
                    color: Theme.of(context).brightness == Brightness.dark
                        ? Colors.white54
                        : Colors.black45,
                  ),
                ),
                const SizedBox(height: 2),
                Text(
                  [if (pwd.isNotEmpty) '提取码 $pwd', if (time.isNotEmpty) time, source].join(' · '),
                  style: TextStyle(
                    fontSize: 11,
                    color: Theme.of(context).brightness == Brightness.dark
                        ? Colors.white38
                        : Colors.black38,
                  ),
                ),
              ],
            ),
          ),
          _smallIconButton(Icons.download_outlined, '填回识别框', () => _reuseHistory(e)),
          _smallIconButton(Icons.delete_outline_rounded, '删除', () => _deleteHistory(e['id'].toString()),
              danger: true),
        ],
      ),
    );
  }

  // ---- 收藏 ----

  Widget _buildBookmarks() {
    final filtered = _bookmarkCat.isEmpty
        ? _bookmarks
        : _bookmarks.where((b) => b['category'] == _bookmarkCat).toList();
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        SizedBox(
          height: 34,
          child: ListView(
            scrollDirection: Axis.horizontal,
            children: [
              _catChip('全部', ''),
              for (final c in _categories) _catChip(c, c),
            ],
          ),
        ),
        const SizedBox(height: 10),
        Expanded(
          child: filtered.isEmpty
              ? EmptyHint(
                  icon: Icons.bookmark_border_rounded,
                  title: _bookmarks.isEmpty ? '还没有收藏' : '该分类下暂无收藏',
                  body: '在「识别」页解析网盘分享后点「收藏此分享」，即可按分类整理并置顶到首页。',
                )
              : ListView.separated(
                  padding: const EdgeInsets.only(bottom: 120),
                  itemCount: filtered.length,
                  separatorBuilder: (_, __) => const SizedBox(height: 8),
                  itemBuilder: (ctx, i) => _bookmarkTile(filtered[i]),
                ),
        ),
      ],
    );
  }

  Widget _catChip(String label, String value) {
    final active = _bookmarkCat == value;
    final c = Theme.of(context).colorScheme.primary;
    return Padding(
      padding: const EdgeInsets.only(right: 6),
      child: InkWell(
        borderRadius: BorderRadius.circular(18),
        onTap: () => setState(() => _bookmarkCat = value),
        child: Container(
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(18),
            color: active ? c.withOpacity(0.16) : Colors.transparent,
            border: Border.all(color: c.withOpacity(active ? 0.55 : 0.18)),
          ),
          child: Text(
            label,
            style: TextStyle(fontSize: 12, fontWeight: active ? FontWeight.w700 : FontWeight.w500),
          ),
        ),
      ),
    );
  }

  Widget _bookmarkTile(Map<String, dynamic> b) {
    final id = (b['id'] as num?)?.toInt() ?? 0;
    final link = (b['link'] ?? '').toString();
    final title = (b['title'] ?? '').toString();
    final platform = (b['platform'] ?? '').toString();
    final pwd = (b['pwd'] ?? '').toString();
    final category = (b['category'] ?? '未分类').toString();
    final pinned = b['homePinned'] == true;
    final homeLabel = (b['homeLabel'] ?? '').toString();
    return LiquidGlass(
      radius: 18,
      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 11),
      child: Row(
        children: [
          Icon(pinned ? Icons.push_pin_rounded : Icons.bookmark_rounded,
              size: 18, color: pinned ? Theme.of(context).colorScheme.primary : null),
          const SizedBox(width: 10),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  children: [
                    _badge(category),
                    const SizedBox(width: 6),
                    if (platform.isNotEmpty) _badge(_platformName(platform)),
                    const SizedBox(width: 6),
                    if (title.isNotEmpty)
                      Expanded(
                        child: Text(
                          title,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
                        ),
                      ),
                  ],
                ),
                const SizedBox(height: 3),
                Text(
                  link,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 11.5,
                    color: Theme.of(context).brightness == Brightness.dark
                        ? Colors.white54
                        : Colors.black45,
                  ),
                ),
                const SizedBox(height: 2),
                Text(
                  [if (pwd.isNotEmpty) '提取码 $pwd', if (pinned) '首页标签：${homeLabel.isEmpty ? '已置顶' : homeLabel}']
                      .join(' · '),
                  style: TextStyle(
                    fontSize: 11,
                    color: Theme.of(context).brightness == Brightness.dark
                        ? Colors.white38
                        : Colors.black38,
                  ),
                ),
              ],
            ),
          ),
          _smallIconButton(Icons.copy_rounded, '复制链接', () {
            Clipboard.setData(ClipboardData(text: link));
            _toast('链接已复制');
          }),
          _smallIconButton(pinned ? Icons.push_pin_outlined : Icons.push_pin_rounded,
              pinned ? '取消置顶' : '置顶到首页', () => _togglePin(b)),
          _smallIconButton(Icons.delete_outline_rounded, '删除', () => _deleteBookmark(id), danger: true),
        ],
      ),
    );
  }

  // ---- 账号 ----

  Widget _buildAccounts() {
    final platforms = ((_catalog?['accountPlatforms'] as List?) ?? [])
        .map((e) => Map<String, dynamic>.from(e as Map))
        .toList();
    if (platforms.isEmpty) {
      return const EmptyHint(
        icon: Icons.manage_accounts_rounded,
        title: '平台目录未就绪',
        body: '云析平台目录由 Rust 层 qw_yunx_catalog 提供；若持续为空请重启应用。',
      );
    }
    if (_accPlatform.isEmpty) _accPlatform = platforms.first['key'] as String;
    final credKey = _credKeyFor(_accPlatform);
    final credLabel = credKey == 'cookie'
        ? 'Cookie'
        : credKey == 'accessToken'
            ? 'Access Token'
            : 'App Token';
    return ListView(
      padding: const EdgeInsets.only(bottom: 130),
      children: [
        LiquidGlass(
          radius: 22,
          padding: const EdgeInsets.all(16),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  const Icon(Icons.manage_accounts_rounded, size: 18),
                  const SizedBox(width: 8),
                  const Text('账号凭据', style: TextStyle(fontSize: 14, fontWeight: FontWeight.w700)),
                  const Spacer(),
                  DropdownButton<String>(
                    value: _accPlatform,
                    underline: const SizedBox.shrink(),
                    items: [
                      for (final p in platforms)
                        DropdownMenuItem(
                          value: p['key'] as String,
                          child: Text(p['name'] as String? ?? '${p['key']}', style: const TextStyle(fontSize: 12.5)),
                        ),
                    ],
                    onChanged: (v) {
                      if (v == null) return;
                      setState(() {
                        _accPlatform = v;
                        _accounts = [];
                      });
                      _loadAccounts();
                    },
                  ),
                ],
              ),
              const SizedBox(height: 4),
              Text(
                '凭据字段：$credLabel。云析按平台区分：夸克/UC/百度/139/115/蓝奏/视频平台用 Cookie，'
                '迅雷/123 云盘/光鸭用 Access Token，蓝奏云优享版用 App Token。',
                style: TextStyle(
                  fontSize: 11.5,
                  height: 1.5,
                  color: Theme.of(context).brightness == Brightness.dark
                      ? Colors.white54
                      : Colors.black45,
                ),
              ),
              const SizedBox(height: 10),
              Row(
                children: [
                  Expanded(
                    child: TextField(
                      controller: _accNick,
                      decoration: const InputDecoration(
                        labelText: '昵称/备注名',
                        border: OutlineInputBorder(),
                        isDense: true,
                      ),
                    ),
                  ),
                  const SizedBox(width: 8),
                  Expanded(
                    flex: 2,
                    child: TextField(
                      controller: _accCred,
                      decoration: InputDecoration(
                        labelText: credLabel,
                        border: const OutlineInputBorder(),
                        isDense: true,
                      ),
                    ),
                  ),
                ],
              ),
              const SizedBox(height: 8),
              Row(
                children: [
                  Expanded(
                    child: TextField(
                      controller: _accRemark,
                      decoration: const InputDecoration(
                        labelText: '备注（可选）',
                        border: OutlineInputBorder(),
                        isDense: true,
                      ),
                    ),
                  ),
                  const SizedBox(width: 8),
                  LiquidButton(text: '保存账号', icon: Icons.save_rounded, onTap: _saveAccount),
                ],
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        if (_accounts.isEmpty)
          EmptyHint(
            icon: Icons.person_off_rounded,
            title: '${_platformName(_accPlatform)} 还没有账号',
            body: '同一平台可保存多个账号；第一个账号自动设为主账号，删除主账号时会自动由最近更新的可用账号接任。',
          )
        else
          for (final a in _accounts) _accountTile(a),
      ],
    );
  }

  Widget _accountTile(Map<String, dynamic> a) {
    final id = (a['id'] ?? '').toString();
    final primary = a['isPrimary'] == true;
    final creds = (a['credentials'] as Map?) ?? const {};
    final credSummary = creds.entries
        .map((e) {
          final v = e.value.toString();
          final masked = v.length <= 8 ? '••••' : '${v.substring(0, 4)}…${v.substring(v.length - 4)}';
          return '${e.key}: $masked';
        })
        .join(' · ');
    final remark = (a['remark'] ?? '').toString();
    final updated = _fmtTime((a['updatedAt'] as num?)?.toInt() ?? 0);
    return Padding(
      padding: const EdgeInsets.only(bottom: 8),
      child: LiquidGlass(
        radius: 18,
        padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 11),
        child: Row(
          children: [
            Icon(primary ? Icons.verified_user_rounded : Icons.person_rounded,
                size: 18, color: primary ? Theme.of(context).colorScheme.primary : null),
            const SizedBox(width: 10),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    children: [
                      Text(
                        (a['nickname'] ?? '').toString().isEmpty ? id : a['nickname'].toString(),
                        style: const TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
                      ),
                      const SizedBox(width: 6),
                      if (primary) _badge('主账号'),
                      if (remark.isNotEmpty) ...[
                        const SizedBox(width: 6),
                        Text(remark, style: const TextStyle(fontSize: 11.5)),
                      ],
                    ],
                  ),
                  const SizedBox(height: 3),
                  Text(
                    credSummary.isEmpty ? '未填写凭据' : credSummary,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: TextStyle(
                      fontSize: 11.5,
                      color: Theme.of(context).brightness == Brightness.dark
                          ? Colors.white54
                          : Colors.black45,
                    ),
                  ),
                  if (updated.isNotEmpty)
                    Text(
                      '更新于 $updated',
                      style: TextStyle(
                        fontSize: 11,
                        color: Theme.of(context).brightness == Brightness.dark
                            ? Colors.white38
                            : Colors.black38,
                      ),
                    ),
                ],
              ),
            ),
            if (!primary)
              _smallIconButton(Icons.star_outline_rounded, '设为主账号', () => _setPrimary(id)),
            _smallIconButton(Icons.delete_outline_rounded, '删除账号', () => _removeAccount(id),
                danger: true),
          ],
        ),
      ),
    );
  }
}
