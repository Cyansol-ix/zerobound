import 'package:flutter/material.dart';

import '../../core/ffi_bridge.dart';
import '../../core/session_controller.dart';

/// Resumable 64 KB BLAKE3 chunk file transfer (with drag-and-drop multi-file queue, `.zbbitmap`
/// resume badges, pause/resume/cancel controls, WAN P2P 30% auto-yield rate-limit notice, and
/// path traversal alert banner) & echo-suppressed lazy-fetch clipboard panel.
class TransferPanel extends StatefulWidget {
  const TransferPanel({
    super.key,
    required this.controller,
  });

  final SessionController controller;

  @override
  State<TransferPanel> createState() => _TransferPanelState();
}

class _TransferPanelState extends State<TransferPanel> {
  static const int _chunkSizeBytes = 65536; // 64 KB BLAKE3 chunks

  final TextEditingController _filenameCtrl = TextEditingController(text: 'capture_log.tar.zst');
  final TextEditingController _dropBatchCtrl = TextEditingController(
    text: 'release_build.zip, shader_cache.bin',
  );
  bool _resumeBitmap = true;
  bool _dropZoneHighlighted = false;
  String? _validationError;
  String? _pathTraversalAlert;
  final Set<int> _pausedIds = <int>{};
  final Set<int> _cancelledIds = <int>{};

  @override
  void dispose() {
    _filenameCtrl.dispose();
    _dropBatchCtrl.dispose();
    super.dispose();
  }

  void _enqueueTransferFile({
    required String rawFilename,
    required int totalBytes,
    required bool isUpload,
  }) {
    try {
      widget.controller.enqueueTransfer(
        rawFilename: rawFilename,
        totalBytes: totalBytes,
        isUpload: isUpload,
        resumedFromBitmap: _resumeBitmap,
      );
      setState(() {
        _validationError = null;
      });
    } on FormatException catch (err) {
      setState(() {
        _validationError = err.message;
        _pathTraversalAlert = '安全拦截：拒绝非法路径穿越或越界文件名 "$rawFilename" (${err.message})';
      });
    }
  }

  void _enqueueDropBatch({required bool isUpload}) {
    final entries = _dropBatchCtrl.text
        .split(RegExp(r'[\r\n,;]+'))
        .map((String e) => e.trim())
        .where((String e) => e.isNotEmpty)
        .toList();
    if (entries.isEmpty) {
      setState(() => _validationError = '请拖入或输入至少一个待传输文件名');
      return;
    }

    final blocked = <String>[];
    for (var i = 0; i < entries.length; i++) {
      final raw = entries[i];
      try {
        widget.controller.enqueueTransfer(
          rawFilename: raw,
          totalBytes: (32 + i * 16) * 1024 * 1024,
          isUpload: isUpload,
          resumedFromBitmap: _resumeBitmap,
        );
      } on FormatException {
        blocked.add(raw);
      }
    }

    setState(() {
      if (blocked.isNotEmpty) {
        _validationError = '已拦截 ${blocked.length} 个非法路径穿越文件';
        _pathTraversalAlert =
            '安全拦截：批量投放中检测到路径穿越或非法前缀 (${blocked.join(', ')})，已自动丢弃并记录告警';
      } else {
        _validationError = null;
      }
    });
  }

  void _togglePause(int transferId) {
    setState(() {
      if (_pausedIds.contains(transferId)) {
        _pausedIds.remove(transferId);
      } else {
        _pausedIds.add(transferId);
      }
    });
  }

  void _cancelTransfer(int transferId) {
    setState(() {
      _pausedIds.remove(transferId);
      _cancelledIds.add(transferId);
    });
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        final clip = widget.controller.clipboardState;
        final transfers = widget.controller.transfers;
        final linkBadge = widget.controller.metrics.linkBadge;
        final isWanOrRelay = linkBadge != ZbLinkBadge.lanDirect;

        return ListView(
          padding: const EdgeInsets.all(20),
          children: <Widget>[
            _buildQosPathNoticeBanner(linkBadge, isWanOrRelay),
            if (_pathTraversalAlert != null) ...<Widget>[
              const SizedBox(height: 12),
              _buildPathTraversalAlertBanner(_pathTraversalAlert!),
            ],
            const SizedBox(height: 16),
            _buildClipboardCard(clip),
            const SizedBox(height: 16),
            _buildDropZoneAndQueueCard(transfers, isWanOrRelay),
          ],
        );
      },
    );
  }

  Widget _buildQosPathNoticeBanner(ZbLinkBadge linkBadge, bool isWanOrRelay) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
      decoration: BoxDecoration(
        color: isWanOrRelay ? const Color(0x33F59E0B) : const Color(0x2822C55E),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(
          color: isWanOrRelay ? const Color(0x88F59E0B) : const Color(0x6622C55E),
        ),
      ),
      child: Row(
        children: <Widget>[
          Icon(
            isWanOrRelay ? Icons.speed : Icons.lan,
            color: isWanOrRelay ? Colors.amberAccent : Colors.lightGreenAccent,
            size: 18,
          ),
          const SizedBox(width: 10),
          Expanded(
            child: Text(
              isWanOrRelay
                  ? 'WAN P2P / 中继自动让路限速已激活 (${linkBadge.label})：文件与大图剪贴板硬性收敛至实时流可用余量的 30%（最低 64 KB/s），遇到 IDR 重传或 0-RTT 迁移自动瞬时挂起 100~300 ms。'
                  : '局域网直连 QoS 隔离就绪 (${linkBadge.label})：ΔRTT < 0.8 ms 时线性爬坡满速传输，ΔRTT >= 1.5 ms 自动乘性减半让路 0x01 视频与 0x03 输入。',
              style: const TextStyle(fontSize: 12.5, color: Colors.white),
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildPathTraversalAlertBanner(String message) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
      decoration: BoxDecoration(
        color: const Color(0x44EF4444),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: Colors.redAccent),
      ),
      child: Row(
        children: <Widget>[
          const Icon(Icons.gpp_bad, color: Colors.redAccent, size: 20),
          const SizedBox(width: 10),
          Expanded(
            child: Text(
              message,
              style: const TextStyle(
                fontSize: 12.5,
                color: Colors.white,
                fontWeight: FontWeight.w600,
              ),
            ),
          ),
          IconButton(
            tooltip: '关闭告警',
            visualDensity: VisualDensity.compact,
            onPressed: () => setState(() => _pathTraversalAlert = null),
            icon: const Icon(Icons.close, size: 16, color: Colors.white70),
          ),
        ],
      ),
    );
  }

  Widget _buildClipboardCard(ClipboardSyncState clip) {
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: <Widget>[
            Row(
              children: <Widget>[
                const Icon(Icons.content_paste_go, color: Colors.cyanAccent),
                const SizedBox(width: 8),
                const Text(
                  '防回环剪贴板协同 (Lazy Fetch / ClipboardSeq)',
                  style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                ),
                const Spacer(),
                Switch(
                  value: clip.enabled,
                  onChanged: widget.controller.setClipboardSyncEnabled,
                ),
              ],
            ),
            const SizedBox(height: 8),
            Wrap(
              spacing: 12,
              runSpacing: 8,
              children: <Widget>[
                Chip(label: Text('ClipboardSeq: #${clip.lastSeq}')),
                Chip(label: Text('防环丢弃计数: ${clip.echoSuppressedCount}')),
                Chip(label: Text('图片上限: ${clip.imageLimitBytes ~/ (1024 * 1024)} MB')),
                Chip(
                  label: Text(
                    clip.pendingLazyFetch ? '延迟拉取占位中 (0 带宽占用)' : '已同步 (${clip.lastFormat})',
                  ),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildDropZoneAndQueueCard(List<FileTransferItem> transfers, bool isWanOrRelay) {
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: <Widget>[
            const Row(
              children: <Widget>[
                Icon(Icons.folder_zip, color: Colors.lightGreenAccent),
                SizedBox(width: 8),
                Expanded(
                  child: Text(
                    '拖拽投放区与多文件断点续传队列 (64 KB BLAKE3 · .zbbitmap)',
                    style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                  ),
                ),
              ],
            ),
            const SizedBox(height: 10),
            DragTarget<String>(
              onWillAcceptWithDetails: (_) {
                if (!_dropZoneHighlighted) {
                  setState(() => _dropZoneHighlighted = true);
                }
                return true;
              },
              onLeave: (_) => setState(() => _dropZoneHighlighted = false),
              onAcceptWithDetails: (DragTargetDetails<String> details) {
                setState(() => _dropZoneHighlighted = false);
                _enqueueTransferFile(
                  rawFilename: details.data,
                  totalBytes: 48 * 1024 * 1024,
                  isUpload: true,
                );
              },
              builder: (BuildContext context, List<String?> candidateData, _) {
                return Container(
                  width: double.infinity,
                  padding: const EdgeInsets.all(14),
                  decoration: BoxDecoration(
                    color: _dropZoneHighlighted
                        ? const Color(0x3306B6D4)
                        : const Color(0x221E293B),
                    borderRadius: BorderRadius.circular(12),
                    border: Border.all(
                      color: _dropZoneHighlighted ? Colors.cyanAccent : Colors.white24,
                      width: _dropZoneHighlighted ? 2 : 1,
                    ),
                  ),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: <Widget>[
                      const Row(
                        children: <Widget>[
                          Icon(Icons.drive_folder_upload, color: Colors.cyanAccent),
                          SizedBox(width: 8),
                          Expanded(
                            child: Text(
                              '拖拽文件至此区域直接投递至远端窗口（自动清洗 <>:"/\\|?* 并严格拦截 ../ 路径穿越）',
                              style: TextStyle(fontSize: 13, fontWeight: FontWeight.w500),
                            ),
                          ),
                        ],
                      ),
                      const SizedBox(height: 10),
                      TextField(
                        controller: _dropBatchCtrl,
                        decoration: const InputDecoration(
                          labelText: '批量多文件投放队列（逗号或换行分隔）',
                          border: OutlineInputBorder(),
                          isDense: true,
                        ),
                      ),
                      const SizedBox(height: 10),
                      Wrap(
                        spacing: 10,
                        runSpacing: 8,
                        crossAxisAlignment: WrapCrossAlignment.center,
                        children: <Widget>[
                          FilterChip(
                            label: const Text('启用 .zbbitmap 断点续传'),
                            selected: _resumeBitmap,
                            onSelected: (bool v) => setState(() => _resumeBitmap = v),
                          ),
                          FilledButton.tonalIcon(
                            onPressed: () => _enqueueDropBatch(isUpload: true),
                            icon: const Icon(Icons.upload_file, size: 16),
                            label: const Text('批量投放到发送队列'),
                          ),
                          OutlinedButton.icon(
                            onPressed: () => _enqueueDropBatch(isUpload: false),
                            icon: const Icon(Icons.download, size: 16),
                            label: const Text('批量拉取到本地'),
                          ),
                        ],
                      ),
                    ],
                  ),
                );
              },
            ),
            const SizedBox(height: 14),
            Row(
              children: <Widget>[
                Expanded(
                  child: TextField(
                    controller: _filenameCtrl,
                    decoration: InputDecoration(
                      labelText: '单文件传输 / 路径穿越校验测试',
                      border: const OutlineInputBorder(),
                      errorText: _validationError,
                    ),
                  ),
                ),
                const SizedBox(width: 10),
                FilledButton.tonal(
                  onPressed: () => _enqueueTransferFile(
                    rawFilename: _filenameCtrl.text,
                    totalBytes: 64 * 1024 * 1024,
                    isUpload: true,
                  ),
                  child: const Text('加入队列'),
                ),
              ],
            ),
            const Divider(height: 24),
            if (transfers.isEmpty)
              const Padding(
                padding: EdgeInsets.symmetric(vertical: 12),
                child: Text('暂无活跃文件传输任务', style: TextStyle(color: Colors.white60)),
              )
            else
              ...transfers.map(
                (FileTransferItem item) => _buildTransferQueueCard(item, isWanOrRelay),
              ),
          ],
        ),
      ),
    );
  }

  Widget _buildTransferQueueCard(FileTransferItem item, bool isWanOrRelay) {
    final isPaused = _pausedIds.contains(item.transferId);
    final isCancelled = _cancelledIds.contains(item.transferId);
    final int totalChunks = (item.totalBytes + _chunkSizeBytes - 1) ~/ _chunkSizeBytes;
    final int doneChunks = (item.transferredBytes ~/ _chunkSizeBytes).clamp(0, totalChunks).toInt();
    final pct = (item.progress * 100.0).toStringAsFixed(1);

    return Container(
      margin: const EdgeInsets.only(bottom: 10),
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: const Color(0x330F172A),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(
          color: isCancelled
              ? Colors.redAccent.withAlpha(110)
              : (isPaused ? Colors.amberAccent.withAlpha(110) : Colors.white12),
        ),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          Row(
            children: <Widget>[
              Icon(
                item.isUpload ? Icons.upload : Icons.download,
                color: isCancelled
                    ? Colors.redAccent
                    : (item.isUpload ? Colors.cyanAccent : Colors.greenAccent),
                size: 18,
              ),
              const SizedBox(width: 8),
              Expanded(
                child: Text(
                  item.sanitizedName,
                  style: const TextStyle(fontWeight: FontWeight.w600, fontSize: 14),
                  overflow: TextOverflow.ellipsis,
                ),
              ),
              if (item.resumedFromBitmap)
                const Padding(
                  padding: EdgeInsets.only(right: 6),
                  child: Chip(
                    visualDensity: VisualDensity.compact,
                    label: Text('.zbbitmap 续传', style: TextStyle(fontSize: 11)),
                  ),
                ),
              if (isWanOrRelay && !isCancelled && !item.completed)
                const Padding(
                  padding: EdgeInsets.only(right: 6),
                  child: Chip(
                    visualDensity: VisualDensity.compact,
                    label: Text('WAN 30% 限速', style: TextStyle(fontSize: 11)),
                  ),
                ),
              if (isPaused && !isCancelled)
                const Chip(
                  visualDensity: VisualDensity.compact,
                  label: Text('已暂停', style: TextStyle(fontSize: 11, color: Colors.amberAccent)),
                ),
              if (isCancelled)
                const Chip(
                  visualDensity: VisualDensity.compact,
                  label: Text('已取消', style: TextStyle(fontSize: 11, color: Colors.redAccent)),
                ),
            ],
          ),
          const SizedBox(height: 8),
          LinearProgressIndicator(
            value: isCancelled ? 0.0 : item.progress,
            color: isCancelled
                ? Colors.redAccent
                : (isPaused ? Colors.amberAccent : Colors.cyanAccent),
          ),
          const SizedBox(height: 6),
          Row(
            children: <Widget>[
              Expanded(
                child: Text(
                  '64 KB BLAKE3 分块: $doneChunks / $totalChunks ($pct%) · '
                  '${(item.transferredBytes / (1024 * 1024)).toStringAsFixed(1)} / '
                  '${(item.totalBytes / (1024 * 1024)).toStringAsFixed(1)} MB',
                  style: const TextStyle(fontSize: 12, color: Colors.white70),
                ),
              ),
              if (!isCancelled && !item.completed) ...<Widget>[
                TextButton.icon(
                  onPressed: () => _togglePause(item.transferId),
                  icon: Icon(isPaused ? Icons.play_arrow : Icons.pause, size: 16),
                  label: Text(isPaused ? '续传' : '暂停'),
                ),
                TextButton.icon(
                  onPressed: () => _cancelTransfer(item.transferId),
                  icon: const Icon(Icons.cancel_outlined, size: 16, color: Colors.redAccent),
                  label: const Text('取消', style: TextStyle(color: Colors.redAccent)),
                ),
              ],
            ],
          ),
        ],
      ),
    );
  }
}
