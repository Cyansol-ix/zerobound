import 'dart:async';

import 'package:flutter/material.dart';

import 'app_updater.dart';
import 'app_version.dart';

/// Circular upgrade icon button styled directly after the user's reference (Image 1):
/// subtle circular light button with soft grey border and a crisp green ring + upward arrow (`↑`).
class UpgradeCircleButton extends StatelessWidget {
  const UpgradeCircleButton({
    super.key,
    required this.updater,
    required this.onTap,
    this.size = 30,
  });

  final AppUpdater updater;
  final VoidCallback onTap;
  final double size;

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: updater,
      builder: (BuildContext context, _) {
        final hasUpdate = updater.hasUpdate;
        final busy = updater.busy;
        final tooltip = hasUpdate
            ? '发现新版本 ${updater.latestRelease?.displayVersion ?? ''}，点击在线升级'
            : '检查更新（当前 $kAppVersionLabel）';

        return Tooltip(
          message: tooltip,
          child: Stack(
            clipBehavior: Clip.none,
            children: <Widget>[
              Material(
                color: Colors.white,
                shape: const CircleBorder(),
                child: InkWell(
                  customBorder: const CircleBorder(),
                  onTap: onTap,
                  child: Container(
                    width: size,
                    height: size,
                    decoration: BoxDecoration(
                      shape: BoxShape.circle,
                      color: Colors.white,
                      border: Border.all(
                        color: hasUpdate
                            ? const Color(0xFF86EFAC)
                            : const Color(0xFFE2E8F0),
                        width: 1.1,
                      ),
                      boxShadow: const <BoxShadow>[
                        BoxShadow(
                          color: Color(0x0D000000),
                          blurRadius: 4,
                          offset: Offset(0, 1),
                        ),
                      ],
                    ),
                    child: Center(
                      child: busy
                          ? SizedBox(
                              width: size * 0.56,
                              height: size * 0.56,
                              child: CircularProgressIndicator(
                                strokeWidth: 2,
                                value: updater.downloading && updater.downloadProgress > 0
                                    ? updater.downloadProgress
                                    : null,
                                color: const Color(0xFF22C55E),
                              ),
                            )
                          : Container(
                              width: size * 0.58,
                              height: size * 0.58,
                              decoration: BoxDecoration(
                                shape: BoxShape.circle,
                                border: Border.all(
                                  color: const Color(0xFF22C55E),
                                  width: 1.7,
                                ),
                              ),
                              child: Icon(
                                Icons.arrow_upward_rounded,
                                size: size * 0.36,
                                color: const Color(0xFF22C55E),
                              ),
                            ),
                    ),
                  ),
                ),
              ),
              if (hasUpdate && !busy)
                Positioned(
                  right: -1,
                  top: -1,
                  child: Container(
                    width: 8,
                    height: 8,
                    decoration: BoxDecoration(
                      color: const Color(0xFFEF4444),
                      shape: BoxShape.circle,
                      border: Border.all(color: Colors.white, width: 1.3),
                    ),
                  ),
                ),
            ],
          ),
        );
      },
    );
  }
}

/// Opens the cross-platform in-app software update dialog (`V0.1.0+`).
Future<void> showAppUpdateDialog(
  BuildContext context, {
  required AppUpdater updater,
  Future<void> Function()? onBeforeExit,
}) {
  if (!updater.busy && !updater.hasUpdate) {
    unawaited(updater.checkForUpdates(forceRefresh: true));
  }
  return showDialog<void>(
    context: context,
    barrierColor: Colors.black26,
    builder: (BuildContext ctx) => _AppUpdateDialog(
      updater: updater,
      onBeforeExit: onBeforeExit,
    ),
  );
}

class _AppUpdateDialog extends StatelessWidget {
  const _AppUpdateDialog({
    required this.updater,
    this.onBeforeExit,
  });

  final AppUpdater updater;
  final Future<void> Function()? onBeforeExit;

  static String _formatBytes(int bytes) {
    if (bytes <= 0) return '0 B';
    if (bytes < 1024 * 1024) {
      return '${(bytes / 1024).toStringAsFixed(0)} KB';
    }
    return '${(bytes / (1024 * 1024)).toStringAsFixed(1)} MB';
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: updater,
      builder: (BuildContext context, _) {
        final rel = updater.latestRelease;
        final hasUpdate = updater.hasUpdate;
        final asset = rel?.assetForCurrentPlatform;

        return Dialog(
          backgroundColor: Colors.white,
          surfaceTintColor: Colors.white,
          shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(18)),
          child: ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 420),
            child: Padding(
              padding: const EdgeInsets.fromLTRB(22, 18, 22, 20),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.start,
                children: <Widget>[
                  Row(
                    children: <Widget>[
                      Container(
                        width: 34,
                        height: 34,
                        decoration: BoxDecoration(
                          color: const Color(0xFFECFDF5),
                          shape: BoxShape.circle,
                          border: Border.all(color: const Color(0xFFBBF7D0)),
                        ),
                        child: Center(
                          child: Container(
                            width: 20,
                            height: 20,
                            decoration: BoxDecoration(
                              shape: BoxShape.circle,
                              border: Border.all(color: const Color(0xFF22C55E), width: 1.8),
                            ),
                            child: const Icon(
                              Icons.arrow_upward_rounded,
                              size: 12.5,
                              color: Color(0xFF22C55E),
                            ),
                          ),
                        ),
                      ),
                      const SizedBox(width: 10),
                      Expanded(
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: <Widget>[
                            const Text(
                              '在线升级',
                              style: TextStyle(
                                fontSize: 15.5,
                                fontWeight: FontWeight.w700,
                                color: Color(0xFF0F172A),
                              ),
                            ),
                            Text(
                              '当前版本 $kAppVersionLabel',
                              style: const TextStyle(fontSize: 12, color: Color(0xFF64748B)),
                            ),
                          ],
                        ),
                      ),
                      IconButton(
                        visualDensity: VisualDensity.compact,
                        icon: const Icon(Icons.close_rounded, size: 18),
                        onPressed: updater.downloading || updater.installing
                            ? null
                            : () => Navigator.of(context).pop(),
                      ),
                    ],
                  ),
                  const SizedBox(height: 14),
                  Container(
                    width: double.infinity,
                    padding: const EdgeInsets.all(14),
                    decoration: BoxDecoration(
                      color: const Color(0xFFF8FAFC),
                      borderRadius: BorderRadius.circular(12),
                      border: Border.all(color: const Color(0xFFE2E8F0)),
                    ),
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: <Widget>[
                        Row(
                          children: <Widget>[
                            Icon(
                              hasUpdate
                                  ? Icons.new_releases_rounded
                                  : Icons.check_circle_outline_rounded,
                              size: 18,
                              color: hasUpdate
                                  ? const Color(0xFF16A34A)
                                  : const Color(0xFF1677FF),
                            ),
                            const SizedBox(width: 8),
                            Expanded(
                              child: Text(
                                updater.statusText,
                                style: const TextStyle(
                                  fontSize: 13.5,
                                  fontWeight: FontWeight.w600,
                                  color: Color(0xFF0F172A),
                                ),
                              ),
                            ),
                          ],
                        ),
                        if (rel != null && rel.notes.trim().isNotEmpty) ...<Widget>[
                          const SizedBox(height: 10),
                          ConstrainedBox(
                            constraints: const BoxConstraints(maxHeight: 140),
                            child: SingleChildScrollView(
                              child: Text(
                                rel.notes.trim(),
                                style: const TextStyle(
                                  fontSize: 12,
                                  height: 1.45,
                                  color: Color(0xFF475569),
                                ),
                              ),
                            ),
                          ),
                        ],
                        if (asset != null && hasUpdate) ...<Widget>[
                          const SizedBox(height: 8),
                          Text(
                            '安装包：${asset.name} (${_formatBytes(asset.size)})',
                            style: const TextStyle(fontSize: 11.5, color: Color(0xFF64748B)),
                          ),
                        ],
                      ],
                    ),
                  ),
                  if (updater.downloading || updater.installing) ...<Widget>[
                    const SizedBox(height: 14),
                    ClipRRect(
                      borderRadius: BorderRadius.circular(6),
                      child: LinearProgressIndicator(
                        minHeight: 7,
                        value: updater.installing
                            ? null
                            : (updater.downloadProgress > 0 ? updater.downloadProgress : null),
                        color: const Color(0xFF22C55E),
                        backgroundColor: const Color(0xFFE2E8F0),
                      ),
                    ),
                    const SizedBox(height: 6),
                    Text(
                      updater.installing
                          ? '正在替换升级包并保持系统权限配置...'
                          : '${(updater.downloadProgress * 100).toStringAsFixed(0)}% · '
                              '${_formatBytes(updater.downloadedBytes)} / ${_formatBytes(updater.totalBytes)}',
                      style: const TextStyle(fontSize: 11.5, color: Color(0xFF475569)),
                    ),
                  ],
                  if (updater.error != null) ...<Widget>[
                    const SizedBox(height: 10),
                    Text(
                      updater.error!,
                      style: const TextStyle(fontSize: 12, color: Color(0xFFDC2626)),
                    ),
                  ],
                  const SizedBox(height: 16),
                  Row(
                    children: <Widget>[
                      OutlinedButton.icon(
                        onPressed: updater.busy
                            ? null
                            : () => unawaited(updater.checkForUpdates(forceRefresh: true)),
                        icon: const Icon(Icons.refresh_rounded, size: 15),
                        label: const Text('重新检查'),
                      ),
                      const Spacer(),
                      if (hasUpdate && asset != null)
                        FilledButton.icon(
                          style: FilledButton.styleFrom(
                            backgroundColor: const Color(0xFF16A34A),
                            shape: RoundedRectangleBorder(
                              borderRadius: BorderRadius.circular(10),
                            ),
                          ),
                          onPressed: updater.busy
                              ? null
                              : () => unawaited(
                                    updater.downloadAndInstallUpdate(
                                      onBeforeExit: onBeforeExit,
                                    ),
                                  ),
                          icon: const Icon(Icons.arrow_upward_rounded, size: 16),
                          label: Text(
                            updater.downloading
                                ? '下载中...'
                                : (updater.installing ? '升级中...' : '立即升级'),
                          ),
                        )
                      else
                        FilledButton(
                          style: FilledButton.styleFrom(
                            backgroundColor: const Color(0xFF1677FF),
                            shape: RoundedRectangleBorder(
                              borderRadius: BorderRadius.circular(10),
                            ),
                          ),
                          onPressed: () => Navigator.of(context).pop(),
                          child: const Text('知道了'),
                        ),
                    ],
                  ),
                ],
              ),
            ),
          ),
        );
      },
    );
  }
}
