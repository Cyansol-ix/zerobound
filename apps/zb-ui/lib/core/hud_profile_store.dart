import 'dart:convert';
import 'dart:io' show Directory, File, pid;

import 'package:path/path.dart' as p;

import 'hud_models.dart';
import 'viewer_prefs.dart';

/// Immutable snapshot of all locally persisted game HUD layout profiles and the active selection.
class HudProfileLibrary {
  const HudProfileLibrary({
    required this.activeProfileId,
    required this.profiles,
  });

  final String activeProfileId;
  final List<HudLayoutProfile> profiles;

  /// Resolves the active profile, falling back cleanly to the first available entry.
  HudLayoutProfile get activeProfile {
    for (final profile in profiles) {
      if (profile.profileId == activeProfileId) {
        return profile;
      }
    }
    return profiles.isNotEmpty ? profiles.first : HudLayoutProfile.presetFpsShooter();
  }

  HudLayoutProfile? findById(String profileId) {
    for (final profile in profiles) {
      if (profile.profileId == profileId) {
        return profile;
      }
    }
    return null;
  }

  HudProfileLibrary copyWith({
    String? activeProfileId,
    List<HudLayoutProfile>? profiles,
  }) {
    return HudProfileLibrary(
      activeProfileId: activeProfileId ?? this.activeProfileId,
      profiles: profiles ?? this.profiles,
    );
  }
}

/// Persistent multi-profile store for programmable game virtual HUD layouts.
///
/// Persists to `${ViewerPrefs.resolveAppDataDir()}/hud_profiles.json` using atomic temp-file
/// replacement. Gracefully falls back to an in-memory store when the app data directory is
/// unavailable or read-only (such as sandboxed widget/unit tests).
class HudProfileStore {
  HudProfileStore({String? storageDirOverride}) : _storageDirOverride = storageDirOverride;

  /// Default application-wide store instance.
  static final HudProfileStore instance = HudProfileStore();

  static const int schemaVersion = 1;
  static const String fileName = 'hud_profiles.json';
  static const int maxSavedProfiles = 32;

  final String? _storageDirOverride;
  HudProfileLibrary? _memoryCache;

  /// Default initial library containing the three factory presets (FPS / MOBA / Action RPG).
  static HudProfileLibrary defaultLibrary() {
    final presets = HudLayoutProfile.builtInPresets();
    return HudProfileLibrary(
      activeProfileId: presets.first.profileId,
      profiles: List<HudLayoutProfile>.unmodifiable(presets),
    );
  }

  /// Resolves the storage file path, or `null` when no writable directory can be determined.
  File? resolveStoreFile() {
    try {
      final base = _storageDirOverride ?? ViewerPrefs.resolveAppDataDir();
      if (base == null || base.trim().isEmpty) return null;
      return File(p.join(base.trim(), fileName));
    } on Object {
      return null;
    }
  }

  /// Synchronously loads the persisted HUD profile library.
  ///
  /// On first launch, missing file, or corrupted JSON, initializes and returns the 3 built-in
  /// presets (`FPS` / `MOBA` / `Action RPG`).
  HudProfileLibrary loadSync() {
    final file = resolveStoreFile();
    if (file != null) {
      try {
        if (file.existsSync()) {
          final parsed = _parseLibraryJson(file.readAsStringSync());
          _memoryCache = parsed;
          return parsed;
        }
      } on Object {
        // Fall through to in-memory cache or default built-in presets on corrupt disk data.
      }
    }
    if (_memoryCache != null && _memoryCache!.profiles.isNotEmpty) {
      return _memoryCache!;
    }
    final defaults = defaultLibrary();
    _memoryCache = defaults;
    // Best-effort seed on first launch so future runs find the persisted file.
    _writeBestEffortSync(defaults);
    return defaults;
  }

  /// Asynchronous wrapper around `loadSync()`.
  Future<HudProfileLibrary> load() async => loadSync();

  /// Validates every profile (including 64 KiB JSON cap & 64-control limit) and persists the
  /// entire library atomically.
  HudProfileLibrary saveSync(List<HudLayoutProfile> profiles, String activeProfileId) {
    final normalized = _validateAndNormalize(profiles, activeProfileId);
    _memoryCache = normalized;
    _writeBestEffortSync(normalized);
    return normalized;
  }

  /// Asynchronous wrapper around `saveSync()`.
  Future<HudProfileLibrary> save(
    List<HudLayoutProfile> profiles,
    String activeProfileId,
  ) async {
    return saveSync(profiles, activeProfileId);
  }

  /// Inserts or replaces a profile by `profileId`, validates it, and persists the library.
  HudProfileLibrary upsertProfile(
    HudLayoutProfile profile, {
    bool activate = false,
  }) {
    _validateSingleProfile(profile);
    final current = loadSync();
    final next = List<HudLayoutProfile>.of(current.profiles);
    final idx = next.indexWhere((HudLayoutProfile item) => item.profileId == profile.profileId);
    if (idx >= 0) {
      next[idx] = profile;
    } else {
      if (next.length >= maxSavedProfiles) {
        throw const HudValidationException(
          '已达到方案数量上限 ($maxSavedProfiles 套)，请先删除不需要的方案',
        );
      }
      next.add(profile);
    }
    final nextActive = activate ? profile.profileId : current.activeProfileId;
    return saveSync(next, nextActive);
  }

  /// Deletes a profile by `profileId`. Always retains at least 1 profile in the library.
  HudProfileLibrary deleteProfile(String profileId) {
    final current = loadSync();
    if (current.profiles.length <= 1) {
      throw const HudValidationException('至少需要保留 1 套 HUD 方案，无法删除最后一套方案');
    }
    final next = current.profiles
        .where((HudLayoutProfile item) => item.profileId != profileId)
        .toList();
    if (next.length == current.profiles.length) {
      return current;
    }
    final nextActive = current.activeProfileId == profileId
        ? next.first.profileId
        : current.activeProfileId;
    return saveSync(next, nextActive);
  }

  /// Duplicates an existing profile with a new unique `profileId` and optional custom name.
  HudProfileLibrary duplicateProfile(
    String sourceProfileId, {
    String? newName,
    bool activate = true,
  }) {
    final current = loadSync();
    if (current.profiles.length >= maxSavedProfiles) {
      throw const HudValidationException(
        '已达到方案数量上限 ($maxSavedProfiles 套)，请先删除不需要的方案',
      );
    }
    final source = current.findById(sourceProfileId);
    if (source == null) {
      throw HudValidationException('未找到要复制的 HUD 方案: $sourceProfileId');
    }
    final resolvedName = _sanitizeProfileName(
      newName != null && newName.trim().isNotEmpty ? newName : '${source.name} (副本)',
    );
    final newId = HudLayoutProfile.generateUniqueProfileId(
      resolvedName,
      existingIds: current.profiles.map((HudLayoutProfile item) => item.profileId),
    );
    final copy = source.copyWith(profileId: newId, name: resolvedName);
    _validateSingleProfile(copy);
    final next = <HudLayoutProfile>[...current.profiles, copy];
    return saveSync(next, activate ? copy.profileId : current.activeProfileId);
  }

  /// Renames an existing profile in place while preserving its stable `profileId`.
  HudProfileLibrary renameProfile(String profileId, String newName) {
    final trimmed = _sanitizeProfileName(newName);
    final current = loadSync();
    final idx = current.profiles.indexWhere((HudLayoutProfile item) => item.profileId == profileId);
    if (idx < 0) {
      throw HudValidationException('未找到要重命名的 HUD 方案: $profileId');
    }
    final updated = current.profiles[idx].copyWith(name: trimmed);
    _validateSingleProfile(updated);
    final next = List<HudLayoutProfile>.of(current.profiles);
    next[idx] = updated;
    return saveSync(next, current.activeProfileId);
  }

  /// Updates the active profile ID if present in the library and persists.
  HudProfileLibrary setActiveProfileId(String profileId) {
    final current = loadSync();
    if (current.findById(profileId) == null) {
      throw HudValidationException('目标 HUD 方案不存在: $profileId');
    }
    return saveSync(current.profiles, profileId);
  }

  /// Restores the three built-in presets (`FPS` / `MOBA` / `Action RPG`) to factory defaults.
  ///
  /// When [keepCustomProfiles] is `true`, user-created custom profiles are preserved after the
  /// three built-in presets. When `false`, the entire library resets to the 3 factory presets.
  HudProfileLibrary resetBuiltInPresets({bool keepCustomProfiles = true}) {
    final current = loadSync();
    final builtIns = HudLayoutProfile.builtInPresets();
    final List<HudLayoutProfile> next;
    if (keepCustomProfiles) {
      final customs = current.profiles
          .where((HudLayoutProfile item) => !HudLayoutProfile.builtInPresetIds.contains(item.profileId))
          .toList();
      next = <HudLayoutProfile>[...builtIns, ...customs];
    } else {
      next = builtIns;
    }
    final stillExists = next.any((HudLayoutProfile item) => item.profileId == current.activeProfileId);
    final nextActive = stillExists ? current.activeProfileId : builtIns.first.profileId;
    return saveSync(next, nextActive);
  }

  /// Imports a single validated profile JSON (`<= 64 KiB`) into the store.
  ///
  /// If a profile with the same `profileId` already exists and [overwriteSameId] is `false`, a
  /// fresh unique `profileId` is assigned so existing profiles are not clobbered unexpectedly.
  HudProfileLibrary importProfileJson(
    String rawJson, {
    bool activate = true,
    bool overwriteSameId = false,
  }) {
    final imported = HudLayoutProfile.fromJsonString(rawJson);
    final current = loadSync();
    final exists = current.findById(imported.profileId) != null;
    final HudLayoutProfile toStore;
    if (exists && !overwriteSameId) {
      final freshId = HudLayoutProfile.generateUniqueProfileId(
        imported.name,
        existingIds: current.profiles.map((HudLayoutProfile item) => item.profileId),
      );
      toStore = imported.copyWith(profileId: freshId);
    } else {
      toStore = imported;
    }
    return upsertProfile(toStore, activate: activate);
  }

  /// Exports a stored profile as pretty-printed JSON (`<= 64 KiB`).
  String exportProfileJson(String profileId) {
    final current = loadSync();
    final target = current.findById(profileId);
    if (target == null) {
      throw HudValidationException('未找到要导出的 HUD 方案: $profileId');
    }
    return target.toJsonString();
  }

  /// Static convenience wrappers delegating to [instance].
  static HudProfileLibrary loadDefaultSync() => instance.loadSync();

  static HudProfileLibrary saveDefaultSync(
    List<HudLayoutProfile> profiles,
    String activeProfileId,
  ) =>
      instance.saveSync(profiles, activeProfileId);

  HudProfileLibrary _parseLibraryJson(String raw) {
    final decoded = jsonDecode(raw);
    if (decoded is! Map<Object?, Object?>) {
      throw const HudValidationException('hud_profiles.json root must be a JSON object');
    }
    final activeRaw = decoded['active_profile_id'] ?? decoded['activeProfileId'];
    final activeId = activeRaw is String ? activeRaw.trim() : '';
    final rawProfiles = decoded['profiles'];
    if (rawProfiles is! List<Object?> || rawProfiles.isEmpty) {
      return defaultLibrary();
    }

    final parsed = <HudLayoutProfile>[];
    final seenIds = <String>{};
    for (final entry in rawProfiles) {
      try {
        var profile = HudLayoutProfile.fromJson(entry);
        if (seenIds.contains(profile.profileId)) {
          final freshId = HudLayoutProfile.generateUniqueProfileId(
            profile.name,
            existingIds: seenIds,
          );
          profile = profile.copyWith(profileId: freshId);
        }
        _validateSingleProfile(profile);
        seenIds.add(profile.profileId);
        parsed.add(profile);
        if (parsed.length >= maxSavedProfiles) break;
      } on Object {
        // Skip individual corrupted entries rather than losing all valid user profiles.
      }
    }

    if (parsed.isEmpty) {
      return defaultLibrary();
    }
    final resolvedActive = seenIds.contains(activeId) ? activeId : parsed.first.profileId;
    return HudProfileLibrary(
      activeProfileId: resolvedActive,
      profiles: List<HudLayoutProfile>.unmodifiable(parsed),
    );
  }

  HudProfileLibrary _validateAndNormalize(
    List<HudLayoutProfile> profiles,
    String activeProfileId,
  ) {
    if (profiles.isEmpty) {
      throw const HudValidationException('HUD 方案列表不能为空（至少保留 1 套方案）');
    }
    if (profiles.length > maxSavedProfiles) {
      throw const HudValidationException('HUD 方案数量超过上限 ($maxSavedProfiles 套)');
    }
    final seenIds = <String>{};
    final validated = <HudLayoutProfile>[];
    for (final profile in profiles) {
      _validateSingleProfile(profile);
      if (!seenIds.add(profile.profileId)) {
        throw HudValidationException('存在重复的 HUD 方案 ID: "${profile.profileId}"');
      }
      validated.add(profile);
    }
    final resolvedActive =
        seenIds.contains(activeProfileId) ? activeProfileId : validated.first.profileId;
    return HudProfileLibrary(
      activeProfileId: resolvedActive,
      profiles: List<HudLayoutProfile>.unmodifiable(validated),
    );
  }

  void _validateSingleProfile(HudLayoutProfile profile) {
    profile.validate();
    // Enforce the 64 KiB serialized JSON schema budget per profile.
    profile.toJsonString();
  }

  String _sanitizeProfileName(String raw) {
    final trimmed = raw.trim();
    if (trimmed.isEmpty) {
      throw const HudValidationException('方案名称不能为空');
    }
    if (utf8.encode(trimmed).length > 128) {
      throw const HudValidationException('方案名称过长（上限 128 字节）');
    }
    return trimmed;
  }

  void _writeBestEffortSync(HudProfileLibrary library) {
    try {
      final file = resolveStoreFile();
      if (file == null) return;
      final dir = Directory(file.parent.path);
      if (!dir.existsSync()) {
        dir.createSync(recursive: true);
      }
      final payload = <String, Object?>{
        'schema_version': schemaVersion,
        'active_profile_id': library.activeProfileId,
        'profiles': library.profiles.map((HudLayoutProfile prof) => prof.toJson()).toList(),
      };
      final encoded = const JsonEncoder.withIndent('  ').convert(payload);
      final tmp = File('${file.path}.tmp.$pid.${DateTime.now().microsecondsSinceEpoch}');
      try {
        tmp.writeAsStringSync(encoded, flush: true);
        tmp.renameSync(file.path);
      } on Object {
        try {
          if (tmp.existsSync()) tmp.deleteSync();
        } on Object {
          // Best-effort temp cleanup.
        }
        rethrow;
      }
    } on Object {
      // Non-fatal in read-only sandboxes or headless tests; in-memory cache remains authoritative.
    }
  }
}
