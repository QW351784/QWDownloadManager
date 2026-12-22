import 'package:flutter/material.dart';

Map<String, dynamic> _map(dynamic value) =>
    value is Map ? value.cast<String, dynamic>() : <String, dynamic>{};
List<Map<String, dynamic>> _maps(dynamic value) =>
    (value is List ? value : const []).map(_map).toList();
String _text(dynamic v) => v == null ? '' : '$v';
int _int(dynamic v) => v is num ? v.toInt() : int.tryParse(_text(v)) ?? 0;
bool _bool(dynamic v) => v == true;

String _bandwidthLabel(int bps) {
  if (bps >= 1000000) return '${(bps / 1000000).toStringAsFixed(1)} Mbps';
  if (bps >= 1000) return '${bps ~/ 1000} kbps';
  return '$bps bps';
}

/// 同一视频 URL 的 HLS 变体是替代音轨展开出的副本，画质弹窗按 URL 折叠成一组。
List<List<int>> groupHlsVariantIndices(List<Map<String, dynamic>> variants) {
  final grouped = <String, List<int>>{};
  for (var index = 0; index < variants.length; index++) {
    final url = _text(variants[index]['url']);
    grouped
        .putIfAbsent(url.isEmpty ? '\u0000$index' : url, () => <int>[])
        .add(index);
  }
  return grouped.values.toList();
}

String hlsAudioChoiceLabel(Map<String, dynamic> item) {
  final audioLabel = _text(item['audio_label']);
  if (audioLabel.isNotEmpty) return '音轨：$audioLabel';
  if (_text(item['audio_url']).isNotEmpty) return '默认音轨（独立音频）';
  if (_bool(item['audio_only'])) return '仅音频';
  return '默认音轨（内嵌）';
}

/// XDM HLS/DASH 画质选择弹窗（新建任务前由 [NewTaskDialog] 打开）。
class XdmOptionsDialog extends StatefulWidget {
  final Map<String, dynamic> inspection;
  const XdmOptionsDialog({super.key, required this.inspection});

  @override
  State<XdmOptionsDialog> createState() => _XdmOptionsDialogState();
}

class _XdmOptionsDialogState extends State<XdmOptionsDialog> {
  late final String _kind;
  late final List<Map<String, dynamic>> _hls;
  late final List<Map<String, dynamic>> _videos;
  late final List<Map<String, dynamic>> _audios;
  late final int _subtitleCount;
  late final List<List<int>> _hlsGroups;
  int _hlsIndex = 0;
  int _videoIndex = 0;
  int _audioIndex = 0;

  @override
  void initState() {
    super.initState();
    final data = _map(widget.inspection['inspection']);
    _kind = _text(data['kind']);
    _hls = _maps(data['hls_variants']);
    _hlsGroups = groupHlsVariantIndices(_hls);
    _videos = _maps(data['dash_video']);
    _audios = _maps(data['dash_audio']);
    _subtitleCount = _int(data['dash_subtitles']);
  }

  Widget _optionTile({
    required bool selected,
    required String title,
    String? subtitle,
    required VoidCallback onTap,
  }) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    const accent = Color(0xFF4B96FF);
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 3),
      child: InkWell(
        borderRadius: BorderRadius.circular(10),
        onTap: onTap,
        child: Container(
          width: double.infinity,
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 9),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(10),
            color: selected
                ? accent.withOpacity(dark ? 0.18 : 0.08)
                : Colors.transparent,
            border: Border.all(
              color: selected
                  ? accent.withOpacity(0.55)
                  : (dark ? Colors.white12 : Colors.black12),
            ),
          ),
          child: Row(children: [
            Icon(
              selected
                  ? Icons.radio_button_checked_rounded
                  : Icons.radio_button_off_rounded,
              size: 16,
              color:
                  selected ? accent : (dark ? Colors.white38 : Colors.black38),
            ),
            const SizedBox(width: 8),
            Expanded(
              child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(title,
                        style: const TextStyle(
                            fontSize: 12.5, fontWeight: FontWeight.w500)),
                    if (subtitle != null && subtitle.isNotEmpty)
                      Padding(
                        padding: const EdgeInsets.only(top: 2),
                        child: Text(
                          subtitle,
                          maxLines: 2,
                          overflow: TextOverflow.ellipsis,
                          style: TextStyle(
                            fontSize: 10,
                            color: dark ? Colors.white54 : Colors.black54,
                          ),
                        ),
                      ),
                  ]),
            ),
          ]),
        ),
      ),
    );
  }

  String _hlsSummary() {
    if (_hls.isEmpty) return '自动（最高画质）';
    final item = _hls[_hlsIndex.clamp(0, _hls.length - 1)];
    final parts = <String>[_text(item['label'])];
    final audioLabel = _text(item['audio_label']);
    if (audioLabel.isNotEmpty) {
      parts.add('音轨：$audioLabel');
    } else if (_text(item['audio_url']).isNotEmpty) {
      parts.add('独立音轨');
    }
    return parts.join(' · ');
  }

  String _dashSummary() {
    final parts = <String>[];
    if (_videos.isNotEmpty) {
      parts.add(
          _text(_videos[_videoIndex.clamp(0, _videos.length - 1)]['label']));
    }
    if (_audios.isNotEmpty) {
      parts.add(
          _text(_audios[_audioIndex.clamp(0, _audios.length - 1)]['label']));
    }
    return parts.isEmpty ? '自动（最高画质）' : parts.join(' + ');
  }

  Map<String, dynamic> _result() {
    if (_kind == 'hls') {
      if (_hls.isEmpty) {
        return {'options': <String, dynamic>{}, 'summary': '自动（最高画质）'};
      }
      final item = _hls[_hlsIndex.clamp(0, _hls.length - 1)];
      final options = <String, dynamic>{
        'hlsUrl': _text(item['url']),
        'audioOnly': _bool(item['audio_only']),
        'independent': _bool(item['independent']),
      };
      final audioUrl = _text(item['audio_url']);
      if (audioUrl.isNotEmpty) options['audioUrl'] = audioUrl;
      return {'options': options, 'summary': _hlsSummary()};
    }
    final options = <String, dynamic>{};
    if (_videos.isNotEmpty) {
      final video = _videos[_videoIndex.clamp(0, _videos.length - 1)];
      options['dashVideoHeight'] = _int(video['height']);
      options['dashVideoBandwidth'] = _int(video['bandwidth']);
    }
    if (_audios.isNotEmpty) {
      final audio = _audios[_audioIndex.clamp(0, _audios.length - 1)];
      options['dashAudioBandwidth'] = _int(audio['bandwidth']);
    }
    return {'options': options, 'summary': _dashSummary()};
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final hint = dark ? Colors.white54 : Colors.black54;
    final isHls = _kind == 'hls';
    return AlertDialog(
      title: Row(children: [
        const Icon(Icons.high_quality_rounded,
            size: 18, color: Color(0xFF4B96FF)),
        const SizedBox(width: 8),
        Text(isHls ? 'XDM 画质选择（HLS）' : 'XDM 画质选择（DASH）',
            style: const TextStyle(fontSize: 15, fontWeight: FontWeight.w600)),
      ]),
      content: SizedBox(
        width: 420,
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                isHls
                    ? '选择播放列表变体；默认最高分辨率/码率，并自动带默认音轨。'
                    : '分别选择视频与音频轨道；默认最高画质视频 + 最高码率音频。',
                style: TextStyle(fontSize: 11, color: hint),
              ),
              const SizedBox(height: 10),
              if (isHls) ...[
                if (_hls.isEmpty)
                  Text('未发现可选变体（媒体清单将直接下载）',
                      style: TextStyle(fontSize: 12, color: hint))
                else
                  ..._hlsGroups.expand((group) {
                    final first = _hls[group.first];
                    final sharedTags = <String>[];
                    if (_bool(first['audio_only'])) sharedTags.add('仅音频');
                    if (_bool(first['independent'])) sharedTags.add('独立分段');
                    if (group.length > 1) {
                      sharedTags.add('${group.length} 条音轨');
                    }
                    final header = group.length > 1
                        ? Padding(
                            padding: const EdgeInsets.only(top: 6, bottom: 2),
                            child: Text(
                              '${_text(first['label'])}${sharedTags.isEmpty ? '' : ' · ${sharedTags.join(' · ')}'}',
                              style: TextStyle(
                                fontSize: 11,
                                fontWeight: FontWeight.w600,
                                color: hint,
                              ),
                            ),
                          )
                        : null;
                    final tiles = group.map((index) {
                      final item = _hls[index];
                      final tags = <String>[];
                      if (group.length == 1) {
                        if (_bool(item['audio_only'])) tags.add('仅音频');
                        final audioLabel = _text(item['audio_label']);
                        if (audioLabel.isNotEmpty) {
                          tags.add('音轨：$audioLabel');
                        } else if (_text(item['audio_url']).isNotEmpty) {
                          tags.add('含独立音轨');
                        }
                        if (_bool(item['independent'])) tags.add('独立分段');
                      } else if (_text(item['audio_url']).isEmpty) {
                        tags.add('无独立音频地址');
                      }
                      return _optionTile(
                        selected: _hlsIndex == index,
                        title: group.length > 1
                            ? hlsAudioChoiceLabel(item)
                            : _text(item['label']),
                        subtitle: tags.join(' · '),
                        onTap: () => setState(() => _hlsIndex = index),
                      );
                    }).toList();
                    return <Widget>[if (header != null) header, ...tiles];
                  }),
              ] else ...[
                Text('视频轨道（${_videos.length}）',
                    style: TextStyle(
                        fontSize: 11,
                        fontWeight: FontWeight.w600,
                        color: hint)),
                const SizedBox(height: 4),
                if (_videos.isEmpty)
                  Text('无独立视频轨（仅音频）',
                      style: TextStyle(fontSize: 12, color: hint))
                else
                  ...List.generate(_videos.length, (index) {
                    final item = _videos[index];
                    return _optionTile(
                      selected: _videoIndex == index,
                      title: _text(item['label']),
                      subtitle:
                          '${_text(item['mime_type'])} · ${_bandwidthLabel(_int(item['bandwidth']))}',
                      onTap: () => setState(() => _videoIndex = index),
                    );
                  }),
                const SizedBox(height: 12),
                Text('音频轨道（${_audios.length}）',
                    style: TextStyle(
                        fontSize: 11,
                        fontWeight: FontWeight.w600,
                        color: hint)),
                const SizedBox(height: 4),
                if (_audios.isEmpty)
                  Text('无独立音频轨', style: TextStyle(fontSize: 12, color: hint))
                else
                  ...List.generate(_audios.length, (index) {
                    final item = _audios[index];
                    return _optionTile(
                      selected: _audioIndex == index,
                      title: _text(item['label']),
                      subtitle: _text(item['mime_type']),
                      onTap: () => setState(() => _audioIndex = index),
                    );
                  }),
                if (_subtitleCount > 0) ...[
                  const SizedBox(height: 10),
                  Text('附带字幕轨道：$_subtitleCount 组（自动保存首个可用组）',
                      style: TextStyle(fontSize: 10.5, color: hint)),
                ],
              ],
            ],
          ),
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context),
          child: const Text('取消', style: TextStyle(fontSize: 12)),
        ),
        FilledButton(
          onPressed: () => Navigator.pop(context, _result()),
          child: const Text('确定', style: TextStyle(fontSize: 12)),
        ),
      ],
    );
  }
}

Future<Map<String, dynamic>?> showXdmOptionsDialog(
  BuildContext context,
  Map<String, dynamic> inspection,
) async {
  return showDialog<Map<String, dynamic>>(
    context: context,
    builder: (_) => XdmOptionsDialog(inspection: inspection),
  );
}
