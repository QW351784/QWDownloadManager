import 'package:flutter/material.dart';

Map<String, dynamic> _asMap(dynamic value) =>
    value is Map ? value.cast<String, dynamic>() : <String, dynamic>{};

List<dynamic> _asList(dynamic value) => value is List ? value : const [];

String _str(dynamic value) => value == null ? '' : '$value';

int _int(dynamic value) {
  if (value is num) return value.toInt();
  return int.tryParse(_str(value)) ?? 0;
}

/// 对应上游 `cards.py::parseTimeInput`：支持 `mm:ss`、`hh:mm:ss` 与纯秒数。
int parseBiliTimeText(String text) {
  final trimmed = text.trim();
  if (trimmed.isEmpty) return 0;
  final parts = trimmed.split(':');
  try {
    if (parts.length == 2) {
      return int.parse(parts[0]) * 60 + int.parse(parts[1]);
    }
    if (parts.length == 3) {
      return int.parse(parts[0]) * 3600 + int.parse(parts[1]) * 60 + int.parse(parts[2]);
    }
    return int.parse(trimmed);
  } catch (_) {
    return 0;
  }
}

/// 对应上游 `cards.py::toTimeText`。
String toBiliTimeText(int seconds) {
  if (seconds <= 0) return '';
  final m = seconds ~/ 60;
  final s = seconds % 60;
  return '$m:${s.toString().padLeft(2, '0')}';
}

String _formatSize(int bytes) {
  if (bytes <= 0) return '';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  var value = bytes.toDouble();
  var unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit++;
  }
  return unit == 0 ? '${value.round()}${units[unit]}' : '${value.toStringAsFixed(1)}${units[unit]}';
}

class _BiliPageEdit {
  final int index;
  final String bvid;
  final String sectionTitle;
  final int size;
  final int duration;
  final bool manyVideos;
  bool selected;
  String episodeTitle;
  String pagePart;
  final TextEditingController nameCtrl;
  final TextEditingController startCtrl;
  final TextEditingController endCtrl;

  _BiliPageEdit({
    required this.index,
    required this.bvid,
    required this.sectionTitle,
    required this.size,
    required this.duration,
    required this.manyVideos,
    required this.selected,
    required this.episodeTitle,
    required this.pagePart,
    required int startTime,
    required int endTime,
  })  : nameCtrl = TextEditingController(
          text: manyVideos
              ? (episodeTitle.isNotEmpty ? episodeTitle : (bvid.isNotEmpty ? bvid : '#$index'))
              : (pagePart.isNotEmpty ? pagePart : 'P${index + 1}'),
        ),
        startCtrl = TextEditingController(text: toBiliTimeText(startTime)),
        endCtrl = TextEditingController(text: toBiliTimeText(endTime));

  int get startTime => parseBiliTimeText(startCtrl.text);
  int get endTime => parseBiliTimeText(endCtrl.text);

  void applyName() {
    final text = nameCtrl.text.trim();
    if (manyVideos) {
      if (text.isNotEmpty) episodeTitle = text;
    } else {
      pagePart = text;
    }
  }

  Map<String, dynamic> toJson() {
    applyName();
    return {
      'index': index,
      'selected': selected,
      'episodeTitle': episodeTitle,
      'pagePart': pagePart,
      'startTime': startTime,
      'endTime': endTime,
    };
  }

  void dispose() {
    nameCtrl.dispose();
    startCtrl.dispose();
    endCtrl.dispose();
  }
}

/// Ghost 下载器 Bilibili 草稿/任务选项弹窗：选集、命名、裁剪、画质音质、字幕与弹幕。
class BiliOptionsDialog extends StatefulWidget {
  final Map<String, dynamic> inspect;
  const BiliOptionsDialog({super.key, required this.inspect});

  @override
  State<BiliOptionsDialog> createState() => _BiliOptionsDialogState();
}

class _BiliOptionsDialogState extends State<BiliOptionsDialog> {
  late final Map<String, dynamic> _draft;
  late final Map<String, dynamic> _edit;
  late final bool _hasManyVideos;
  late final bool _hasCover;
  late final List<Map<String, dynamic>> _videoTiers;
  late final List<Map<String, dynamic>> _audioTiers;
  late final List<Map<String, dynamic>> _subtitleChoices;
  late final List<_BiliPageEdit> _pages;
  late final TextEditingController _baseNameCtrl;
  late final TextEditingController _startCtrl;
  late final TextEditingController _endCtrl;

  bool _videoEnabled = true;
  bool _audioEnabled = true;
  bool _coverEnabled = false;
  String _danmakuFormat = '';
  String _videoValue = 'best';
  String _audioValue = 'best';
  late Set<String> _selectedSubs;
  String? _error;

  @override
  void initState() {
    super.initState();
    _draft = _asMap(widget.inspect['draft']);
    _edit = _asMap(widget.inspect['edit']);
    final options = _edit.isNotEmpty ? _edit : _asMap(_draft['bili']);
    _hasManyVideos = _draft['hasManyVideos'] == true;
    _hasCover = _draft['hasCover'] == true;
    _videoEnabled = options['videoEnabled'] != false;
    _audioEnabled = options['audioEnabled'] != false;
    _coverEnabled = _hasCover && options['coverEnabled'] == true;
    final danmaku = _str(options['danmakuFormat']);
    _danmakuFormat = const ['ass', 'xml'].contains(danmaku) ? danmaku : '';
    _baseNameCtrl = TextEditingController(text: _str(options['baseName']));
    _videoTiers = _asList(_draft['videoTiers']).map(_asMap).toList();
    _audioTiers = _asList(_draft['audioTiers']).map(_asMap).toList();
    _subtitleChoices = _asList(_draft['subtitleChoices']).map(_asMap).toList();
    _selectedSubs = _asList(options['subtitleLanguages'])
        .map(_str)
        .where((e) => e.isNotEmpty)
        .toSet();

    final currentVideo = _str(_draft['currentVideoTier']);
    _videoValue = _videoTiers.any((t) => _str(t['value']) == currentVideo)
        ? currentVideo
        : (_videoTiers.isEmpty ? 'best' : _str(_videoTiers.first['value']));
    final currentAudio = _str(_draft['currentAudioTier']);
    _audioValue = _audioTiers.any((t) => _str(t['value']) == currentAudio)
        ? currentAudio
        : (_audioTiers.isEmpty ? 'best' : _str(_audioTiers.first['value']));

    final editPages = <int, Map<String, dynamic>>{};
    for (final raw in _asList(options['pages'])) {
      final map = _asMap(raw);
      editPages[_int(map['index'])] = map;
    }
    final draftPages = _asList(_draft['pages']).map(_asMap).toList();
    _pages = draftPages.map((page) {
      final index = _int(page['index']);
      final edit = editPages[index] ?? const <String, dynamic>{};
      return _BiliPageEdit(
        index: index,
        bvid: _str(page['bvid']),
        sectionTitle: _str(page['sectionTitle']),
        size: _int(page['size']),
        duration: _int(page['duration']),
        manyVideos: _hasManyVideos,
        selected: edit['selected'] is bool ? edit['selected'] == true : page['selected'] != false,
        episodeTitle: _str(edit['episodeTitle'] ?? page['episodeTitle']),
        pagePart: _str(edit['pagePart'] ?? page['pagePart']),
        startTime: _int(edit['startTime'] ?? page['startTime']),
        endTime: _int(edit['endTime'] ?? page['endTime']),
      );
    }).toList();

    final trimPage = draftPages.isNotEmpty ? draftPages.first : const <String, dynamic>{};
    final start = _int(trimPage['startTime']);
    final end = _int(trimPage['endTime']);
    _startCtrl = TextEditingController(text: toBiliTimeText(start));
    _endCtrl = TextEditingController(text: toBiliTimeText(end));
  }

  @override
  void dispose() {
    _baseNameCtrl.dispose();
    _startCtrl.dispose();
    _endCtrl.dispose();
    for (final page in _pages) {
      page.dispose();
    }
    super.dispose();
  }

  Widget _sectionTitle(String text) => Padding(
        padding: const EdgeInsets.only(top: 12, bottom: 6),
        child: Text(text, style: const TextStyle(fontWeight: FontWeight.w600, fontSize: 13)),
      );

  Widget _trackChip(String label, bool selected, VoidCallback onTap) {
    return FilterChip(
      label: Text(label, style: const TextStyle(fontSize: 12)),
      selected: selected,
      onSelected: (_) => onTap(),
    );
  }

  void _selectAll(bool selected) {
    setState(() {
      for (final page in _pages) {
        page.selected = selected;
      }
    });
  }

  void _apply() {
    final selectedCount = _pages.where((p) => p.selected).length;
    if (_pages.isNotEmpty && selectedCount == 0) {
      setState(() => _error = '至少选择一个视频或分P');
      return;
    }
    if (!_videoEnabled && !_audioEnabled && !_coverEnabled && _danmakuFormat.isEmpty) {
      setState(() => _error = '视频、音频、弹幕、封面至少保留一项');
      return;
    }
    final result = <String, dynamic>{
      'videoEnabled': _videoEnabled,
      'audioEnabled': _audioEnabled,
      'coverEnabled': _coverEnabled,
      'danmakuFormat': _danmakuFormat,
      'subtitleLanguages': _selectedSubs.toList()..sort(),
      'pages': _pages.map((p) => p.toJson()).toList(),
    };
    final baseName = _baseNameCtrl.text.trim();
    if (baseName.isNotEmpty) result['baseName'] = baseName;
    if (_videoValue != 'best' && _videoValue.contains('-')) {
      final parts = _videoValue.split('-');
      final qn = int.tryParse(parts[0]);
      final codecid = parts.length > 1 ? int.tryParse(parts[1]) : null;
      if (qn != null && codecid != null) {
        result['videoQuality'] = qn;
        result['videoCodecid'] = codecid;
      }
    }
    if (_audioValue != 'best') {
      final quality = int.tryParse(_audioValue);
      if (quality != null) result['audioQuality'] = quality;
    }
    if (_pages.length == 1 && (_startCtrl.text.trim().isNotEmpty || _endCtrl.text.trim().isNotEmpty)) {
      final start = parseBiliTimeText(_startCtrl.text);
      final end = parseBiliTimeText(_endCtrl.text);
      final only = result['pages'][0] as Map<String, dynamic>;
      only['startTime'] = start;
      only['endTime'] = end;
    }
    Navigator.of(context).pop(result);
  }

  Widget _qualityDropdown({
    required String label,
    required String value,
    required List<Map<String, dynamic>> tiers,
    required ValueChanged<String> onChanged,
  }) {
    final values = tiers.map((t) => _str(t['value'])).toSet();
    final effective = values.contains(value) || value == 'best'
        ? value
        : (tiers.isEmpty ? 'best' : _str(tiers.first['value']));
    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        Text(label, style: const TextStyle(fontSize: 12)),
        const SizedBox(width: 6),
        DropdownButton<String>(
          value: effective,
          isDense: true,
          items: [
            if (tiers.isEmpty || !values.contains(effective))
              const DropdownMenuItem(value: 'best', child: Text('默认', style: TextStyle(fontSize: 12))),
            ...tiers.map((tier) => DropdownMenuItem(
                  value: _str(tier['value']),
                  child: Text(_str(tier['label']), style: const TextStyle(fontSize: 12)),
                )),
          ],
          onChanged: (v) {
            if (v != null) onChanged(v);
          },
        ),
      ],
    );
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final selectedCount = _pages.where((p) => p.selected).length;
    final totalSize = _pages
        .where((p) => p.selected)
        .fold<int>(0, (sum, p) => sum + p.size);
    final controls = <Widget>[
      Text(
        '已选 $selectedCount/${_pages.length}'
        '${totalSize > 0 ? ' · ${_formatSize(totalSize)}' : ''}'
        '${_pages.isNotEmpty && _pages.first.duration > 0 ? ' · 时长 ${toBiliTimeText(_pages.first.duration)}' : ''}',
        style: TextStyle(color: theme.hintColor, fontSize: 12),
      ),
      const SizedBox(height: 8),
      Row(
        children: [
          Expanded(
            child: TextField(
              controller: _baseNameCtrl,
              decoration: const InputDecoration(
                labelText: '文件主名（留空沿用解析标题）',
                isDense: true,
                border: OutlineInputBorder(),
              ),
            ),
          ),
        ],
      ),
      _sectionTitle('视频 / 音频 / 弹幕 / 封面'),
      Wrap(
        spacing: 8,
        runSpacing: 6,
        crossAxisAlignment: WrapCrossAlignment.center,
        children: [
          _trackChip('视频', _videoEnabled, () => setState(() => _videoEnabled = !_videoEnabled)),
          _qualityDropdown(
            label: '画质',
            value: _videoValue,
            tiers: _videoTiers,
            onChanged: (v) => setState(() => _videoValue = v),
          ),
          _trackChip('音频', _audioEnabled, () => setState(() => _audioEnabled = !_audioEnabled)),
          _qualityDropdown(
            label: '音质',
            value: _audioValue,
            tiers: _audioTiers,
            onChanged: (v) => setState(() => _audioValue = v),
          ),
          if (_hasCover)
            _trackChip('封面', _coverEnabled, () => setState(() => _coverEnabled = !_coverEnabled)),
          DropdownButton<String>(
            value: _danmakuFormat,
            isDense: true,
            items: const [
              DropdownMenuItem(value: '', child: Text('弹幕：关闭', style: TextStyle(fontSize: 12))),
              DropdownMenuItem(value: 'xml', child: Text('弹幕：XML', style: TextStyle(fontSize: 12))),
              DropdownMenuItem(value: 'ass', child: Text('弹幕：ASS', style: TextStyle(fontSize: 12))),
            ],
            onChanged: (v) => setState(() => _danmakuFormat = v ?? ''),
          ),
        ],
      ),
      if (_subtitleChoices.isNotEmpty) ...[
        _sectionTitle('字幕'),
        Wrap(
          spacing: 8,
          runSpacing: 6,
          children: _subtitleChoices.map((choice) {
            final value = _str(choice['value']);
            return FilterChip(
              label: Text(_str(choice['label']), style: const TextStyle(fontSize: 12)),
              selected: _selectedSubs.contains(value),
              onSelected: (selected) {
                setState(() {
                  if (selected) {
                    _selectedSubs.add(value);
                  } else {
                    _selectedSubs.remove(value);
                  }
                });
              },
            );
          }).toList(),
        ),
      ],
      if (_pages.length == 1) ...[
        _sectionTitle('截取片段（可留空；支持 mm:ss、hh:mm:ss 或秒）'),
        Row(
          children: [
            SizedBox(
              width: 120,
              child: TextField(
                controller: _startCtrl,
                decoration: const InputDecoration(labelText: '开始', isDense: true, border: OutlineInputBorder()),
              ),
            ),
            const SizedBox(width: 10),
            SizedBox(
              width: 120,
              child: TextField(
                controller: _endCtrl,
                decoration: const InputDecoration(labelText: '结束', isDense: true, border: OutlineInputBorder()),
              ),
            ),
          ],
        ),
      ],
      if (_pages.isNotEmpty) ...[
        _sectionTitle(_hasManyVideos ? '选择视频并改名 / 裁剪' : '选择分P并改名 / 裁剪'),
        Row(
          children: [
            TextButton(onPressed: () => _selectAll(true), child: const Text('全选')),
            TextButton(onPressed: () => _selectAll(false), child: const Text('全不选')),
          ],
        ),
        ConstrainedBox(
          constraints: const BoxConstraints(maxHeight: 230),
          child: ListView.separated(
            shrinkWrap: true,
            itemCount: _pages.length,
            separatorBuilder: (_, __) => const SizedBox(height: 6),
            itemBuilder: (_, i) {
              final page = _pages[i];
              final subtitleParts = <String>[
                if (page.sectionTitle.isNotEmpty) page.sectionTitle,
                if (page.size > 0) _formatSize(page.size),
                if (page.duration > 0) toBiliTimeText(page.duration),
              ];
              return Container(
                padding: const EdgeInsets.fromLTRB(4, 4, 10, 6),
                decoration: BoxDecoration(
                  border: Border.all(color: theme.dividerColor),
                  borderRadius: BorderRadius.circular(8),
                ),
                child: Column(
                  children: [
                    Row(
                      children: [
                        Checkbox(
                          value: page.selected,
                          onChanged: (v) => setState(() => page.selected = v == true),
                        ),
                        Expanded(
                          child: TextField(
                            controller: page.nameCtrl,
                            decoration: InputDecoration(
                              isDense: true,
                              hintText: _hasManyVideos ? '视频名称' : '分P名称',
                              border: const OutlineInputBorder(),
                            ),
                          ),
                        ),
                        const SizedBox(width: 8),
                        Text(subtitleParts.join(' · '), style: TextStyle(fontSize: 11, color: theme.hintColor)),
                      ],
                    ),
                    const SizedBox(height: 6),
                    Row(
                      children: [
                        const SizedBox(width: 40),
                        const Text('裁剪', style: TextStyle(fontSize: 11)),
                        const SizedBox(width: 8),
                        SizedBox(
                          width: 86,
                          child: TextField(
                            controller: page.startCtrl,
                            decoration: const InputDecoration(hintText: '开始', isDense: true, border: OutlineInputBorder()),
                            style: const TextStyle(fontSize: 12),
                          ),
                        ),
                        const SizedBox(width: 8),
                        SizedBox(
                          width: 86,
                          child: TextField(
                            controller: page.endCtrl,
                            decoration: const InputDecoration(hintText: '结束', isDense: true, border: OutlineInputBorder()),
                            style: const TextStyle(fontSize: 12),
                          ),
                        ),
                        const SizedBox(width: 8),
                        const Expanded(child: Text('mm:ss / hh:mm:ss / 秒', style: TextStyle(fontSize: 10))),
                      ],
                    ),
                  ],
                ),
              );
            },
          ),
        ),
      ],
      if (_error != null)
        Padding(
          padding: const EdgeInsets.only(top: 10),
          child: Text(_error!, style: TextStyle(color: theme.colorScheme.error, fontSize: 12)),
        ),
    ];

    return AlertDialog(
      title: Row(
        children: [
          Expanded(
            child: Text(
              'Bilibili 选项 · ${widget.inspect['name'] ?? _draft['name'] ?? ''}',
              overflow: TextOverflow.ellipsis,
            ),
          ),
        ],
      ),
      content: SizedBox(
        width: 660,
        child: ConstrainedBox(
          constraints: BoxConstraints(maxHeight: MediaQuery.of(context).size.height * 0.68),
          child: SingleChildScrollView(
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: controls,
            ),
          ),
        ),
      ),
      actions: [
        TextButton(onPressed: () => Navigator.of(context).pop(), child: const Text('取消')),
        FilledButton(onPressed: _apply, child: const Text('应用选项')),
      ],
    );
  }
}

Future<Map<String, dynamic>?> showBiliOptionsDialog(
  BuildContext context,
  Map<String, dynamic> inspect,
) async {
  return showDialog<Map<String, dynamic>>(
    context: context,
    builder: (_) => BiliOptionsDialog(inspect: inspect),
  );
}
