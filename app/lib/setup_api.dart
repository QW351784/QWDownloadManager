import 'dart:convert';
import 'dart:ffi';
import 'dart:io';

import 'package:ffi/ffi.dart';

typedef _Str0C = Pointer<Utf8> Function();
typedef _Str0D = Pointer<Utf8> Function();
typedef _Str1C = Pointer<Utf8> Function(Pointer<Utf8>);
typedef _Str1D = Pointer<Utf8> Function(Pointer<Utf8>);
typedef _ElevC = Pointer<Utf8> Function(Int32);
typedef _ElevD = Pointer<Utf8> Function(int);
typedef _InstallC = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, Int32, Int32, Int32, Pointer<Utf8>);
typedef _InstallD = Pointer<Utf8> Function(Pointer<Utf8>, Pointer<Utf8>, int, int, int, Pointer<Utf8>);
typedef _UninstallC = Pointer<Utf8> Function(Pointer<Utf8>, Int32, Pointer<Utf8>);
typedef _UninstallD = Pointer<Utf8> Function(Pointer<Utf8>, int, Pointer<Utf8>);
typedef _FreeC = Void Function(Pointer<Utf8>);
typedef _FreeD = void Function(Pointer<Utf8>);

/// 安装向导专用 FFI。和主程序共用 qwget_core.dll，但不初始化下载引擎。
class SetupApi {
  SetupApi._();
  static final SetupApi instance = SetupApi._();
  DynamicLibrary? _lib;
  bool _ready = false;

  _Str0D? _recommend;
  _Str0D? _progress;
  _Str1D? _precheck;
  _InstallD? _install;
  _UninstallD? _uninstall;
  _ElevD? _elevated;
  _Str0D? _theme;
  _Str0D? _passwordState;
  _Str1D? _passwordVerify;
  _FreeD? _free;

  bool open() {
    if (_ready) return true;
    try {
      final exeDir = File(Platform.resolvedExecutable).parent.path;
      final name = Platform.isWindows ? 'qwget_core.dll' : 'libqwget_core.so';
      final local = File('$exeDir${Platform.pathSeparator}$name');
      _lib = local.existsSync() ? DynamicLibrary.open(local.path) : DynamicLibrary.open(name);
      _recommend = _lib!.lookupFunction<_Str0C, _Str0D>('qw_recommend_install_dir');
      _progress = _lib!.lookupFunction<_Str0C, _Str0D>('qw_install_progress');
      _precheck = _lib!.lookupFunction<_Str1C, _Str1D>('qw_install_precheck');
      _install = _lib!.lookupFunction<_InstallC, _InstallD>('qw_install_run');
      _uninstall = _lib!.lookupFunction<_UninstallC, _UninstallD>('qw_uninstall_run');
      _elevated = _lib!.lookupFunction<_ElevC, _ElevD>('qw_ensure_elevated');
      _theme = _lib!.lookupFunction<_Str0C, _Str0D>('qw_system_theme');
      _passwordState = _lib!.lookupFunction<_Str0C, _Str0D>('qw_password_state');
      _passwordVerify = _lib!.lookupFunction<_Str1C, _Str1D>('qw_password_verify');
      _free = _lib!.lookupFunction<_FreeC, _FreeD>('qw_free_string');
      _ready = true;
      return true;
    } catch (_) {
      _ready = false;
      return false;
    }
  }

  Map<String, dynamic> _decode(Pointer<Utf8> p) {
    if (p == nullptr) return {'success': false, 'message': '空返回'};
    final s = p.toDartString();
    try { _free?.call(p); } catch (_) {}
    try {
      final v = jsonDecode(s);
      if (v is Map<String, dynamic>) return v;
      return {'success': false, 'message': '返回格式错误', 'raw': s};
    } catch (e) {
      return {'success': false, 'message': e.toString(), 'raw': s};
    }
  }

  Map<String, dynamic> recommendDir() => open() ? _decode(_recommend!()) : {'success': false};
  Map<String, dynamic> progress() => open() ? _decode(_progress!()) : {'success': false};
  Map<String, dynamic> systemTheme() => open() ? _decode(_theme!()) : {'success': false};
  Map<String, dynamic> passwordState() => open() ? _decode(_passwordState!()) : {'success': false};

  Map<String, dynamic> passwordVerify(String pwd) {
    if (!open()) return {'success': false};
    final a = pwd.toNativeUtf8();
    try { return _decode(_passwordVerify!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> ensureElevated({bool uninstall = false}) {
    if (!open()) return {'success': false};
    return _decode(_elevated!(uninstall ? 1 : 0));
  }

  Map<String, dynamic> precheck(String src) {
    if (!open()) return {'success': false};
    final a = src.toNativeUtf8();
    try { return _decode(_precheck!(a)); } finally { malloc.free(a); }
  }

  Map<String, dynamic> install(String src, String dst,
      {bool desktopIcon = true, bool autostart = false, bool autoUpdate = true, String assetTime = ''}) {
    if (!open()) return {'success': false};
    final a = src.toNativeUtf8();
    final b = dst.toNativeUtf8();
    final t = assetTime.toNativeUtf8();
    try {
      return _decode(_install!(a, b, desktopIcon ? 1 : 0, autostart ? 1 : 0, autoUpdate ? 1 : 0, t));
    } finally {
      malloc.free(a);
      malloc.free(b);
      malloc.free(t);
    }
  }

  Map<String, dynamic> uninstall(String appDir, {bool keepConfig = false, String pwd = ''}) {
    if (!open()) return {'success': false};
    final a = appDir.toNativeUtf8();
    final p = pwd.toNativeUtf8();
    try { return _decode(_uninstall!(a, keepConfig ? 1 : 0, p)); } finally { malloc.free(a); malloc.free(p); }
  }
}
