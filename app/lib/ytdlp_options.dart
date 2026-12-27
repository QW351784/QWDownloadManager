import 'package:flutter/material.dart';

Map<String, dynamic> _map(dynamic value) =>
    value is Map ? value.cast<String, dynamic>() : <String, dynamic>{};
List<Map<String, dynamic>> _maps(dynamic value) =>
    (value is List ? value : const []).map(_map).toList();
String _text(dynamic value) => value == null ? '' : '$value';
int _int(dynamic value) =>
    value is num ? value.toInt() : int.tryParse(_text(value)) ?? 0;

const List<int> kYtDlpQualityValues = [0, 2160, 1440, 1080, 720, 480, 360];
const List<String> kYtDlpQualityLabels = [
  '最高',
  '4K',
  '2K',
  '1080P',
  '720P',
  '480P',
  '360P',
];
const List<String> kYtDlpCodecValues = ['auto', 'h264', 'vp9', 'av1'];
const List<String> kYtDlpCodecLabels = ['自动', 'H.264（兼容优先）', 'VP9', 'AV1'];
const List<int> kYtDlpAudioQualityValues = [0, 256, 160, 128, 64];
const List<String> kYtDlpAudioQualityLabels = [
  '最高',
  '256K',
  '160K',
  '128K',
  '64K',
];

/// 对应上游 `parseTimeInput`：支持 `mm:ss`、`hh:mm:ss` 与纯秒数。
int parseYtDlpTimeText(String text) {
  final trimmed = text.trim();
  if (trimmed.isEmpty) return 0;
  final parts = trimmed.split(':');
  try {
    if (parts.length == 2) {
      return int.parse(parts[0]) * 60 + int.parse(parts[1]);
    }
    if (parts.length == 3) {
      return int.parse(parts[0]) * 3600 +
          int.parse(parts[1]) * 60 +
          int.parse(parts[2]);
    }
    return int.parse(trimmed);
  } catch (_) {
    return 0;
  }
}

String formatYtDlpTimeText(int seconds) {
  if (seconds <= 0) return '';
  final m = seconds ~/ 60;
  final s = seconds % 60;
  return '$m:${s.toString().padLeft(2, '0')}';
}

String formatYtDlpDuration(int seconds) {
  if (seconds <= 0) return '';
  final h = seconds ~/ 3600;
  final m = (seconds % 3600) ~/ 60;
  final s = seconds % 60;
  if (h > 0) {
    return '$h:${m.toString().padLeft(2, '0')}:${s.toString().padLeft(2, '0')}';
  }
  return '$m:${s.toString().padLeft(2, '0')}';
}

/// Ghost Downloader 3 YouTube 草稿/任务选项弹窗：格式/音轨/字幕/封面/裁剪。
class YtDlpOptionsDialog extends StatefulWidget {
  final Map<String, dynamic> inspection;
  const YtDlpOptionsDialog({super.key, required this.inspection});

  @override
  State<YtDlpOptionsDialog> createState() => _YtDlpOptionsDialogState();
}

class _YtDlpOptionsDialogState extends State<YtDlpOptionsDialog> {
  late final Map<String, dynamic> _info;
  late final List<Map<String, dynamic>> _videoTiers;
  late final List<Map<String, dynamic>> _audioTiers;
  late final List<Map<String, dynamic>> _subtitleChoices;
  late final List<Map<String, dynamic>> _audioLanguages;
  late final TextEditingController _audioLangCtrl;
  late final TextEditingController _startCtrl;
  late final TextEditingController _endCtrl;

  bool _videoEnabled = true;
  bool _audioEnabled = true;
  bool _coverEnabled = false;
  bool _includeAutoSubs = false;
  int _videoIndex = -1;
  int _audioIndex = -1;
  int _quality = 0;
  String _codec = 'auto';
  int _audioQuality = 0;
  late String _coverUrl;
  final Set<String> _subtitles = <String>{};
  final Set<String> _selectedAudioLanguages = <String>{};

  @override
  void initState() {
    super.initState();
    _info = _map(widget.inspection['inspection']);
    _videoTiers = _maps(_info['video_tiers']);
    _audioTiers = _maps(_info['audio_tiers']);
    _subtitleChoices = _maps(_info['subtitle_choices']);
    _audioLanguages = _maps(_info['audio_language_choices']);
    _coverUrl = _text(_info['thumbnail']);
    _coverEnabled = _coverUrl.isNotEmpty;
    final defaultQuality = _int(_info['default_quality']);
    _quality =
        kYtDlpQualityValues.contains(defaultQuality) ? defaultQuality : 0;
    final defaultCodec = _text(_info['video_codec']);
    _codec =
        kYtDlpCodecValues.contains(defaultCodec) ? defaultCodec : 'auto';
    final defaultAudio = _int(_info['default_audio_quality']);
    _audioQuality =
        kYtDlpAudioQualityValues.contains(defaultAudio) ? defaultAudio : 0;
    _audioLangCtrl = TextEditingController();
    _startCtrl = TextEditingController();
    _endCtrl = TextEditingController();
  }

  @override
  void dispose() {
    _audioLangCtrl.dispose();
    _startCtrl.dispose();
    _endCtrl.dispose();
    super.dispose();
  }

  Map<String, dynamic> _buildOptions() {
    final videoId = _videoIndex >= 0 && _videoIndex < _videoTiers.length
        ? _text(_videoTiers[_videoIndex]['value'])
        : '';
    final audioId = _audioIndex >= 0 && _audioIndex < _audioTiers.length
        ? _text(_audioTiers[_audioIndex]['value'])
        : '';
    final typedLanguages = _audioLangCtrl.text
        .split(',')
        .map((item) => item.trim())
        .where((item) => item.isNotEmpty);
    final audioLanguages = <String>{
      ..._selectedAudioLanguages,
      ...typedLanguages,
    }.join(',');
    final subtitles = _subtitles.toList()..sort();
    return {
      'maxVideoHeight': _quality,
      'videoCodec': _codec,
      'videoFormatId': _videoEnabled ? videoId : '',
      'maxAudioBitrate': _audioQuality,
      'audioFormatId': _audioEnabled ? audioId : '',
      'isVideoEnabled': _videoEnabled,
      'isAudioEnabled': _audioEnabled,
      'audioLanguages': _audioEnabled ? audioLanguages : '',
      'subtitleLanguages': subtitles.join(','),
      'shouldIncludeAutoSubs': _includeAutoSubs,
      'coverUrl': _coverUrl,
      'isCoverEnabled': _coverEnabled && _coverUrl.isNotEmpty,
      'startTime': parseYtDlpTimeText(_startCtrl.text),
      'endTime': parseYtDlpTimeText(_endCtrl.text),
    };
  }

  String _summary() {
    final parts = <String>[];
    if (_videoEnabled) {
      final label = _videoIndex >= 0 && _videoIndex < _videoTiers.length
          ? _text(_videoTiers[_videoIndex]['label'])
          : '视频自动（${kYtDlpQualityLabels[kYtDlpQualityValues.indexOf(_quality)]}）';
      parts.add(label);
    }
    if (_audioEnabled) {
      final label = _audioIndex >= 0 && _audioIndex < _audioTiers.length
          ? _text(_audioTiers[_audioIndex]['label'])
          : '音频自动';
      parts.add(label);
    }
    if (_coverEnabled && _coverUrl.isNotEmpty) parts.add('封面');
    if (_subtitles.isNotEmpty) parts.add('字幕 ${_subtitles.length} 种');
    return parts.join(' · ');
  }

  Widget _sectionTitle(String text) => Padding(
        padding: const EdgeInsets.only(top: 12, bottom: 4),
        child: Text(text,
            style: const TextStyle(fontSize: 12, fontWeight: FontWeight.w700)),
      );

  Widget _dropdown({
    required String label,
    required int value,
    required List<DropdownMenuItem<int>> items,
    required ValueChanged<int> onChanged,
  }) {
    return Padding(
      padding: const EdgeInsets.only(top: 6),
      child: Row(children: [
        SizedBox(
            width: 110,
            child: Text(label, style: const TextStyle(fontSize: 11.5))),
        Expanded(
          child: DropdownButton<int>(
            value: value,
            isExpanded: true,
            isDense: true,
            items: items,
            onChanged: (v) {
              if (v != null) setState(() => onChanged(v));
            },
          ),
        ),
      ]),
    );
  }

  Widget _chip(String text, bool selected, VoidCallback onTap) {
    const accent = Color(0xFF4B96FF);
    return InkWell(
      borderRadius: BorderRadius.circular(8),
      onTap: onTap,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 5),
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(8),
          color: selected ? accent.withOpacity(0.16) : Colors.transparent,
          border: Border.all(
              color: selected ? accent.withOpacity(0.6) : Colors.black12),
        ),
        child: Text(text, style: const TextStyle(fontSize: 11)),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final title = _text(_info['title']);
    final uploader = _text(_info['uploader']);
    final duration = _int(_info['duration']);
    final automaticSubs = _subtitleChoices
        .where((item) => item['automatic'] == true)
        .map((item) => _text(item['value']))
        .toSet();
    final dark = Theme.of(context).brightness == Brightness.dark;

    return AlertDialog(
      title: Row(children: [
        const Icon(Icons.smart_display_rounded, size: 18, color: Color(0xFF4B96FF)),
        const SizedBox(width: 8),
        const Expanded(
          child: Text('YouTube 下载选项', style: TextStyle(fontSize: 15)),
        ),
      ]),
      content: SizedBox(
        width: 560,
        child: SingleChildScrollView(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            mainAxisSize: MainAxisSize.min,
            children: [
              if (title.isNotEmpty)
                Text(title,
                    style: const TextStyle(
                        fontSize: 12.5, fontWeight: FontWeight.w600)),
              if (uploader.isNotEmpty || duration > 0)
                Padding(
                  padding: const EdgeInsets.only(top: 2),
                  child: Text(
                    [
                      if (uploader.isNotEmpty) uploader,
                      if (duration > 0) formatYtDlpDuration(duration),
                    ].join(' · '),
                    style: TextStyle(
                        fontSize: 10.5,
                        color: dark ? Colors.white54 : Colors.black54),
                  ),
                ),
              _sectionTitle('轨道选择'),
              Wrap(spacing: 10, runSpacing: 4, children: [
                FilterChip(
                  label: const Text('视频', style: TextStyle(fontSize: 11)),
                  selected: _videoEnabled,
                  onSelected: (v) => setState(() => _videoEnabled = v),
                ),
                FilterChip(
                  label: const Text('音频', style: TextStyle(fontSize: 11)),
                  selected: _audioEnabled,
                  onSelected: (v) => setState(() => _audioEnabled = v),
                ),
                FilterChip(
                  label: const Text('封面', style: TextStyle(fontSize: 11)),
                  selected: _coverEnabled && _coverUrl.isNotEmpty,
                  onSelected: _coverUrl.isEmpty
                      ? null
                      : (v) => setState(() => _coverEnabled = v),
                ),
              ]),
              if (_videoEnabled) ...[
                _sectionTitle('视频格式'),
                _dropdown(
                  label: '指定格式',
                  value: _videoIndex,
                  items: [
                    const DropdownMenuItem(
                        value: -1, child: Text('自动（按下列偏好选择）')),
                    for (var i = 0; i < _videoTiers.length; i++)
                      DropdownMenuItem(
                        value: i,
                        child: Text(
                          _text(_videoTiers[i]['label']),
                          overflow: TextOverflow.ellipsis,
                        ),
                      ),
                  ],
                  onChanged: (v) => _videoIndex = v,
                ),
                _dropdown(
                  label: '画质上限',
                  value: _quality,
                  items: [
                    for (var i = 0; i < kYtDlpQualityValues.length; i++)
                      DropdownMenuItem(
                        value: kYtDlpQualityValues[i],
                        child: Text(kYtDlpQualityLabels[i]),
                      ),
                  ],
                  onChanged: (v) => _quality = v,
                ),
                _dropdown(
                  label: '首选编码',
                  value: kYtDlpCodecValues.indexOf(_codec).clamp(0, 3),
                  items: [
                    for (var i = 0; i < kYtDlpCodecValues.length; i++)
                      DropdownMenuItem(
                        value: i,
                        child: Text(kYtDlpCodecLabels[i]),
                      ),
                  ],
                  onChanged: (v) => _codec = kYtDlpCodecValues[v],
                ),
              ],
              if (_audioEnabled) ...[
                _sectionTitle('音频'),
                _dropdown(
                  label: '音频格式',
                  value: _audioIndex,
                  items: [
                    const DropdownMenuItem(
                        value: -1, child: Text('自动（按下列偏好选择）')),
                    for (var i = 0; i < _audioTiers.length; i++)
                      DropdownMenuItem(
                        value: i,
                        child: Text(
                          _text(_audioTiers[i]['label']),
                          overflow: TextOverflow.ellipsis,
                        ),
                      ),
                  ],
                  onChanged: (v) => _audioIndex = v,
                ),
                _dropdown(
                  label: '音质上限',
                  value: _audioQuality,
                  items: [
                    for (var i = 0; i < kYtDlpAudioQualityValues.length; i++)
                      DropdownMenuItem(
                        value: kYtDlpAudioQualityValues[i],
                        child: Text(kYtDlpAudioQualityLabels[i]),
                      ),
                  ],
                  onChanged: (v) => _audioQuality = v,
                ),
                const SizedBox(height: 6),
                TextField(
                  controller: _audioLangCtrl,
                  style: const TextStyle(fontSize: 11.5),
                  decoration: const InputDecoration(
                    labelText: '附加音轨语言（逗号分隔，如 en,ja）',
                    isDense: true,
                  ),
                ),
                if (_audioLanguages.isNotEmpty)
                  Padding(
                    padding: const EdgeInsets.only(top: 6),
                    child: Wrap(spacing: 6, runSpacing: 6, children: [
                      for (final item in _audioLanguages)
                        _chip(
                          _text(item['label']),
                          _selectedAudioLanguages.contains(_text(item['value'])),
                          () {
                            final value = _text(item['value']);
                            setState(() {
                              if (!_selectedAudioLanguages.add(value)) {
                                _selectedAudioLanguages.remove(value);
                              }
                            });
                          },
                        ),
                    ]),
                  ),
              ],
              _sectionTitle('字幕'),
              if (_subtitleChoices.isEmpty)
                Text('该视频没有可用字幕',
                    style: TextStyle(
                        fontSize: 10.5,
                        color: dark ? Colors.white54 : Colors.black54))
              else ...[
                Wrap(spacing: 6, runSpacing: 6, children: [
                  for (final item in _subtitleChoices)
                    _chip(
                      _text(item['label']),
                      _subtitles.contains(_text(item['value'])),
                      () {
                        final value = _text(item['value']);
                        setState(() {
                          if (!_subtitles.add(value)) {
                            _subtitles.remove(value);
                          }
                          if (_subtitles.any(automaticSubs.contains)) {
                            _includeAutoSubs = true;
                          }
                        });
                      },
                    ),
                ]),
                CheckboxListTile(
                  dense: true,
                  contentPadding: EdgeInsets.zero,
                  controlAffinity: ListTileControlAffinity.leading,
                  value: _includeAutoSubs,
                  title: const Text('包含自动生成字幕',
                      style: TextStyle(fontSize: 11.5)),
                  onChanged: (v) =>
                      setState(() => _includeAutoSubs = v ?? false),
                ),
              ],
              _sectionTitle('裁剪区间（可留空）'),
              Row(children: [
                Expanded(
                  child: TextField(
                    controller: _startCtrl,
                    style: const TextStyle(fontSize: 11.5),
                    decoration: const InputDecoration(
                      labelText: '开始（mm:ss）',
                      isDense: true,
                    ),
                  ),
                ),
                const SizedBox(width: 8),
                Expanded(
                  child: TextField(
                    controller: _endCtrl,
                    style: const TextStyle(fontSize: 11.5),
                    decoration: const InputDecoration(
                      labelText: '结束（mm:ss）',
                      isDense: true,
                    ),
                  ),
                ),
              ]),
            ],
          ),
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context),
          child: const Text('取消'),
        ),
        FilledButton(
          onPressed: () {
            Navigator.pop(context, {
              'options': _buildOptions(),
              'summary': _summary(),
            });
          },
          child: const Text('应用选项'),
        ),
      ],
    );
  }
}

Future<Map<String, dynamic>?> showYtDlpOptionsDialog(
  BuildContext context,
  Map<String, dynamic> inspection,
) {
  return showDialog<Map<String, dynamic>>(
    context: context,
    builder: (ctx) => YtDlpOptionsDialog(inspection: inspection),
  );
}