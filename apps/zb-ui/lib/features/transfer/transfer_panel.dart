import 'package:flutter/material.dart';

import '../../core/session_controller.dart';

/// Resumable 64 KB chunk file transfer & echo-suppressed lazy-fetch clipboard panel.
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
  final TextEditingController _filenameCtrl = TextEditingController(text: 'capture_log.tar.zst');
  bool _resumeBitmap = true;
  String? _validationError;

  @override
  void dispose() {
    _filenameCtrl.dispose();
    super.dispose();
  }

  void _enqueueDemoTransfer({required bool isUpload}) {
    try {
      widget.controller.enqueueTransfer(
        rawFilename: _filenameCtrl.text,
        totalBytes: 64 * 1024 * 1024,
        isUpload: isUpload,
        resumedFromBitmap: _resumeBitmap,
      );
      setState(() => _validationError = null);
    } on FormatException catch (err) {
      setState(() => _validationError = err.message);
    }
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        final clip = widget.controller.clipboardState;
        final transfers = widget.controller.transfers;

        return ListView(
          padding: const EdgeInsets.all(20),
          children: <Widget>[
            Card(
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
                      spacing: 16,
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
            ),
            const SizedBox(height: 16),
            Card(
              child: Padding(
                padding: const EdgeInsets.all(16),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    const Row(
                      children: <Widget>[
                        Icon(Icons.folder_zip, color: Colors.lightGreenAccent),
                        SizedBox(width: 8),
                        Text(
                          '断点续传文件协同 (64 KB 分块 · BLAKE3 · 跨平台路径清洗)',
                          style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                        ),
                      ],
                    ),
                    const SizedBox(height: 8),
                    const Text(
                      '安全规则：自动清洗非法字符 (<>:"/\\|?*) 并严格拦截 ../ 路径穿越；WAN P2P 限额 <= 30% 可用余量，绝不拖垮视频流。',
                      style: TextStyle(fontSize: 12, color: Colors.white70),
                    ),
                    const SizedBox(height: 12),
                    Row(
                      children: <Widget>[
                        Expanded(
                          child: TextField(
                            controller: _filenameCtrl,
                            decoration: InputDecoration(
                              labelText: '文件名（测试路径穿越校验）',
                              border: const OutlineInputBorder(),
                              errorText: _validationError,
                            ),
                          ),
                        ),
                        const SizedBox(width: 12),
                        FilterChip(
                          label: const Text('启用 .zbbitmap 续传'),
                          selected: _resumeBitmap,
                          onSelected: (bool v) => setState(() => _resumeBitmap = v),
                        ),
                      ],
                    ),
                    const SizedBox(height: 12),
                    Wrap(
                      spacing: 10,
                      children: <Widget>[
                        FilledButton.tonalIcon(
                          onPressed: () => _enqueueDemoTransfer(isUpload: true),
                          icon: const Icon(Icons.upload_file),
                          label: const Text('添加到发送队列'),
                        ),
                        FilledButton.tonalIcon(
                          onPressed: () => _enqueueDemoTransfer(isUpload: false),
                          icon: const Icon(Icons.download),
                          label: const Text('添加到接收队列'),
                        ),
                      ],
                    ),
                    const Divider(height: 24),
                    if (transfers.isEmpty)
                      const Text('暂无活跃文件传输任务', style: TextStyle(color: Colors.white60))
                    else
                      ...transfers.map(
                        (FileTransferItem item) => ListTile(
                          contentPadding: EdgeInsets.zero,
                          leading: Icon(
                            item.isUpload ? Icons.upload : Icons.download,
                            color: item.isUpload ? Colors.cyanAccent : Colors.greenAccent,
                          ),
                          title: Text(item.sanitizedName),
                          subtitle: Column(
                            crossAxisAlignment: CrossAxisAlignment.start,
                            children: <Widget>[
                              const SizedBox(height: 4),
                              LinearProgressIndicator(value: item.progress),
                              const SizedBox(height: 4),
                              Text(
                                '${(item.transferredBytes / (1024 * 1024)).toStringAsFixed(1)} / '
                                '${(item.totalBytes / (1024 * 1024)).toStringAsFixed(1)} MB'
                                '${item.resumedFromBitmap ? ' · 已断点续传' : ''}',
                                style: const TextStyle(fontSize: 12),
                              ),
                            ],
                          ),
                        ),
                      ),
                  ],
                ),
              ),
            ),
          ],
        );
      },
    );
  }
}
