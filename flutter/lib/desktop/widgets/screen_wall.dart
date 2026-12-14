import 'dart:async';
import 'dart:convert';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_gpu_texture_renderer/flutter_gpu_texture_renderer.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/formatter/id_formatter.dart';
import 'package:flutter_hbb/generated_bridge.dart'
    if (dart.library.html) 'package:flutter_hbb/web/bridge.dart';
import 'package:flutter_hbb/models/peer_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/utils/image.dart' as img;
import 'package:texture_rgba_renderer/texture_rgba_renderer.dart'
    if (dart.library.html) 'package:flutter_hbb/web/texture_rgba_renderer.dart';
import 'package:uuid/uuid.dart';

const int kScreenWallMaxDevices = 6;
const String kOptionScreenWallPeers = 'screen-wall-peers';

String normalizeScreenWallPeerId(String raw) =>
    raw.replaceAll(RegExp(r'\s+'), '').trim();

List<String> parseScreenWallPeerIds(String raw,
    {int maxDevices = kScreenWallMaxDevices}) {
  if (raw.trim().isEmpty) return <String>[];
  try {
    final decoded = jsonDecode(raw);
    if (decoded is! List) return <String>[];
    final result = <String>[];
    final seen = <String>{};
    for (final item in decoded) {
      if (item is! String) continue;
      final id = normalizeScreenWallPeerId(item);
      if (id.isEmpty || !seen.add(id)) continue;
      result.add(id);
      if (result.length >= maxDevices) break;
    }
    return result;
  } catch (_) {
    return <String>[];
  }
}

List<String> addScreenWallPeerId(List<String> current, String peerId,
    {int maxDevices = kScreenWallMaxDevices}) {
  final normalized = normalizeScreenWallPeerId(peerId);
  if (normalized.isEmpty ||
      current.contains(normalized) ||
      current.length >= maxDevices) {
    return List<String>.from(current);
  }
  return [...current, normalized];
}

int screenWallGridColumns(int count, double maxWidth) {
  return 3;
}

enum _WallTileStatus {
  stopped,
  connecting,
  connected,
  passwordRequired,
  error,
}

class _WallTileSession extends ChangeNotifier {
  final String peerId;
  String displayName;

  SessionID? _sessionId;
  StreamSubscription<EventToUI>? _sub;
  int _generation = 0;
  bool _disposed = false;

  final _textureRenderer = TextureRgbaRenderer();
  final _gpuTextureRenderer = FlutterGpuTextureRenderer();
  final bool _hasGpuTexture = !isWeb && bind.mainHasGpuTextureRender();
  final bool _useTextureRender = isDesktop && bind.mainGetUseTextureRender();

  int _textureKey = -1;
  int _rgbaTextureId = -1;
  int _gpuTextureId = -1;
  bool _isGpuTexture = false;
  int _registeredDisplay = 0;
  int _currentDisplay = 0;
  ui.Image? _fallbackImage;

  int videoWidth = 16;
  int videoHeight = 9;
  bool hasFrame = false;
  _WallTileStatus status = _WallTileStatus.stopped;
  String statusMessage = '';
  String? delayMs;
  String? fps;
  bool? direct;
  bool? secure;

  _WallTileSession({required this.peerId, required this.displayName});

  int get activeTextureId => _isGpuTexture ? _gpuTextureId : _rgbaTextureId;
  ui.Image? get fallbackImage => _fallbackImage;
  bool get isActive =>
      status == _WallTileStatus.connecting ||
      status == _WallTileStatus.connected ||
      status == _WallTileStatus.passwordRequired;

  void _notify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  Future<void> start({String? password}) async {
    if (_disposed || isWeb) return;
    await stop();
    if (_disposed) return;

    final gen = ++_generation;
    final sid = const Uuid().v4obj();
    _sessionId = sid;
    _currentDisplay = 0;
    _registeredDisplay = 0;
    hasFrame = false;
    delayMs = null;
    fps = null;
    direct = null;
    secure = null;
    status = _WallTileStatus.connecting;
    statusMessage = translate('Connecting...');
    _notify();

    try {
      final addRes = bind.sessionAddSync(
        sessionId: sid,
        id: peerId,
        isFileTransfer: false,
        isViewCamera: false,
        isPortForward: false,
        isRdp: false,
        isTerminal: false,
        switchUuid: '',
        forceRelay: false,
        password: password ?? '',
        isSharedPassword: false,
        connToken: null,
        loginMethod: '',
      );
      if (addRes.isNotEmpty) {
        _sessionId = null;
        status = _WallTileStatus.error;
        statusMessage = translate(addRes);
        _notify();
        return;
      }
      await bind.sessionSetCommon(
        sessionId: sid,
        key: 'screen-wall-preview',
        value: 'Y',
      );
      if (_generation != gen || _disposed) {
        await bind.sessionClose(sessionId: sid);
        return;
      }

      if (_useTextureRender) {
        _registerTexturesForDisplay(sid, 0, gen);
      }

      final stream = bind.sessionStart(sessionId: sid, id: peerId);
      _sub = stream.listen(
        (message) => _onMessage(message, sid, gen),
        onError: (err) {
          if (_generation != gen || _disposed) return;
          status = _WallTileStatus.error;
          statusMessage = translate('Connection failed');
          _notify();
        },
        onDone: () {
          if (_generation != gen || _disposed) return;
          if (status == _WallTileStatus.connecting ||
              status == _WallTileStatus.connected) {
            status = _WallTileStatus.stopped;
            statusMessage = translate('Paused');
            hasFrame = false;
            _notify();
          }
        },
      );
    } catch (e) {
      debugPrint('ScreenWall start failed for $peerId: $e');
      if (_generation == gen && !_disposed) {
        status = _WallTileStatus.error;
        statusMessage = translate('Connection failed');
        _notify();
      }
    }
  }

  void _registerTexturesForDisplay(SessionID sid, int display, int gen) {
    _registeredDisplay = display;
    final key = bind.getNextTextureKey();
    _textureKey = key;
    _textureRenderer.createTexture(key).then((id) async {
      if (_generation != gen || _disposed || _registeredDisplay != display) {
        if (id != -1) {
          await _textureRenderer.closeTexture(key);
        }
        return;
      }
      if (id != -1) {
        _rgbaTextureId = id;
        final ptr = await _textureRenderer.getTexturePtr(key);
        if (_generation != gen || _disposed || _registeredDisplay != display) {
          await _textureRenderer.closeTexture(key);
          _rgbaTextureId = -1;
          return;
        }
        platformFFI.registerPixelbufferTexture(sid, display, ptr);
        _notify();
      }
    }, onError: (err) {
      debugPrint('ScreenWall pixelbuffer texture error: $err');
    });

    if (_hasGpuTexture) {
      _gpuTextureRenderer.registerTexture().then((id) async {
        if (_generation != gen || _disposed || _registeredDisplay != display) {
          if (id != null) {
            await _gpuTextureRenderer.unregisterTexture(id);
          }
          return;
        }
        if (id != null) {
          _gpuTextureId = id;
          final output = await _gpuTextureRenderer.output(id);
          if (_generation != gen ||
              _disposed ||
              _registeredDisplay != display) {
            await _gpuTextureRenderer.unregisterTexture(id);
            _gpuTextureId = -1;
            return;
          }
          if (output != null) {
            platformFFI.registerGpuTexture(sid, display, output);
          }
          _notify();
        }
      }, onError: (err) {
        debugPrint('ScreenWall GPU texture error: $err');
      });
    }
  }

  Future<void> _destroyTextures(SessionID? sid) async {
    final oldKey = _textureKey;
    final oldRgba = _rgbaTextureId;
    final oldGpu = _gpuTextureId;
    final oldDisplay = _registeredDisplay;
    _textureKey = -1;
    _rgbaTextureId = -1;
    _gpuTextureId = -1;
    _isGpuTexture = false;

    bool waited = false;
    if (sid != null && oldRgba != -1) {
      platformFFI.registerPixelbufferTexture(sid, oldDisplay, 0);
      waited = true;
    }
    if (sid != null && _hasGpuTexture && oldGpu != -1) {
      platformFFI.registerGpuTexture(sid, oldDisplay, 0);
      waited = true;
    }
    if (waited) {
      await Future.delayed(const Duration(milliseconds: 100));
    }
    if (oldKey != -1 && oldRgba != -1) {
      try {
        await _textureRenderer.closeTexture(oldKey);
      } catch (_) {}
    }
    if (_hasGpuTexture && oldGpu != -1) {
      try {
        await _gpuTextureRenderer.unregisterTexture(oldGpu);
      } catch (_) {}
    }
  }

  Future<void> _onMessage(EventToUI message, SessionID sid, int gen) async {
    if (_generation != gen || _disposed) return;
    if (message is EventToUI_Event) {
      if (message.field0 == 'close') {
        if (status != _WallTileStatus.error &&
            status != _WallTileStatus.passwordRequired) {
          status = _WallTileStatus.stopped;
          statusMessage = translate('Paused');
        }
        hasFrame = false;
        _notify();
        return;
      }
      Map<String, dynamic>? evt;
      try {
        evt = json.decode(message.field0) as Map<String, dynamic>?;
      } catch (_) {
        return;
      }
      if (evt == null) return;
      final name = evt['name'];
      if (name == 'connection_ready') {
        secure = evt['secure'] == 'true';
        direct = evt['direct'] == 'true';
        _notify();
      } else if (name == 'peer_info' || name == 'sync_peer_info') {
        await _handlePeerInfo(evt, sid, gen);
      } else if (name == 'update_quality_status') {
        _handleQualityStatus(evt);
      } else if (name == 'msgbox') {
        _handleMsgBox(evt, gen);
      }
    } else if (message is EventToUI_Texture) {
      final gpuTexture = message.field1;
      if (gpuTexture && !_hasGpuTexture) return;
      _isGpuTexture = gpuTexture;
      hasFrame = true;
      status = _WallTileStatus.connected;
      statusMessage = '';
      _notify();
    } else if (message is EventToUI_Rgba) {
      final display = message.field0;
      final sz = platformFFI.getRgbaSize(sid, display);
      if (sz == 0) {
        platformFFI.nextRgba(sid, display);
        return;
      }
      final rgba = platformFFI.getRgba(sid, display, sz);
      if (rgba == null) {
        platformFFI.nextRgba(sid, display);
        return;
      }
      if (videoWidth > 0 && videoHeight > 0) {
        final decoded = await img.decodeImageFromPixels(
          rgba,
          videoWidth,
          videoHeight,
          isWeb | isWindows | isLinux
              ? ui.PixelFormat.rgba8888
              : ui.PixelFormat.bgra8888,
        );
        platformFFI.nextRgba(sid, display);
        if (_generation != gen || _disposed) {
          decoded?.dispose();
          return;
        }
        if (decoded != null) {
          _fallbackImage?.dispose();
          _fallbackImage = decoded;
          hasFrame = true;
          status = _WallTileStatus.connected;
          statusMessage = '';
          _notify();
        }
      } else {
        platformFFI.nextRgba(sid, display);
      }
    }
  }

  Future<void> _handlePeerInfo(
      Map<String, dynamic> evt, SessionID sid, int gen) async {
    try {
      final username = evt['username']?.toString() ?? '';
      final hostname = evt['hostname']?.toString() ?? '';
      final alias = bind.mainGetPeerOptionSync(id: peerId, key: 'alias');
      if (alias.isNotEmpty) {
        displayName = alias;
      } else if (username.isNotEmpty && hostname.isNotEmpty) {
        displayName = '$username@$hostname';
      }

      if (evt['current_display'] != null) {
        _currentDisplay = int.tryParse(evt['current_display'].toString()) ?? 0;
      }
      if (evt['displays'] != null) {
        final displays = json.decode(evt['displays']) as List<dynamic>;
        if (displays.isNotEmpty) {
          final idx =
              (_currentDisplay >= 0 && _currentDisplay < displays.length)
                  ? _currentDisplay
                  : 0;
          _currentDisplay = idx;
          final d = displays[idx] as Map<String, dynamic>;
          final w = (d['width'] as num?)?.toInt() ?? 0;
          final h = (d['height'] as num?)?.toInt() ?? 0;
          if (w > 0 && h > 0) {
            videoWidth = w;
            videoHeight = h;
            if (_useTextureRender && _registeredDisplay != idx) {
              await _destroyTextures(sid);
              if (_generation != gen || _disposed) return;
              _registerTexturesForDisplay(sid, idx, gen);
            }
            await bind.sessionSetSize(
              sessionId: sid,
              display: idx,
              width: w,
              height: h,
            );
          }
        }
      }
      if (status == _WallTileStatus.connecting ||
          status == _WallTileStatus.passwordRequired) {
        status = _WallTileStatus.connected;
        statusMessage = '';
      }
      _notify();
    } catch (e) {
      debugPrint('ScreenWall peer_info parse error for $peerId: $e');
    }
  }

  void _handleQualityStatus(Map<String, dynamic> evt) {
    bool changed = false;
    final rawDelay = evt['delay']?.toString() ?? '';
    if (rawDelay.isNotEmpty && rawDelay != delayMs) {
      delayMs = rawDelay;
      changed = true;
    }
    final rawFps = evt['fps']?.toString() ?? '';
    if (rawFps.isNotEmpty) {
      try {
        final decoded = jsonDecode(rawFps) as Map<String, dynamic>;
        final cur = decoded[_currentDisplay.toString()] ??
            (decoded.isNotEmpty ? decoded.values.first : null);
        if (cur != null) {
          final nextFps = cur.toString();
          if (nextFps != fps) {
            fps = nextFps;
            changed = true;
          }
        }
      } catch (_) {}
    }
    if (changed) {
      _notify();
    }
  }

  void _handleMsgBox(Map<String, dynamic> evt, int gen) {
    final type = evt['type']?.toString() ?? '';
    final title = evt['title']?.toString() ?? '';
    final text = evt['text']?.toString() ?? '';
    if (type == 'input-password' || type == 're-input-password') {
      status = _WallTileStatus.passwordRequired;
      statusMessage = type == 're-input-password'
          ? translate('Wrong Password')
          : translate('Password required');
      _notify();
    } else if (type == 'wait-remote-accept-nook') {
      status = _WallTileStatus.connecting;
      statusMessage = translate('Waiting');
      _notify();
    } else if (type.contains('error') || title == 'Connection Error') {
      final msg =
          text.isNotEmpty ? translate(text) : translate('Connection failed');
      final errGen = _generation + 1;
      stop().then((_) {
        if (_disposed || _generation != errGen) return;
        status = _WallTileStatus.error;
        statusMessage = msg;
        _notify();
      });
    }
  }

  Future<void> submitPassword(String password, bool remember) async {
    final sid = _sessionId;
    if (sid == null || _disposed) return;
    status = _WallTileStatus.connecting;
    statusMessage = translate('Connecting...');
    _notify();
    await bind.sessionLogin(
      sessionId: sid,
      osUsername: '',
      osPassword: '',
      password: password,
      remember: remember,
    );
  }

  Future<void> stop() async {
    _generation++;
    final sid = _sessionId;
    _sessionId = null;
    final sub = _sub;
    _sub = null;
    if (sub != null) {
      await sub.cancel();
    }
    await _destroyTextures(sid);
    if (sid != null) {
      try {
        await bind.sessionClose(sessionId: sid);
      } catch (_) {}
    }
    _fallbackImage?.dispose();
    _fallbackImage = null;
    hasFrame = false;
    delayMs = null;
    fps = null;
    status = _WallTileStatus.stopped;
    statusMessage = translate('Paused');
    _notify();
  }

  @override
  void dispose() {
    _disposed = true;
    unawaited(stop());
    super.dispose();
  }
}

class ScreenWallView extends StatefulWidget {
  const ScreenWallView({Key? key}) : super(key: key);

  @override
  State<ScreenWallView> createState() => _ScreenWallViewState();
}

class _ScreenWallViewState extends State<ScreenWallView> {
  final List<_WallTileSession> _tiles = [];
  bool _lastAnyActive = false;

  @override
  void initState() {
    super.initState();
    _loadSavedPeers();
  }

  void _onTileChanged() {
    if (!mounted) return;
    final nextAnyActive = _tiles.any((t) => t.isActive);
    if (nextAnyActive != _lastAnyActive) {
      _lastAnyActive = nextAnyActive;
      setState(() {});
    }
  }

  void _loadSavedPeers() {
    final raw = bind.getLocalFlutterOption(k: kOptionScreenWallPeers);
    final ids = parseScreenWallPeerIds(raw);
    for (final id in ids) {
      final tile = _WallTileSession(
        peerId: id,
        displayName: _resolveInitialName(id),
      );
      tile.addListener(_onTileChanged);
      _tiles.add(tile);
      unawaited(tile.start());
    }
    _lastAnyActive = _tiles.any((t) => t.isActive);
  }

  String _resolveInitialName(String peerId) {
    final alias = bind.mainGetPeerOptionSync(id: peerId, key: 'alias');
    if (alias.isNotEmpty) return alias;
    for (final peer in _collectKnownPeers()) {
      if (peer.id == peerId) {
        if (peer.alias.isNotEmpty) return peer.alias;
        if (peer.username.isNotEmpty && peer.hostname.isNotEmpty) {
          return '${peer.username}@${peer.hostname}';
        }
        break;
      }
    }
    return formatID(peerId);
  }

  List<Peer> _collectKnownPeers() {
    final seen = <String>{};
    final result = <Peer>[];
    for (final source in [
      gFFI.recentPeersModel.peers,
      gFFI.favoritePeersModel.peers,
      gFFI.lanPeersModel.peers,
    ]) {
      for (final peer in source) {
        final id = normalizeScreenWallPeerId(peer.id);
        if (id.isNotEmpty && seen.add(id)) {
          result.add(peer);
        }
      }
    }
    return result;
  }

  Future<void> _savePeers() async {
    final ids = _tiles.map((t) => t.peerId).toList();
    await bind.setLocalFlutterOption(
      k: kOptionScreenWallPeers,
      v: jsonEncode(ids),
    );
  }

  Future<void> _applyPeerIds(List<String> targetIds) async {
    final capped = targetIds.take(kScreenWallMaxDevices).toList();
    final targetSet = capped.toSet();

    final toRemove = _tiles.where((t) => !targetSet.contains(t.peerId)).toList();
    for (final tile in toRemove) {
      tile.removeListener(_onTileChanged);
      _tiles.remove(tile);
      tile.dispose();
    }

    final existingMap = {for (final t in _tiles) t.peerId: t};
    final ordered = <_WallTileSession>[];
    for (final id in capped) {
      final existing = existingMap[id];
      if (existing != null) {
        ordered.add(existing);
      } else {
        final tile = _WallTileSession(
          peerId: id,
          displayName: _resolveInitialName(id),
        );
        tile.addListener(_onTileChanged);
        ordered.add(tile);
        unawaited(tile.start());
      }
    }

    setState(() {
      _tiles
        ..clear()
        ..addAll(ordered);
      _lastAnyActive = _tiles.any((t) => t.isActive);
    });
    await _savePeers();
  }

  Future<void> _removeTile(_WallTileSession tile) async {
    tile.removeListener(_onTileChanged);
    setState(() {
      _tiles.remove(tile);
      _lastAnyActive = _tiles.any((t) => t.isActive);
    });
    tile.dispose();
    await _savePeers();
  }

  void _startAll() {
    for (final tile in _tiles) {
      if (!tile.isActive) {
        unawaited(tile.start());
      }
    }
  }

  void _stopAll() {
    for (final tile in _tiles) {
      if (tile.isActive) {
        unawaited(tile.stop());
      }
    }
  }

  Future<void> _openFullControl(_WallTileSession tile) async {
    await tile.stop();
    if (!mounted) return;
    await connect(context, tile.peerId);
  }

  Future<void> _showPasswordDialog(_WallTileSession tile) async {
    final controller = TextEditingController();
    bool remember = true;
    final submitted = await showDialog<bool>(
      context: context,
      builder: (dialogContext) => StatefulBuilder(
        builder: (context, setDialogState) => AlertDialog(
          title: Text('${translate('Password')} - ${tile.displayName}'),
          content: SizedBox(
            width: 300,
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                TextField(
                  controller: controller,
                  obscureText: true,
                  autofocus: true,
                  decoration: InputDecoration(
                    labelText: translate('Password'),
                    isDense: true,
                  ),
                  onSubmitted: (_) => Navigator.of(dialogContext).pop(true),
                ),
                const SizedBox(height: 8),
                CheckboxListTile(
                  contentPadding: EdgeInsets.zero,
                  dense: true,
                  controlAffinity: ListTileControlAffinity.leading,
                  title: Text(translate('Remember password')),
                  value: remember,
                  onChanged: (v) =>
                      setDialogState(() => remember = v ?? true),
                ),
              ],
            ),
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.of(dialogContext).pop(false),
              child: Text(translate('Cancel')),
            ),
            ElevatedButton(
              onPressed: () => Navigator.of(dialogContext).pop(true),
              child: Text(translate('OK')),
            ),
          ],
        ),
      ),
    );
    final pwd = controller.text;
    controller.dispose();
    if (submitted == true && pwd.isNotEmpty) {
      await tile.submitPassword(pwd, remember);
    }
  }

  Future<void> _showAddDevicesDialog() async {
    final knownPeers = _collectKnownPeers();
    final selected = _tiles.map((t) => t.peerId).toList();
    final manualCtrl = TextEditingController();

    final confirmed = await showDialog<bool>(
      context: context,
      builder: (dialogContext) => StatefulBuilder(
        builder: (context, setDialogState) {
          void addManual() {
            final next = addScreenWallPeerId(selected, manualCtrl.text);
            if (next.length != selected.length) {
              setDialogState(() {
                selected
                  ..clear()
                  ..addAll(next);
                manualCtrl.clear();
              });
            }
          }

          return AlertDialog(
            title: Row(
              children: [
                Expanded(child: Text(translate('Add device'))),
                Text(
                  '${selected.length}/$kScreenWallMaxDevices',
                  style: TextStyle(
                    fontSize: 13,
                    color: Theme.of(context).hintColor,
                  ),
                ),
              ],
            ),
            content: SizedBox(
              width: 380,
              height: 360,
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    children: [
                      Expanded(
                        child: TextField(
                          controller: manualCtrl,
                          decoration: InputDecoration(
                            hintText: translate('ID'),
                            isDense: true,
                          ),
                          onSubmitted: (_) => addManual(),
                        ),
                      ),
                      const SizedBox(width: 8),
                      ElevatedButton(
                        onPressed: selected.length >= kScreenWallMaxDevices
                            ? null
                            : addManual,
                        child: Text(translate('Add')),
                      ),
                    ],
                  ),
                  const SizedBox(height: 8),
                  Text(
                    translate('Up to 6 devices'),
                    style: TextStyle(
                      fontSize: 12,
                      color: Theme.of(context).hintColor,
                    ),
                  ),
                  const SizedBox(height: 8),
                  Expanded(
                    child: knownPeers.isEmpty
                        ? Center(
                            child: Text(
                              translate('Empty'),
                              style: TextStyle(
                                color: Theme.of(context).hintColor,
                              ),
                            ),
                          )
                        : ListView.builder(
                            itemCount: knownPeers.length,
                            itemBuilder: (_, index) {
                              final peer = knownPeers[index];
                              final id = normalizeScreenWallPeerId(peer.id);
                              final checked = selected.contains(id);
                              final canAdd = checked ||
                                  selected.length < kScreenWallMaxDevices;
                              final subtitle = peer.alias.isNotEmpty
                                  ? peer.alias
                                  : (peer.username.isNotEmpty &&
                                          peer.hostname.isNotEmpty)
                                      ? '${peer.username}@${peer.hostname}'
                                      : '';
                              return CheckboxListTile(
                                dense: true,
                                value: checked,
                                onChanged: !canAdd
                                    ? null
                                    : (v) {
                                        setDialogState(() {
                                          if (v == true) {
                                            if (!selected.contains(id) &&
                                                selected.length <
                                                    kScreenWallMaxDevices) {
                                              selected.add(id);
                                            }
                                          } else {
                                            selected.remove(id);
                                          }
                                        });
                                      },
                                title: Text(formatID(id)),
                                subtitle:
                                    subtitle.isNotEmpty ? Text(subtitle) : null,
                              );
                            },
                          ),
                  ),
                ],
              ),
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.of(dialogContext).pop(false),
                child: Text(translate('Cancel')),
              ),
              ElevatedButton(
                onPressed: () => Navigator.of(dialogContext).pop(true),
                child: Text(translate('OK')),
              ),
            ],
          );
        },
      ),
    );
    manualCtrl.dispose();
    if (confirmed == true) {
      await _applyPeerIds(selected);
    }
  }

  @override
  void dispose() {
    for (final tile in _tiles) {
      tile.removeListener(_onTileChanged);
      tile.dispose();
    }
    _tiles.clear();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final anyActive = _tiles.any((t) => t.isActive);
    return Column(
      children: [
        Padding(
          padding: const EdgeInsets.only(bottom: 8, right: 12),
          child: Row(
            children: [
              Text(
                '${translate('Screen wall')} (${_tiles.length}/$kScreenWallMaxDevices)',
                style: const TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w500,
                ),
              ),
              const SizedBox(width: 8),
              Text(
                translate('Double-click to control'),
                style: TextStyle(
                  fontSize: 12,
                  color: Theme.of(context).hintColor,
                ),
              ),
              const Spacer(),
              if (_tiles.isNotEmpty) ...[
                TextButton.icon(
                  onPressed: anyActive ? _stopAll : _startAll,
                  icon: Icon(
                    anyActive ? Icons.stop_circle_outlined : Icons.play_arrow,
                    size: 16,
                  ),
                  label: Text(
                    translate(anyActive ? 'Stop all' : 'Start all'),
                    style: const TextStyle(fontSize: 12),
                  ),
                ),
                const SizedBox(width: 6),
              ],
              ElevatedButton.icon(
                onPressed: _showAddDevicesDialog,
                icon: const Icon(Icons.add, size: 16),
                label: Text(
                  translate('Add device'),
                  style: const TextStyle(fontSize: 12),
                ),
                style: ElevatedButton.styleFrom(
                  padding:
                      const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
                  minimumSize: const Size(0, 30),
                ),
              ),
            ],
          ),
        ),
        Expanded(
          child: Padding(
            padding: const EdgeInsets.only(right: 12),
            child: LayoutBuilder(
              builder: (context, constraints) {
                final cols = screenWallGridColumns(
                  kScreenWallMaxDevices,
                  constraints.maxWidth,
                );
                final rows = (kScreenWallMaxDevices / cols).ceil();
                const spacing = 8.0;
                final tileWidth =
                    (constraints.maxWidth - spacing * (cols - 1)) / cols;
                final tileHeight =
                    (constraints.maxHeight - spacing * (rows - 1)) / rows;
                final aspect = (tileWidth > 0 && tileHeight > 0)
                    ? (tileWidth / tileHeight).clamp(0.8, 2.2)
                    : 16 / 10;
                return GridView.builder(
                  physics: const NeverScrollableScrollPhysics(),
                  gridDelegate: SliverGridDelegateWithFixedCrossAxisCount(
                    crossAxisCount: cols,
                    crossAxisSpacing: spacing,
                    mainAxisSpacing: spacing,
                    childAspectRatio: aspect,
                  ),
                  itemCount: kScreenWallMaxDevices,
                  itemBuilder: (_, index) {
                    if (index >= _tiles.length) {
                      return _buildEmptySlot(context);
                    }
                    final tile = _tiles[index];
                    return _ScreenWallTile(
                      key: ValueKey(tile.peerId),
                      tile: tile,
                      onDoubleTap: () => _openFullControl(tile),
                      onEnterPassword: () => _showPasswordDialog(tile),
                      onRemove: () => _removeTile(tile),
                    );
                  },
                );
              },
            ),
          ),
        ),
      ],
    );
  }

  Widget _buildEmptySlot(BuildContext context) {
    final hint = Theme.of(context).hintColor;
    return Material(
      color: Colors.transparent,
      child: InkWell(
        onTap: _showAddDevicesDialog,
        borderRadius: BorderRadius.circular(8),
        child: Container(
          decoration: BoxDecoration(
            color: Theme.of(context).cardColor.withOpacity(0.35),
            borderRadius: BorderRadius.circular(8),
            border: Border.all(
              color: Theme.of(context).dividerColor.withOpacity(0.45),
            ),
          ),
          child: Center(
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                Icon(
                  Icons.add_circle_outline,
                  size: 24,
                  color: hint.withOpacity(0.6),
                ),
                const SizedBox(height: 6),
                Text(
                  translate('Add device'),
                  style: TextStyle(
                    fontSize: 12,
                    color: hint.withOpacity(0.75),
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

class _ScreenWallTile extends StatelessWidget {
  final _WallTileSession tile;
  final VoidCallback onDoubleTap;
  final VoidCallback onEnterPassword;
  final VoidCallback onRemove;

  const _ScreenWallTile({
    Key? key,
    required this.tile,
    required this.onDoubleTap,
    required this.onEnterPassword,
    required this.onRemove,
  }) : super(key: key);

  Color _statusColor() {
    switch (tile.status) {
      case _WallTileStatus.connected:
        return Colors.green;
      case _WallTileStatus.connecting:
        return Colors.amber;
      case _WallTileStatus.passwordRequired:
      case _WallTileStatus.error:
        return Colors.redAccent;
      case _WallTileStatus.stopped:
        return Colors.grey;
    }
  }

  String _metricsText() {
    final parts = <String>[];
    if (tile.delayMs != null && tile.delayMs!.isNotEmpty) {
      parts.add('${tile.delayMs}ms');
    }
    if (tile.fps != null && tile.fps!.isNotEmpty) {
      parts.add('${tile.fps}fps');
    }
    return parts.join(' ');
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: tile,
      builder: (context, _) {
        final metrics = _metricsText();
        return Container(
          decoration: BoxDecoration(
            color: Colors.black,
            borderRadius: BorderRadius.circular(8),
            border: Border.all(
              color: Theme.of(context).dividerColor.withOpacity(0.5),
            ),
          ),
          clipBehavior: Clip.antiAlias,
          child: Column(
            children: [
              Container(
                height: 28,
                padding: const EdgeInsets.symmetric(horizontal: 8),
                color: Colors.black.withOpacity(0.75),
                child: Row(
                  children: [
                    Container(
                      width: 7,
                      height: 7,
                      decoration: BoxDecoration(
                        color: _statusColor(),
                        shape: BoxShape.circle,
                      ),
                    ),
                    const SizedBox(width: 6),
                    Expanded(
                      child: Tooltip(
                        message: '${tile.displayName} (${formatID(tile.peerId)})',
                        child: Text(
                          tile.displayName,
                          style: const TextStyle(
                            color: Colors.white,
                            fontSize: 11,
                          ),
                          overflow: TextOverflow.ellipsis,
                        ),
                      ),
                    ),
                    if (metrics.isNotEmpty)
                      Padding(
                        padding: const EdgeInsets.only(right: 6),
                        child: Text(
                          metrics,
                          style: const TextStyle(
                            color: Colors.white70,
                            fontSize: 10,
                            fontFeatures: [ui.FontFeature.tabularFigures()],
                          ),
                        ),
                      ),
                    _tileAction(
                      icon: tile.isActive ? Icons.stop : Icons.play_arrow,
                      tooltip:
                          translate(tile.isActive ? 'Stop' : 'Connect'),
                      onTap: () => tile.isActive
                          ? unawaited(tile.stop())
                          : unawaited(tile.start()),
                    ),
                    _tileAction(
                      icon: Icons.open_in_new,
                      tooltip: translate('Double-click to control'),
                      onTap: onDoubleTap,
                    ),
                    _tileAction(
                      icon: Icons.close,
                      tooltip: translate('Remove'),
                      onTap: onRemove,
                    ),
                  ],
                ),
              ),
              Expanded(
                child: GestureDetector(
                  behavior: HitTestBehavior.opaque,
                  onDoubleTap: onDoubleTap,
                  child: _buildBody(context),
                ),
              ),
            ],
          ),
        );
      },
    );
  }

  Widget _tileAction({
    required IconData icon,
    required String tooltip,
    required VoidCallback onTap,
  }) {
    return Tooltip(
      message: tooltip,
      child: InkWell(
        onTap: onTap,
        borderRadius: BorderRadius.circular(4),
        child: Padding(
          padding: const EdgeInsets.all(3),
          child: Icon(icon, size: 14, color: Colors.white70),
        ),
      ),
    );
  }

  Widget _buildBody(BuildContext context) {
    if (tile.hasFrame) {
      final textureId = tile.activeTextureId;
      if (textureId != -1) {
        return Center(
          child: FittedBox(
            fit: BoxFit.contain,
            child: SizedBox(
              width: tile.videoWidth.toDouble(),
              height: tile.videoHeight.toDouble(),
              child: Texture(
                textureId: textureId,
                filterQuality: FilterQuality.low,
              ),
            ),
          ),
        );
      }
      if (tile.fallbackImage != null) {
        return Center(
          child: RawImage(
            image: tile.fallbackImage,
            fit: BoxFit.contain,
            filterQuality: FilterQuality.low,
          ),
        );
      }
    }

    switch (tile.status) {
      case _WallTileStatus.connecting:
        return Center(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              const SizedBox(
                width: 20,
                height: 20,
                child: CircularProgressIndicator(strokeWidth: 2),
              ),
              const SizedBox(height: 8),
              Text(
                tile.statusMessage.isNotEmpty
                    ? tile.statusMessage
                    : translate('Connecting...'),
                style: const TextStyle(color: Colors.white70, fontSize: 12),
                textAlign: TextAlign.center,
              ),
            ],
          ),
        );
      case _WallTileStatus.passwordRequired:
        return Center(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              const Icon(Icons.lock_outline, color: Colors.amber, size: 24),
              const SizedBox(height: 6),
              Text(
                tile.statusMessage,
                style: const TextStyle(color: Colors.white70, fontSize: 12),
              ),
              const SizedBox(height: 8),
              ElevatedButton(
                onPressed: onEnterPassword,
                style: ElevatedButton.styleFrom(
                  padding:
                      const EdgeInsets.symmetric(horizontal: 12, vertical: 4),
                  minimumSize: const Size(0, 28),
                ),
                child: Text(
                  translate('Password'),
                  style: const TextStyle(fontSize: 12),
                ),
              ),
            ],
          ),
        );
      case _WallTileStatus.error:
        return Center(
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 12),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                const Icon(Icons.error_outline,
                    color: Colors.redAccent, size: 22),
                const SizedBox(height: 6),
                Text(
                  tile.statusMessage,
                  style: const TextStyle(color: Colors.white70, fontSize: 12),
                  textAlign: TextAlign.center,
                  maxLines: 2,
                  overflow: TextOverflow.ellipsis,
                ),
                const SizedBox(height: 8),
                OutlinedButton(
                  onPressed: () => unawaited(tile.start()),
                  style: OutlinedButton.styleFrom(
                    foregroundColor: Colors.white,
                    side: const BorderSide(color: Colors.white38),
                    padding:
                        const EdgeInsets.symmetric(horizontal: 12, vertical: 4),
                    minimumSize: const Size(0, 28),
                  ),
                  child: Text(
                    translate('Retry'),
                    style: const TextStyle(fontSize: 12),
                  ),
                ),
              ],
            ),
          ),
        );
      case _WallTileStatus.stopped:
        return Center(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Text(
                translate('Paused'),
                style: const TextStyle(color: Colors.white54, fontSize: 12),
              ),
              const SizedBox(height: 8),
              OutlinedButton(
                onPressed: () => unawaited(tile.start()),
                style: OutlinedButton.styleFrom(
                  foregroundColor: Colors.white,
                  side: const BorderSide(color: Colors.white38),
                  padding:
                      const EdgeInsets.symmetric(horizontal: 12, vertical: 4),
                  minimumSize: const Size(0, 28),
                ),
                child: Text(
                  translate('Connect'),
                  style: const TextStyle(fontSize: 12),
                ),
              ),
            ],
          ),
        );
      case _WallTileStatus.connected:
        return Center(
          child: Text(
            translate('Waiting'),
            style: const TextStyle(color: Colors.white70, fontSize: 12),
          ),
        );
    }
  }
}
