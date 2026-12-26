import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:qwdownloadmanager/xdm_options.dart';

Future<Map<String, dynamic>?> _openAndPick(
  WidgetTester tester,
  Map<String, dynamic> inspection,
  List<Finder> taps, {
  Finder? expectWhileOpen,
}) async {
  Map<String, dynamic>? result;
  await tester.pumpWidget(MaterialApp(
    home: Builder(
      builder: (context) => Scaffold(
        body: Center(
          child: ElevatedButton(
            onPressed: () async {
              result = await showXdmOptionsDialog(context, inspection);
            },
            child: const Text('open'),
          ),
        ),
      ),
    ),
  ));
  await tester.tap(find.text('open'));
  await tester.pumpAndSettle();
  for (final finder in taps) {
    await tester.ensureVisible(finder);
    await tester.tap(finder);
    await tester.pumpAndSettle();
  }
  if (expectWhileOpen != null) {
    expect(expectWhileOpen, findsOneWidget);
  }
  await tester.tap(find.text('确定'));
  await tester.pumpAndSettle();
  return result;
}

void main() {
  testWidgets('HLS dialog groups alternate audio tracks and returns selection',
      (tester) async {
    tester.view.physicalSize = const Size(900, 900);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final inspection = {
      'inspection': {
        'kind': 'hls',
        'hls_variants': [
          {
            'url': 'https://cdn.example/720.m3u8',
            'label': '720p',
            'bandwidth': 3000000,
            'audio_label': '',
            'audio_url': '',
            'audio_only': false,
            'independent': false,
          },
          {
            'url': 'https://cdn.example/720.m3u8',
            'label': '720p',
            'bandwidth': 3000000,
            'audio_label': 'Japanese',
            'audio_url': 'https://cdn.example/720-jp.m3u8',
            'audio_only': false,
            'independent': false,
          },
          {
            'url': 'https://cdn.example/1080.m3u8',
            'label': '1080p',
            'bandwidth': 6000000,
            'audio_label': '',
            'audio_url': 'https://cdn.example/1080-audio.m3u8',
            'audio_only': false,
            'independent': true,
          },
        ],
      },
    };
    final result = await _openAndPick(tester, inspection, [
      find.text('音轨：Japanese'),
    ]);
    expect(result, isNotNull);
    expect(result!['summary'], '720p · 音轨：Japanese');
    expect(result['options'], {
      'hlsUrl': 'https://cdn.example/720.m3u8',
      'audioOnly': false,
      'independent': false,
      'audioUrl': 'https://cdn.example/720-jp.m3u8',
    });
  });

  testWidgets('HLS dialog folds same-video variants under one group header',
      (tester) async {
    tester.view.physicalSize = const Size(900, 900);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final inspection = {
      'inspection': {
        'kind': 'hls',
        'hls_variants': [
          {
            'url': 'https://cdn.example/720.m3u8',
            'label': '720p',
            'audio_label': '',
            'audio_url': '',
          },
          {
            'url': 'https://cdn.example/720.m3u8',
            'label': '720p',
            'audio_label': 'English',
            'audio_url': 'https://cdn.example/720-en.m3u8',
          },
        ],
      },
    };
    await tester.pumpWidget(const MaterialApp(home: Scaffold()));
    final result = await _openAndPick(
      tester,
      inspection,
      [],
      expectWhileOpen: find.text('720p · 2 条音轨'),
    );
    expect(result!['summary'], '720p');
    expect(result['options'], {
      'hlsUrl': 'https://cdn.example/720.m3u8',
      'audioOnly': false,
      'independent': false,
    });
  });

  testWidgets('HLS dialog requires group header to be visible',
      (tester) async {
    tester.view.physicalSize = const Size(900, 900);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final inspection = {
      'inspection': {
        'kind': 'hls',
        'hls_variants': [
          {
            'url': 'https://cdn.example/720.m3u8',
            'label': '720p',
            'audio_label': 'English',
            'audio_url': 'https://cdn.example/720-en.m3u8',
          },
        ],
      },
    };
    await tester.pumpWidget(const MaterialApp(home: Scaffold()));
    final result = await _openAndPick(
      tester,
      inspection,
      [],
      expectWhileOpen: find.text('720p'),
    );
    expect(result!['summary'], '720p · 音轨：English');
    expect(result['options'], {
      'hlsUrl': 'https://cdn.example/720.m3u8',
      'audioOnly': false,
      'independent': false,
      'audioUrl': 'https://cdn.example/720-en.m3u8',
    });
  });

  testWidgets('DASH dialog selects video/audio tracks and reports subtitle count',
      (tester) async {
    tester.view.physicalSize = const Size(900, 900);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final inspection = {
      'inspection': {
        'kind': 'dash',
        'dash_video': [
          {
            'label': '480x270',
            'height': 270,
            'bandwidth': 800000,
            'mime_type': 'video/mp4',
          },
          {
            'label': '1920x1080',
            'height': 1080,
            'bandwidth': 5000000,
            'mime_type': 'video/mp4',
          },
        ],
        'dash_audio': [
          {'label': '64k', 'bandwidth': 64000, 'mime_type': 'audio/mp4'},
          {'label': 'English 192k', 'bandwidth': 192000, 'mime_type': 'audio/mp4'},
        ],
        'dash_subtitles': 2,
      },
    };
    final result = await _openAndPick(
      tester,
      inspection,
      [
        find.text('1920x1080'),
        find.text('English 192k'),
      ],
      expectWhileOpen: find.text('附带字幕轨道：2 组（自动保存首个可用组）'),
    );
    expect(result, isNotNull);
    expect(result!['summary'], '1920x1080 + English 192k');
    expect(result['options'], {
      'dashVideoHeight': 1080,
      'dashVideoBandwidth': 5000000,
      'dashAudioBandwidth': 192000,
    });
  });
}
