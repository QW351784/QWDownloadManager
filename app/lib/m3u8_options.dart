import 'package:flutter/material.dart';

Map<String, dynamic> _asMap(dynamic value) =>
    value is Map ? value.cast<String, dynamic>() : <String, dynamic>{};

List<dynamic> _asList(dynamic value) => value is List ? value : const [];

String _str(dynamic value) => value == null ? '' : '$value';

int _int(dynamic value) {
  if (value is num) return value.toInt();
  return int.tryParse(_str(value)) ?? 0;
}

/// Ghost m3u8 新建任务草稿选项编辑弹窗（解析清单后由 [NewTaskDialog] 打开）。
class M3u8OptionsDialog extends StatefulWidget {
  final Map<String, dynamic> inspect;
  const M3u8OptionsDialog({super.key, required this.inspect});

  @override
  State<M3u8OptionsDialog> createState() => _M3u8OptionsDialogState();
}

class _M3u8OptionsDialogState extends State<M3u8OptionsDialog> {
  late final Map<String, dynamic> _draft;
  late final Map<String, dynamic> _edit;
  late final List<Map<String, dynamic>> _videoControl;
  late final List<Map<String, dynamic>> _audioControl;
  late final List<Map<String, dynamic>> _subtitleChoices;

  String _videoValue = 'best';
  String _audioValue = 'all';
  late Set<String> _selectedSubs;
  late final TextEditingController _startCtrl;
  late final TextEditingController _endCtrl;
  late final TextEditingController _keysCtrl;
  late final TextEditingController _keyFileCtrl;
  late final TextEditingController _muxCtrl;
  late final TextEditingController _headersCtrl;
  late final TextEditingController _recordCtrl;
  bool _live = false;
  int _duration = 0;
  String _summary = '';
  String _drmStatus = '';
  List<String> _drmSystems = const [];
  List<String> _drmKids = const [];
  String? _error;

  @override
  void initState() {
    super.initState();
    _live = widget.inspect['isLive'] == true;
    _duration = _int(widget.inspect['duration']);
    _draft = _asMap(widget.inspect['draft']);
    _edit = _asMap(widget.inspect['edit']);
    _summary = _str(_draft['summary']);
    _drmStatus = _str(_draft['drmStatus']);
    _drmSystems = _asList(_draft['drmSystems']).map(_str).toList();
    _drmKids = _asList(_draft['drmKids']).map(_str).toList();
    final controls = _asList(_draft['controls']).map(_asMap).toList();
    _videoControl = controls.where((c) => _str(c['id']) == 'video').toList();
    _audioControl = controls.where((c) => _str(c['id']) == 'audio').toList();
    if (_videoControl.isNotEmpty) {
      _videoValue = _str(_videoControl.first['value']);
    }
    if (_audioControl.isNotEmpty) {
      _audioValue = _str(_audioControl.first['value']);
    }
    _subtitleChoices = _asList(_draft['subtitles']).map(_asMap).toList();
    _selectedSubs = _asList(_draft['subtitleLanguages'])
        .map(_str)
        .where((e) => e.isNotEmpty)
        .toSet();

    final start = _int(_draft['startTime']);
    final end = _int(_draft['endTime']);
    _startCtrl = TextEditingController(text: start > 0 ? '$start' : '');
    _endCtrl = TextEditingController(
      text: end > 0 ? '$end' : (_duration > 0 ? '$_duration' : ''),
    );
    _keysCtrl = TextEditingController(
      text: _asList(_edit['decryptionKeys']).map(_str).join('\n'),
    );
    _keyFileCtrl = TextEditingController(text: _str(_edit['decryptionKeyFile']));
    _muxCtrl = TextEditingController(
      text: _asList(_edit['muxImports']).map(_str).join('\n'),
    );
    _recordCtrl = TextEditingController(text: _str(_edit['recordLimit']));
    _headersCtrl = TextEditingController(text: _headerLines(_edit['headers']));
  }

  static String _headerLines(Object? value) {
    if (value is! Map) return '';
    final keys = value.keys.map((e) => e.toString()).toList()..sort();
    return keys.map((key) => '$key: ${value[key]}').join('\n');
  }

  bool get _hasHeaders => _edit['headers'] is Map && (_edit['headers'] as Map).isNotEmpty;

  Map<String, String>? _parseHeaders() {
    final result = <String, String>{};
    for (final line in _headersCtrl.text.split(RegExp(r'[\r\n]+'))) {
      final trimmed = line.trim();
      if (trimmed.isEmpty) continue;
      final idx = trimmed.indexOf(':');
      if (idx <= 0 || idx >= trimmed.length - 1) return null;
      result[trimmed.substring(0, idx).trim()] = trimmed.substring(idx + 1).trim();
    }
    return result;
  }

  @override
  void dispose() {
    _startCtrl.dispose();
    _endCtrl.dispose();
    _keysCtrl.dispose();
    _keyFileCtrl.dispose();
    _muxCtrl.dispose();
    _recordCtrl.dispose();
    _headersCtrl.dispose();
    super.dispose();
  }

  List<Map<String, dynamic>> _optionsOf(List<Map<String, dynamic>> control) =>
      _asList(control.isEmpty ? null : control.first['options']).map(_asMap).toList();

  bool get _videoOptional =>
      _videoControl.isNotEmpty &&
      _videoControl.first['isOptional'] == true &&
      _audioValue != 'none';

  bool get _audioOptional =>
      _audioControl.isNotEmpty &&
      _audioControl.first['isOptional'] == true &&
      _videoValue != 'none';

  static bool _isValidKeyLine(String line) {
    final trimmed = line.trim();
    if (trimmed.isEmpty) return false;
    final idx = trimmed.indexOf(':');
    if (idx < 0) return true;
    return idx > 0 && idx < trimmed.length - 1;
  }

  List<String> _cleanKeys() => _keysCtrl.text
      .split(RegExp(r'[\r\n]+'))
      .map((line) => line.trim())
      .where(_isValidKeyLine)
      .toList();

  void _fillKids() {
    final lines = _keysCtrl.text
        .split(RegExp(r'[\r\n]+'))
        .map((line) => line.trim())
        .where((line) => line.isNotEmpty)
        .toList();
    final existingKids = <String>{};
    for (final line in lines) {
      final idx = line.indexOf(':');
      if (idx > 0) {
        existingKids.add(line.substring(0, idx).trim().toUpperCase());
      }
    }
    for (final kid in _drmKids) {
      final normalized = kid.trim();
      if (normalized.isEmpty) continue;
      final bare = normalized.toLowerCase().startsWith('kid:')
          ? normalized.substring(4).trim()
          : normalized;
      if (existingKids.contains(bare.toUpperCase())) continue;
      lines.add('KID:$bare');
      existingKids.add(bare.toUpperCase());
    }
    setState(() {
      _keysCtrl.text = lines.join('\n');
      _error = null;
    });
  }

  String get _keyPlaceholder {
    if (_drmKids.isNotEmpty) {
      return '每行一个 KID:KEY 或 URL；可点击“补全 KID”';
    }
    return '每行一个 KID:KEY 或 URL';
  }

  void _apply() {
    final selectedVideo = _videoControl.isEmpty ? null : _videoValue;
    final selectedAudio = _audioControl.isEmpty ? null : _audioValue;
    if (selectedVideo == 'none' && selectedAudio == 'none') {
      setState(() => _error = '视频和音频不能同时选择“不下载”');
      return;
    }
    int start = 0;
    int end = 0;
    final startText = _startCtrl.text.trim();
    final endText = _endCtrl.text.trim();
    if (_duration > 0 && (startText.isNotEmpty || endText.isNotEmpty)) {
      final s = startText.isEmpty ? 0 : int.tryParse(startText);
      final e = endText.isEmpty ? _duration : int.tryParse(endText);
      if (s == null || e == null || s < 0 || e <= s || e > _duration) {
        setState(() => _error = '裁剪时间需为 0–$_duration 秒，且开始小于结束');
        return;
      }
      start = s;
      end = e;
      if (start == 0 && end == _duration) {
        start = 0;
        end = 0;
      }
    }
    final recordLimit = _recordCtrl.text.trim();
    if (_live && recordLimit.isNotEmpty) {
      if (!RegExp(r'^\d{1,2}:[0-5]\d:[0-5]\d$').hasMatch(recordLimit)) {
        setState(() => _error = '录制时长格式应为 HH:MM:SS');
        return;
      }
    }
    final subtitles = <String>[];
    for (final choice in _subtitleChoices) {
      final key = _str(choice['key']);
      if (key.isNotEmpty && _selectedSubs.contains(key)) subtitles.add(key);
    }
    for (final selected in _selectedSubs) {
      if (!subtitles.contains(selected)) subtitles.add(selected);
    }
    final options = <String, dynamic>{
      'startTime': start,
      'endTime': end,
      'subtitleLanguages': subtitles,
      'decryptionKeys': _cleanKeys(),
      'decryptionKeyFile': _keyFileCtrl.text.trim(),
      'muxImports': _muxCtrl.text
          .split(RegExp(r'[\r\n]+'))
          .map((line) => line.trim())
          .where((line) => line.isNotEmpty)
          .toList(),
    };
    if (selectedVideo != null) options['selectVideo'] = selectedVideo;
    if (selectedAudio != null) options['selectAudio'] = selectedAudio;
    if (_live) options['recordLimit'] = recordLimit;
    if (_hasHeaders) {
      final headers = _parseHeaders();
      if (headers == null) {
        setState(() => _error = '请求头格式应为“名称: 值”，每行一个');
        return;
      }
      options['headers'] = headers;
    }
    Navigator.of(context).pop(options);
  }

  Widget _sectionTitle(String title) => Padding(
    padding: const EdgeInsets.only(top: 14, bottom: 6),
    child: Text(title, style: const TextStyle(fontWeight: FontWeight.w600)),
  );

  Widget _trackChips({
    required String title,
    required List<Map<String, dynamic>> options,
    required String value,
    required bool optional,
    required ValueChanged<String> onChanged,
  }) {
    final effective = value.isEmpty ? 'none' : value;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        _sectionTitle(title),
        Wrap(
          spacing: 8,
          runSpacing: 6,
          children: [
            if (optional)
              ChoiceChip(
                label: const Text('不下载'),
                selected: effective == 'none',
                onSelected: (_) => setState(() {
                  onChanged('none');
                  _error = null;
                }),
              ),
            ...options.map((o) {
              final key = _str(o['key']);
              final label = _str(o['label']).isEmpty ? key : _str(o['label']);
              final selected = effective == key;
              return ChoiceChip(
                label: Text(label, overflow: TextOverflow.ellipsis),
                selected: selected,
                onSelected: (_) => setState(() {
                  onChanged(key);
                  _error = null;
                }),
              );
            }),
          ],
        ),
      ],
    );
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final controls = <Widget>[];
    if (_videoControl.isNotEmpty) {
      controls.add(_trackChips(
        title: '视频轨道',
        options: _optionsOf(_videoControl),
        value: _videoValue,
        optional: _videoOptional,
        onChanged: (v) => _videoValue = v,
      ));
    }
    if (_audioControl.isNotEmpty) {
      controls.add(_trackChips(
        title: '音频轨道',
        options: _optionsOf(_audioControl),
        value: _audioValue,
        optional: _audioOptional,
        onChanged: (v) => _audioValue = v,
      ));
    }
    if (_subtitleChoices.isNotEmpty) {
      controls.add(Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          _sectionTitle('字幕'),
          Wrap(
            spacing: 8,
            runSpacing: 6,
            children: _subtitleChoices.map((choice) {
              final key = _str(choice['key']);
              final label = _str(choice['label']).isEmpty ? key : _str(choice['label']);
              return FilterChip(
                label: Text(label, overflow: TextOverflow.ellipsis),
                selected: _selectedSubs.contains(key),
                onSelected: (on) => setState(() {
                  if (on) {
                    _selectedSubs.add(key);
                  } else {
                    _selectedSubs.remove(key);
                  }
                }),
              );
            }).toList(),
          ),
        ],
      ));
    }
    if (_duration > 0) {
      controls.add(Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          _sectionTitle('裁剪（秒，范围 0–$_duration）'),
          Row(
            children: [
              Expanded(
                child: TextField(
                  controller: _startCtrl,
                  keyboardType: TextInputType.number,
                  decoration: const InputDecoration(
                    labelText: '开始',
                    hintText: '0',
                    isDense: true,
                  ),
                ),
              ),
              const SizedBox(width: 12),
              Expanded(
                child: TextField(
                  controller: _endCtrl,
                  keyboardType: TextInputType.number,
                  decoration: const InputDecoration(
                    labelText: '结束',
                    hintText: '不裁剪留空',
                    isDense: true,
                  ),
                ),
              ),
            ],
          ),
        ],
      ));
    }
    if (_live) {
      controls.add(Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          _sectionTitle('录制时长限制（HH:MM:SS，留空不限制）'),
          TextField(
            controller: _recordCtrl,
            decoration: const InputDecoration(
              hintText: '00:30:00',
              isDense: true,
            ),
          ),
        ],
      ));
    }
    if (_drmSystems.isNotEmpty || _drmStatus.isNotEmpty) {
      final missingKey =
          _drmStatus == 'missing' ||
          (_drmSystems.isNotEmpty && _cleanKeys().isEmpty && _keyFileCtrl.text.trim().isEmpty);
      controls.add(Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          _sectionTitle('解密密钥（Widevine）'),
          if (_drmSystems.isNotEmpty)
            Text(
              '检测到 DRM：${_drmSystems.join(' / ')}',
              style: TextStyle(color: theme.colorScheme.error, fontSize: 12),
            ),
          if (missingKey)
            Text(
              '缺少解密密钥：请填写 KID:KEY 或密钥文件，否则下载可能失败。',
              style: TextStyle(color: theme.colorScheme.error, fontSize: 12),
            ),
          const SizedBox(height: 6),
          if (_drmKids.isNotEmpty)
            Align(
              alignment: Alignment.centerLeft,
              child: TextButton.icon(
                onPressed: _fillKids,
                icon: const Icon(Icons.key, size: 16),
                label: Text('补全缺失 KID（${_drmKids.length} 个）'),
              ),
            ),
          TextField(
            controller: _keysCtrl,
            maxLines: 3,
            minLines: 2,
            decoration: InputDecoration(
              hintText: _keyPlaceholder,
              border: const OutlineInputBorder(),
            ),
          ),
          const SizedBox(height: 8),
          TextField(
            controller: _keyFileCtrl,
            decoration: const InputDecoration(
              labelText: '密钥文件（可选）',
              isDense: true,
              border: OutlineInputBorder(),
            ),
          ),
        ],
      ));
    }
    if (_hasHeaders) {
      controls.add(Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          _sectionTitle('请求头（每行一个，如 Referer: https://example.com）'),
          TextField(
            controller: _headersCtrl,
            maxLines: 3,
            minLines: 2,
            decoration: const InputDecoration(
              hintText: 'Referer: https://example.com',
              border: OutlineInputBorder(),
            ),
          ),
        ],
      ));
    }
    controls.add(Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        _sectionTitle('混流导入（每行一个，如 path="a.m4a":lang=eng）'),
        TextField(
          controller: _muxCtrl,
          maxLines: 2,
          minLines: 1,
          decoration: const InputDecoration(
            hintText: 'path="track.m4a":lang=eng',
            border: OutlineInputBorder(),
          ),
        ),
      ],
    ));

    return AlertDialog(
      title: Row(
        children: [
          Expanded(
            child: Text(
              _live ? 'M3U8 直播选项' : 'M3U8 选项 · ${widget.inspect['name'] ?? ''}',
              overflow: TextOverflow.ellipsis,
            ),
          ),
          if (_live)
            Chip(
              label: const Text('直播'),
              visualDensity: VisualDensity.compact,
              backgroundColor: theme.colorScheme.errorContainer,
            ),
        ],
      ),
      content: SizedBox(
        width: 520,
        child: ConstrainedBox(
          constraints: BoxConstraints(
            maxHeight: MediaQuery.of(context).size.height * 0.62,
          ),
          child: SingleChildScrollView(
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                if (_summary.isNotEmpty)
                  Text(_summary, style: TextStyle(color: theme.hintColor, fontSize: 12)),
                ...controls,
                if (_error != null)
                  Padding(
                    padding: const EdgeInsets.only(top: 12),
                    child: Text(
                      _error!,
                      style: TextStyle(color: theme.colorScheme.error, fontSize: 12),
                    ),
                  ),
              ],
            ),
          ),
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(context).pop(),
          child: const Text('取消'),
        ),
        FilledButton(onPressed: _apply, child: const Text('应用选项')),
      ],
    );
  }
}

/// 在新建任务对话框中解析 M3U8 草稿选项；返回 null 表示取消或未匹配。
Future<Map<String, dynamic>?> showM3u8OptionsDialog(
  BuildContext context,
  Map<String, dynamic> inspect,
) async {
  return showDialog<Map<String, dynamic>>(
    context: context,
    builder: (_) => M3u8OptionsDialog(inspect: inspect),
  );
}