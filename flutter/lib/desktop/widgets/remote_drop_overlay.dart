import 'dart:async';
import 'dart:io';

import 'package:desktop_drop/desktop_drop.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/models/file_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:get/get.dart';
import 'package:path/path.dart' as p;

const String kDesktopDropPrefix = ':desktop:';

String? buildDesktopDropTargetPath(String localPath, {String? suggestedName}) {
  final trimmedPath = localPath.trim();
  if (trimmedPath.isEmpty) return null;
  String name = (suggestedName ?? '').trim();
  if (name.isEmpty ||
      name.contains('/') ||
      name.contains('\\') ||
      name == '.' ||
      name == '..') {
    final cleaned = trimmedPath.replaceAll(RegExp(r'[/\\]+$'), '');
    if (cleaned.isEmpty) return null;
    name = p.basename(cleaned);
  }
  if (name.isEmpty ||
      name == '.' ||
      name == '..' ||
      name.contains('/') ||
      name.contains('\\') ||
      name.contains('\x00')) {
    return null;
  }
  return '$kDesktopDropPrefix$name';
}

class RemoteDropOverlay extends StatefulWidget {
  final FFI ffi;
  final Widget child;
  final bool Function()? canAcceptDrop;

  const RemoteDropOverlay({
    Key? key,
    required this.ffi,
    required this.child,
    this.canAcceptDrop,
  }) : super(key: key);

  @override
  State<RemoteDropOverlay> createState() => _RemoteDropOverlayState();
}

class _RemoteDropOverlayState extends State<RemoteDropOverlay> {
  bool _dragging = false;
  bool _evtLoopStarted = false;
  bool _cardVisible = false;
  final List<int> _trackedJobIds = [];
  StreamSubscription? _jobSub;
  Timer? _autoHideTimer;

  @override
  void initState() {
    super.initState();
    if (isDesktop) {
      _jobSub = widget.ffi.fileModel.jobController.jobTable
          .listen((_) => _onJobsUpdated());
      widget.ffi.fileModel.onRemoteDropFiles = _handleRemoteDropFiles;
    }
  }

  @override
  void dispose() {
    if (widget.ffi.fileModel.onRemoteDropFiles == _handleRemoteDropFiles) {
      widget.ffi.fileModel.onRemoteDropFiles = null;
    }
    _autoHideTimer?.cancel();
    _jobSub?.cancel();
    if (_evtLoopStarted) {
      unawaited(widget.ffi.fileModel.evtLoop.close());
    }
    super.dispose();
  }

  void _onJobsUpdated() {
    if (!mounted || !_cardVisible || _trackedJobIds.isEmpty) return;
    final jobs = _currentTrackedJobs();
    if (jobs.isEmpty) return;
    final anyActive = jobs.any((j) =>
        j.state == JobState.inProgress ||
        j.state == JobState.none ||
        j.state == JobState.paused);
    final anyError = jobs.any((j) => j.state == JobState.error);
    if (anyActive || anyError) {
      _autoHideTimer?.cancel();
      _autoHideTimer = null;
      return;
    }
    if (_autoHideTimer == null) {
      _autoHideTimer = Timer(const Duration(seconds: 4), () {
        if (!mounted) return;
        setState(() {
          _cardVisible = false;
          _trackedJobIds.clear();
        });
      });
    }
  }

  List<JobProgress> _currentTrackedJobs() {
    final table = widget.ffi.fileModel.jobController.jobTable;
    final byId = <int, JobProgress>{for (final j in table) j.id: j};
    return [
      for (final id in _trackedJobIds)
        if (byId.containsKey(id)) byId[id]!,
    ];
  }

  bool get _isDropActive => widget.canAcceptDrop?.call() ?? true;

  Future<void> _handleDropDone(DropDoneDetails details) async {
    if (!mounted) return;
    if (_dragging) {
      setState(() => _dragging = false);
    }
    if (!_isDropActive) return;
    if (details.files.isEmpty) return;

    final ffi = widget.ffi;
    if (!ffi.ffiModel.pi.isSet.value) return;
    if (ffi.ffiModel.permissions['file'] == false) {
      showToast(translate('No permission of file transfer'));
      return;
    }

    final pending = <(Entry, String)>[];
    for (final xfile in details.files) {
      final localPath = xfile.path;
      final target =
          buildDesktopDropTargetPath(localPath, suggestedName: xfile.name);
      if (target == null) continue;
      bool isDir = false;
      int size = 0;
      try {
        isDir = FileSystemEntity.isDirectorySync(localPath);
        if (!isDir) {
          size = File(localPath).lengthSync();
        }
      } catch (e) {
        debugPrint('RemoteDropOverlay stat failed for $localPath: $e');
        continue;
      }
      final entry = Entry()
        ..entryType = isDir ? 1 : 4
        ..path = localPath
        ..name = target.substring(kDesktopDropPrefix.length)
        ..size = size;
      pending.add((entry, target));
    }
    if (pending.isEmpty) return;

    if (!_evtLoopStarted) {
      _evtLoopStarted = true;
      await ffi.fileModel.evtLoop.onReady();
    }

    final jobController = ffi.fileModel.jobController;
    final batchIds = <int>[];
    final sendList = <(Entry, String, int)>[];
    for (final (entry, target) in pending) {
      final jobId = jobController.addTransferJob(entry, false);
      batchIds.add(jobId);
      sendList.add((entry, target, jobId));
    }
    jobController.registerTransferConflictBatch(batchIds);

    _autoHideTimer?.cancel();
    _autoHideTimer = null;
    setState(() {
      if (!_cardVisible) {
        _trackedJobIds.clear();
      }
      _trackedJobIds.addAll(batchIds);
      _cardVisible = true;
    });

    for (final (entry, target, jobId) in sendList) {
      bind.sessionSendFiles(
        sessionId: ffi.sessionId,
        actId: jobId,
        path: entry.path,
        to: target,
        fileNum: 0,
        includeHidden: true,
        isRemote: false,
        isDir: entry.isDirectory,
      );
    }
  }

  Future<void> _handleRemoteDropFiles(List<Map<String, dynamic>> items) async {
    if (!mounted || items.isEmpty) return;
    final ffi = widget.ffi;
    if (!ffi.ffiModel.pi.isSet.value) return;
    if (ffi.ffiModel.permissions['file'] == false) {
      showToast(translate('No permission of file transfer'));
      return;
    }

    final pending = <(Entry, String)>[];
    for (final item in items) {
      final remotePath = (item['path'] as String? ?? '').trim();
      final suggestedName = (item['name'] as String? ?? '').trim();
      final target =
          buildDesktopDropTargetPath(remotePath, suggestedName: suggestedName);
      if (remotePath.isEmpty || target == null) continue;
      final isDir = item['is_dir'] == true;
      final rawSize = item['size'];
      final size = rawSize is num ? rawSize.toInt() : 0;
      final entry = Entry()
        ..entryType = isDir ? 1 : 4
        ..path = remotePath
        ..name = target.substring(kDesktopDropPrefix.length)
        ..size = size;
      pending.add((entry, target));
    }
    if (pending.isEmpty) return;

    if (!_evtLoopStarted) {
      _evtLoopStarted = true;
      await ffi.fileModel.evtLoop.onReady();
    }

    final jobController = ffi.fileModel.jobController;
    final batchIds = <int>[];
    final recvList = <(Entry, String, int)>[];
    for (final (entry, target) in pending) {
      final jobId = jobController.addTransferJob(entry, true);
      batchIds.add(jobId);
      recvList.add((entry, target, jobId));
    }
    jobController.registerTransferConflictBatch(batchIds);

    _autoHideTimer?.cancel();
    _autoHideTimer = null;
    setState(() {
      if (!_cardVisible) {
        _trackedJobIds.clear();
      }
      _trackedJobIds.addAll(batchIds);
      _cardVisible = true;
    });

    for (final (entry, target, jobId) in recvList) {
      bind.sessionSendFiles(
        sessionId: ffi.sessionId,
        actId: jobId,
        path: entry.path,
        to: target,
        fileNum: 0,
        includeHidden: true,
        isRemote: true,
        isDir: entry.isDirectory,
      );
    }
  }

  void _dismissCard() {
    _autoHideTimer?.cancel();
    _autoHideTimer = null;
    setState(() {
      _cardVisible = false;
      _trackedJobIds.clear();
    });
  }

  Widget _buildDropMask(BuildContext context) {
    final accent = Theme.of(context).colorScheme.primary;
    return Positioned.fill(
      child: IgnorePointer(
        child: Container(
          color: Colors.black.withOpacity(0.45),
          alignment: Alignment.center,
          child: Container(
            padding: const EdgeInsets.symmetric(horizontal: 28, vertical: 20),
            decoration: BoxDecoration(
              color: Colors.black.withOpacity(0.78),
              borderRadius: BorderRadius.circular(12),
              border: Border.all(color: accent, width: 2),
            ),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                Icon(Icons.file_upload_outlined, color: accent, size: 40),
                const SizedBox(height: 10),
                Text(
                  translate('Drop files to send to remote desktop'),
                  style: const TextStyle(
                    color: Colors.white,
                    fontSize: 15,
                    fontWeight: FontWeight.w500,
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }

  Widget _buildProgressCard(BuildContext context) {
    if (!_cardVisible || _trackedJobIds.isEmpty) {
      return const SizedBox.shrink();
    }
    return Positioned(
      right: 16,
      bottom: 16,
      child: Obx(() {
        final jobs = _currentTrackedJobs();
        if (jobs.isEmpty) return const SizedBox.shrink();
        final allDone = jobs.every((j) => j.state == JobState.done);
        final allDownload = jobs.every((j) => j.isRemoteToLocal);
        final allUpload = jobs.every((j) => !j.isRemoteToLocal);
        final headerText = allDone
            ? (allDownload
                ? translate('Saved to desktop')
                : (allUpload
                    ? translate('Sent to remote desktop')
                    : translate('Finished')))
            : translate('Transfer file');
        final surface = Theme.of(context).cardColor;
        return Material(
          elevation: 8,
          borderRadius: BorderRadius.circular(10),
          color: surface.withOpacity(0.95),
          child: Container(
            width: 310,
            padding: const EdgeInsets.all(10),
            decoration: BoxDecoration(
              borderRadius: BorderRadius.circular(10),
              border: Border.all(
                color: Theme.of(context).dividerColor.withOpacity(0.6),
              ),
            ),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  children: [
                    Icon(
                      allDone
                          ? Icons.check_circle_outline
                          : (allDownload
                              ? Icons.file_download_outlined
                              : Icons.file_upload_outlined),
                      size: 16,
                      color: allDone
                          ? Colors.green
                          : Theme.of(context).colorScheme.primary,
                    ),
                    const SizedBox(width: 6),
                    Expanded(
                      child: Text(
                        headerText,
                        style: const TextStyle(
                          fontSize: 12,
                          fontWeight: FontWeight.w600,
                        ),
                        overflow: TextOverflow.ellipsis,
                      ),
                    ),
                    InkWell(
                      onTap: _dismissCard,
                      borderRadius: BorderRadius.circular(4),
                      child: const Padding(
                        padding: EdgeInsets.all(2),
                        child: Icon(Icons.close, size: 15),
                      ),
                    ),
                  ],
                ),
                const SizedBox(height: 8),
                ConstrainedBox(
                  constraints: const BoxConstraints(maxHeight: 200),
                  child: ListView.separated(
                    shrinkWrap: true,
                    itemCount: jobs.length,
                    separatorBuilder: (_, __) => const SizedBox(height: 6),
                    itemBuilder: (_, index) => _buildJobRow(context, jobs[index]),
                  ),
                ),
              ],
            ),
          ),
        );
      }),
    );
  }

  void _pauseJob(JobProgress job) {
    job.state = JobState.paused;
    job.speed = 0;
    widget.ffi.fileModel.jobController.jobTable.refresh();
    unawaited(bind.sessionSetCommon(
      sessionId: widget.ffi.sessionId,
      key: 'pause-file-job',
      value: job.id.toString(),
    ));
  }

  void _resumeJob(JobProgress job) {
    widget.ffi.fileModel.jobController.resumeJob(job.id);
  }

  void _cancelJob(JobProgress job) {
    job.state = JobState.done;
    job.err = 'cancel';
    job.speed = 0;
    widget.ffi.fileModel.jobController.jobTable.refresh();
    unawaited(widget.ffi.fileModel.jobController.cancelJob(job.id));
  }

  Widget _buildJobRow(BuildContext context, JobProgress job) {
    final running =
        job.state == JobState.inProgress || job.state == JobState.none;
    final paused = job.state == JobState.paused;
    final progress = job.totalSize > 0
        ? job.percent.clamp(0.0, 1.0)
        : (running ? null : (paused ? 0.0 : 1.0));
    String subtitle;
    if (job.state == JobState.error) {
      subtitle = job.err.isNotEmpty ? translate(job.err) : translate('Error');
    } else if (paused) {
      subtitle = '${job.percentText} · ${translate('Paused')}';
    } else if (job.state == JobState.done) {
      subtitle = job.display();
    } else if (job.speed > 0) {
      subtitle = '${job.percentText} · ${readableFileSize(job.speed)}/s';
    } else {
      subtitle = job.display();
    }

    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(
          children: [
            Expanded(
              child: Text(
                job.fileName,
                style: const TextStyle(fontSize: 12),
                overflow: TextOverflow.ellipsis,
              ),
            ),
            const SizedBox(width: 6),
            Text(
              subtitle,
              style: TextStyle(
                fontSize: 11,
                color: job.state == JobState.error
                    ? Colors.redAccent
                    : Theme.of(context).hintColor,
              ),
            ),
            if (running) ...[
              const SizedBox(width: 4),
              InkWell(
                onTap: () => _pauseJob(job),
                borderRadius: BorderRadius.circular(4),
                child: Tooltip(
                  message: translate('Pause'),
                  child: const Padding(
                    padding: EdgeInsets.all(2),
                    child: Icon(Icons.pause_circle_outline, size: 15),
                  ),
                ),
              ),
            ] else if (paused) ...[
              const SizedBox(width: 4),
              InkWell(
                onTap: () => _resumeJob(job),
                borderRadius: BorderRadius.circular(4),
                child: Tooltip(
                  message: translate('Resume'),
                  child: const Padding(
                    padding: EdgeInsets.all(2),
                    child: Icon(Icons.play_circle_outline, size: 15),
                  ),
                ),
              ),
            ],
            if (running || paused) ...[
              const SizedBox(width: 2),
              InkWell(
                onTap: () => _cancelJob(job),
                borderRadius: BorderRadius.circular(4),
                child: Tooltip(
                  message: translate('Cancel'),
                  child: const Padding(
                    padding: EdgeInsets.all(2),
                    child: Icon(Icons.cancel_outlined, size: 14),
                  ),
                ),
              ),
            ],
          ],
        ),
        const SizedBox(height: 4),
        ClipRRect(
          borderRadius: BorderRadius.circular(2),
          child: LinearProgressIndicator(
            minHeight: 3,
            value: progress,
            color: job.state == JobState.error
                ? Colors.redAccent
                : (job.state == JobState.done
                    ? Colors.green
                    : (paused ? Colors.amber : null)),
          ),
        ),
      ],
    );
  }

  @override
  Widget build(BuildContext context) {
    if (!isDesktop || widget.ffi.connType != ConnType.defaultConn) {
      return widget.child;
    }
    return DropTarget(
      onDragEntered: (_) {
        if (_isDropActive && !_dragging && widget.ffi.ffiModel.pi.isSet.value) {
          setState(() => _dragging = true);
        }
      },
      onDragExited: (_) {
        if (_dragging) {
          setState(() => _dragging = false);
        }
      },
      onDragDone: _handleDropDone,
      child: Stack(
        children: [
          widget.child,
          if (_dragging) _buildDropMask(context),
          _buildProgressCard(context),
        ],
      ),
    );
  }
}
