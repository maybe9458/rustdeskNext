import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../common.dart';
import '../../models/platform_model.dart';

/// Shows this device's short-lived 8-digit code and resolves peer codes.
class CodeServiceCard extends StatefulWidget {
  const CodeServiceCard({super.key});

  @override
  State<CodeServiceCard> createState() => _CodeServiceCardState();
}

class _CodeServiceCardState extends State<CodeServiceCard> {
  final TextEditingController _urlController = TextEditingController();
  Timer? _ticker;
  String _code = '';
  int _expiresAt = 0;
  String _error = '';
  String _errorKind = '';
  bool _loading = false;
  bool _setupVisible = false;

  @override
  void initState() {
    super.initState();
    _ticker = Timer.periodic(const Duration(seconds: 1), (_) {
      if (mounted && _code.isNotEmpty && _expiresAt > 0) {
        setState(() {});
      }
    });
    _refresh();
  }

  @override
  void dispose() {
    _ticker?.cancel();
    _urlController.dispose();
    super.dispose();
  }

  int get _remainingSeconds {
    if (_expiresAt <= 0) return 0;
    final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    final left = _expiresAt - now;
    return left > 0 ? left : 0;
  }

  Map<String, dynamic> _decode(String raw) {
    try {
      final decoded = jsonDecode(raw);
      if (decoded is Map) {
        return Map<String, dynamic>.from(decoded);
      }
    } catch (_) {}
    return const {};
  }

  int _epochSeconds(dynamic value) {
    if (value is num) {
      final seconds = value.toInt();
      return seconds > 100000000000 ? seconds ~/ 1000 : seconds;
    }
    return 0;
  }

  Future<void> _refresh() async {
    if (!mounted) return;
    setState(() {
      _loading = true;
      _setupVisible = false;
      _code = '';
      _expiresAt = 0;
      _error = '';
      _errorKind = '';
    });
    String raw;
    try {
      raw = await bind.mainGetMyCode();
    } catch (_) {
      if (!mounted) return;
      setState(() {
        _loading = false;
        _errorKind = 'service_unavailable';
        _error = translate('Code service unavailable');
      });
      return;
    }
    if (!mounted) return;
    final data = _decode(raw);
    if (data['ok'] == true) {
      final code = (data['code']?.toString() ?? '').replaceAll(RegExp(r'\s'), '');
      if (RegExp(r'^[0-9]{8}$').hasMatch(code)) {
        setState(() {
          _loading = false;
          _code = code;
          _expiresAt = _epochSeconds(data['expires_at']);
        });
        return;
      }
      setState(() {
        _loading = false;
        _errorKind = 'service_error';
        _error = translate('Code service returned an invalid response');
      });
      return;
    }
    setState(() {
      _loading = false;
      _errorKind = data['error']?.toString() ?? 'service_error';
      _error = codeServiceErrorTextFromData(data);
    });
  }

  Future<void> _refreshWithRevoke() async {
    final code = _code;
    if (mounted) {
      setState(() {
        _loading = true;
        _setupVisible = false;
        _code = '';
        _expiresAt = 0;
        _error = '';
        _errorKind = '';
      });
    }
    if (code.isNotEmpty) {
      try {
        await bind.mainRevokeCode(code: code);
      } catch (_) {}
    }
    await _refresh();
  }

  Future<void> _copy() async {
    await Clipboard.setData(ClipboardData(text: _code));
    if (mounted) {
      showToast(translate('Copied'));
    }
  }

  void _openSetup() {
    String url = '';
    try {
      url = bind.mainGetOptionSync(key: 'code-service-url');
    } catch (_) {}
    _urlController.text = url;
    setState(() {
      _setupVisible = true;
      _error = '';
      _errorKind = '';
    });
  }

  Future<void> _saveUrl() async {
    final url = _urlController.text.trim();
    if (!url.startsWith('http://') && !url.startsWith('https://')) {
      setState(() {
        _errorKind = 'invalid_config';
        _error = translate('Code service URL is invalid');
      });
      return;
    }
    try {
      await bind.mainSetOption(key: 'code-service-url', value: url);
    } catch (err) {
      if (!mounted) return;
      setState(() {
        _errorKind = 'invalid_config';
        _error = err.toString();
      });
      return;
    }
    if (!mounted) return;
    setState(() {
      _setupVisible = false;
    });
    await _refresh();
  }

  String _formatCode(String code) {
    if (code.length == 8) {
      return '${code.substring(0, 4)} ${code.substring(4)}';
    }
    return code;
  }

  String _formatRemaining(int seconds) {
    if (seconds <= 0) {
      return '00:00';
    }
    final minutes = (seconds ~/ 60).toString().padLeft(2, '0');
    final rest = (seconds % 60).toString().padLeft(2, '0');
    return '$minutes:$rest';
  }

  Widget _buildCode(BuildContext context) {
    final theme = Theme.of(context);
    final remaining = _remainingSeconds;
    final countdown = _expiresAt > 0 ? _formatRemaining(remaining) : '';
    final countdownColor = remaining > 0 && remaining <= 60
        ? Colors.orange
        : theme.textTheme.bodySmall?.color;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(
          children: [
            Expanded(
              child: FittedBox(
                fit: BoxFit.scaleDown,
                alignment: Alignment.centerLeft,
                child: Text(
                  _formatCode(_code),
                  style: theme.textTheme.headlineMedium?.copyWith(
                    fontWeight: FontWeight.bold,
                    letterSpacing: 4.0,
                  ),
                ),
              ),
            ),
            if (countdown.isNotEmpty)
              Text(
                countdown,
                style: theme.textTheme.bodySmall?.copyWith(color: countdownColor),
              ),
            IconButton(
              visualDensity: VisualDensity.compact,
              tooltip: translate('Copy'),
              icon: const Icon(Icons.copy, size: 18),
              onPressed: _copy,
            ),
          ],
        ),
        Text(
          translate('Share this code with the other device'),
          style: theme.textTheme.bodySmall,
        ),
      ],
    );
  }

  Widget _buildMessage(BuildContext context, String message,
      {required bool isError}) {
    final theme = Theme.of(context);
    return Row(
      children: [
        Expanded(
          child: Text(
            message,
            style: TextStyle(
              fontSize: 13,
              color: isError ? theme.colorScheme.error : theme.hintColor,
            ),
          ),
        ),
        TextButton(
          onPressed: _refresh,
          child: Text(translate('Retry')),
        ),
      ],
    );
  }

  Widget _buildSetup(BuildContext context) {
    final theme = Theme.of(context);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(
          translate('Enter the Rust sidecar URL to get an 8-digit code'),
          style: theme.textTheme.bodySmall,
        ),
        const SizedBox(height: 6),
        Row(
          children: [
            Expanded(
              child: TextField(
                controller: _urlController,
                autocorrect: false,
                enableSuggestions: false,
                keyboardType: TextInputType.url,
                onSubmitted: (_) {
                  _saveUrl();
                },
                decoration: const InputDecoration(
                  hintText: 'http://127.0.0.1:8080',
                  isDense: true,
                  border: OutlineInputBorder(),
                  contentPadding:
                      EdgeInsets.symmetric(horizontal: 10, vertical: 10),
                ),
              ),
            ),
            const SizedBox(width: 8),
            ElevatedButton(
              onPressed: _saveUrl,
              child: Text(translate('Save')),
            ),
          ],
        ),
        if (_error.isNotEmpty)
          Padding(
            padding: const EdgeInsets.only(top: 4),
            child: Text(
              _error,
              style: TextStyle(
                fontSize: 12,
                color: theme.colorScheme.error,
              ),
            ),
          ),
      ],
    );
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final expired = _code.isNotEmpty &&
        _expiresAt > 0 &&
        _remainingSeconds <= 0;
    return Card(
      margin: EdgeInsets.zero,
      elevation: 0,
      color: theme.cardColor,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(13),
        side: BorderSide(color: theme.dividerColor.withOpacity(0.5)),
      ),
      child: Padding(
        padding: const EdgeInsets.fromLTRB(16, 8, 8, 10),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Icon(
                  Icons.qr_code_2,
                  size: 18,
                  color: theme.colorScheme.primary,
                ),
                const SizedBox(width: 6),
                Expanded(
                  child: Text(
                    translate('My 8-digit code'),
                    style: theme.textTheme.titleSmall,
                  ),
                ),
                IconButton(
                  visualDensity: VisualDensity.compact,
                  tooltip: translate('Settings'),
                  icon: const Icon(Icons.settings, size: 18),
                  onPressed: _openSetup,
                ),
                if (_code.isNotEmpty)
                  IconButton(
                    visualDensity: VisualDensity.compact,
                    tooltip: translate('Refresh'),
                    icon: const Icon(Icons.refresh, size: 18),
                    onPressed: _refreshWithRevoke,
                  ),
              ],
            ),
            if (_loading) const LinearProgressIndicator(minHeight: 2),
            if (_setupVisible || _errorKind == 'not_configured')
              _buildSetup(context)
            else if (expired)
              _buildMessage(context, translate('Code expired'), isError: true)
            else if (_code.isNotEmpty)
              _buildCode(context)
            else if (_error.isNotEmpty)
              _buildMessage(context, _error, isError: true)
            else if (!_loading)
              _buildMessage(
                context,
                translate('Code service unavailable'),
                isError: true,
              ),
          ],
        ),
      ),
    );
  }
}
