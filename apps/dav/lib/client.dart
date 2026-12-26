import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'package:flutter/foundation.dart';
import 'updates.dart';
import 'desktop_preferences.dart';
import 'language.dart';
import 'file_manager.dart';

typedef Json = Map<String, dynamic>;

class AuthorizationExpired extends StateError {
  AuthorizationExpired(super.message);
}

enum TransferPhase { running, completed, failed }

class Transfer {
  Transfer(this.id, this.operation, this.args);
  final int id;
  final String operation;
  final Json args;
  int done = 0;
  int total = 0;
  TransferPhase phase = TransferPhase.running;
  String get state => switch (phase) {
    TransferPhase.running => tr('传输中'),
    TransferPhase.completed => tr('已完成'),
    TransferPhase.failed => tr('未完成'),
  };
  String? error;
  String get name => (args['path'] as String).split('/').last;
}

class StorageClient extends ChangeNotifier {
  StorageClient() {
    updates.addListener(notifyListeners);
  }
  final updates = UpdateChecker();
  final preferences = DesktopPreferences();
  bool get autoMountOnConnect => preferences.autoMountOnConnect;
  bool get restoreConnectionsOnStartup =>
      preferences.restoreConnectionsOnStartup;

  Future<void> setRestoreConnectionsOnStartup(bool enabled) async {
    error = null;
    try {
      await preferences.setRestoreConnectionsOnStartup(enabled);
    } catch (e) {
      error = tr('无法保存桌面设置：{arg0}', [e]);
    }
    notifyListeners();
  }

  Future<void> setLanguage(String value) async {
    try {
      await preferences.setLanguage(value);
      desktopLocale.value = value;
    } catch (e) {
      error = tr('无法保存桌面设置：{arg0}', [e]);
    }
    notifyListeners();
  }

  Future<void> setAutoMountOnConnect(bool enabled) async {
    error = null;
    try {
      await preferences.setAutoMountOnConnect(enabled);
    } catch (e) {
      error = tr('无法保存桌面设置：{arg0}', [e]);
      notifyListeners();
      return;
    }
    notifyListeners();
    if (enabled && connected && canMount && !mounted && !busy) {
      await mountToggle();
    }
  }

  Process? _process;
  final Map<int, Completer<Json>> _pending = {};
  final List<Transfer> transfers = [];
  List<Json> profiles = [];
  List<Json> providers = [];
  List<Json> entries = [];
  final Map<String, Json> quotas = {};
  final Map<String, DateTime> _quotaChecked = {};
  final Map<String, dynamic> _quotaVersions = {};
  final Map<String, Future<void>> _quotaRequests = {};
  final Map<String, Json> _views = {};
  Json status = {};
  String? selected;
  String path = '/';
  final Map<String, String> connectionErrors = {};
  final Set<String> needsAuthorization = {};

  void _recordConnectionError(String id, Object error) {
    connectionErrors[id] = error.toString().replaceFirst('Bad state: ', '');
    if (error is AuthorizationExpired) {
      needsAuthorization.add(id);
    } else {
      needsAuthorization.remove(id);
    }
  }

  String? _error;
  String? _pollError;
  String? get error => _error ?? _pollError;
  set error(String? value) {
    _error = value;
    if (value == null) _pollError = null;
  }

  String activity = '';
  bool _busy = false;
  final Set<int> _engineOperations = {};
  bool get busy => _busy || _engineOperations.isNotEmpty;
  set busy(bool value) => _busy = value;
  Future<void>? _statusRefresh;
  Future<void>? _polling;
  Future<bool>? _shutdown;
  Future<void>? _startupRestore;
  bool _restoringStartup = false;
  bool _disposed = false;
  DateTime? _directoryChecked;
  bool _directoryStale = true;
  bool available = false;
  bool quitting = false;
  int _id = 0;
  int _browseGeneration = 0;
  int _selectionEpoch = 0;
  String? _selectingProfile;
  int? _directoryRequest;
  int? activeId;
  bool _showFiles = false;
  bool _showQuota = false;
  bool _viewVisible = false;
  bool get viewVisible => _viewVisible;
  int _visibilityEpoch = 0;
  int get visibilityEpoch => _visibilityEpoch;
  int _statusVersion = 0;

  void setView({
    required bool visible,
    bool files = false,
    bool quota = false,
  }) {
    if (_viewVisible != visible) _visibilityEpoch++;
    _viewVisible = visible;
    _showFiles = visible && files;
    _showQuota = visible && quota;
  }

  Future<void> refreshView({
    bool forceDirectory = false,
    bool forceQuota = false,
  }) async {
    // The next status result selects eligible accounts and coalesces pending quota reads.
    if (forceQuota && _showQuota) _quotaChecked.clear();
    if (_showFiles) {
      await pollNow(forceDirectory: forceDirectory);
      return;
    }
    if (busy || !available || quitting || _disposed) return;
    try {
      await refreshStatus();
    } catch (_) {
      // refreshStatus records the display error and notifies the view.
    }
  }

  bool get connected => status['connected'] == true;
  bool isProfileConnected(String id) => status['multi_connection'] == true
      ? ((status['connections'] as List?) ?? []).any((p) => p['id'] == id)
      : connected && status['profile'] == id;
  List<Json> get connectedProfiles =>
      profiles.where((p) => isProfileConnected(p['id'] as String)).toList();
  Iterable<Transfer> get runningTransfers =>
      transfers.where((t) => t.phase == TransferPhase.running);
  Json get sharing => (status['sharing'] as Json?) ?? {};
  bool get hosting => sharing['running'] == true;
  bool get syncError =>
      status['overall']?['error'] == true ||
      status['backup_failed'] == true ||
      status['backup']?['state'] == 'error' ||
      (status['cache']?['deletes_rejected'] as num? ?? 0) > 0;
  bool get paused => status['paused'] == true;
  List<Json> get syncActivity => [
    if (status['overall'] is Map)
      ...((status['overall']?['active'] as List?) ?? [])
    else ...[
      ...((status['backup']?['active'] as List?) ?? []),
      ...((status['mount_activity']?['active'] as List?) ?? []),
    ],
  ].map((v) => Map<String, dynamic>.from(v as Map)).toList();
  bool get syncing =>
      status['overall']?['syncing'] == true ||
      busy ||
      runningTransfers.isNotEmpty ||
      syncActivity.isNotEmpty ||
      (status['backup']?['state'] == 'scanning' ||
          status['backup']?['state'] == 'starting') ||
      (status['cache']?['pending'] as num? ?? 0) > 0;
  Future<void> pauseToggle() =>
      action(paused ? tr('恢复同步') : tr('暂停同步'), () async {
        status = await request('pause', {'paused': !paused});
      });
  Future<void> signOut(String id) => action(tr('退出登录'), () async {
    await request('sign_out', {'id': id});
    if (id == selected) {
      _browseGeneration++;
      entries = [];
      status = {};
    }
    await loadProfiles();
    await refreshStatus();
  });
  bool get canMount => status['capabilities']?['mount'] == true;
  bool get mountSupported => status['mount_support']?['supported'] == true;
  bool get readOnlyMount => status['mount_support']?['readonly'] == true;
  bool get mountDriverMissing =>
      status['mount_support']?['driver_installed'] == false;
  Json get nativeItemCapabilities => Map<String, dynamic>.from(
    status['local_files']?['item_status'] as Map? ?? {},
  );
  bool get canInspectNativeItems =>
      nativeItemCapabilities['schema_version'] == 1 &&
      nativeItemCapabilities['supported'] == true &&
      nativeItemCapabilities['scope'] == 'generated_fixture_only';
  Future<Json> nativeItems(String op, [String? id, bool? offline]) async {
    if (!canInspectNativeItems ||
        !const [
          'local_items',
          'local_read',
          'local_dehydrate',
          'local_pin',
          'local_unpin',
          'local_offline',
          'local_reconnect',
        ].contains(op) ||
        (const ['local_pin', 'local_unpin'].contains(op) &&
            nativeItemCapabilities['pin'] != true) ||
        (op == 'local_offline' &&
            (nativeItemCapabilities['offline_test'] != true ||
                offline == null)) ||
        (op == 'local_reconnect' &&
            nativeItemCapabilities['reconnect'] != true) ||
        (op == 'local_read' && nativeItemCapabilities['read'] != true) ||
        (op == 'local_dehydrate' &&
            nativeItemCapabilities['native_copy_dehydrate'] != true)) {
      throw StateError(tr('本机文件能力不可用'));
    }
    final result = await request(op, {
      'schema_version': 1,
      'id': ?id,
      'offline': ?offline,
    });
    if (result['schema_version'] != 1 ||
        result['scope'] != 'generated_fixture_only' ||
        result['items'] is! List) {
      throw StateError(tr('本机文件状态版本不兼容'));
    }
    return result;
  }

  bool get canPreflightLocalFile =>
      status['local_files']?['schema_version'] == 1 &&
      status['local_files']?['metadata_preflight'] == true;
  Future<Json> preflightLocalFile(String source, String kind) async {
    if (!canPreflightLocalFile) {
      throw StateError(tr('当前引擎不支持本地文件预检'));
    }
    final result = await request('local_preflight', {
      'schema_version': 1,
      'source_path': source,
      'source_kind': kind,
    });
    if (result['schema_version'] != 1 ||
        result['approval_required'] != true ||
        result['content_read'] != false ||
        result['hydration_requested'] != false ||
        result['import_performed'] != false) {
      throw StateError(tr('本地预检响应不兼容，请更新引擎与界面'));
    }
    return result;
  }

  List<Json> get mounts {
    final rows = status['mounts'];
    if (rows is List) {
      return rows
          .whereType<Map>()
          .map((v) => Map<String, dynamic>.from(v))
          .where(
            (v) => profiles.any(
              (p) => p['id'] == v['profile'] && p['revision'] == v['revision'],
            ),
          )
          .toList();
    }
    final p = profiles.where((p) => p['id'] == status['profile']).firstOrNull;
    return status['mounted'] == true && p != null
        ? [
            {
              'profile': p['id'],
              'revision': p['revision'],
              'name': p['name'],
              'path': p['mount_path'],
              'failed': status['mount_failed'] == true,
            },
          ]
        : [];
  }

  Json? mountForProfile(String id) =>
      mounts.where((m) => m['profile'] == id).firstOrNull;
  bool isProfileMounted(String id) => mountForProfile(id) != null;
  bool canMountProfile(String id) =>
      mountSupported && !mountDriverMissing && isProfileConnected(id);
  bool get mounted => status['mounted'] == true;
  Json? get profile => profiles.where((p) => p['id'] == selected).firstOrNull;
  bool capability(String key) =>
      connected && status['capabilities']?[key] == true;
  bool get canUpload =>
      capability('upload') &&
      (capability('conditional_upload') || capability('manual_upload'));
  bool get canMkdir => capability('mkdir');
  bool get canRename => capability('rename');
  bool get canDelete => capability('delete');
  bool get canBackup => connected
      ? capability('backup')
      : profile?['capabilities']?['backup'] == true;
  bool get writable => canUpload || canMkdir || canRename || canDelete;
  String get providerLabel =>
      tr(profile?['provider_label'] as String? ?? 'TwoDrive');
  String get accountLabel => tr(profile?['account_label'] as String? ?? '账号');
  String get account => connected
      ? (status['account_name'] as String? ??
            profile?['account_name'] as String? ??
            tr('账号名称暂不可用'))
      : tr('未登录');
  String get trayTitle {
    final connection = connected ? ' · $providerLabel · $account' : '';
    final host = hosting
        ? tr(' · 正在共享 {arg0}', [sharing['settings']?['name'] ?? ''])
        : '';
    return 'TwoDrive$connection$host${!connected && !hosting ? tr(' · 未连接') : ''}';
  }

  String get trayState => error != null || syncError
      ? 'error'
      : proxyFallback || status['overall']?['route_fallback'] == true
      ? 'warning'
      : paused
      ? 'paused'
      : syncing
      ? 'syncing'
      : connected || hosting
      ? 'connected'
      : 'offline';
  Json get target => {
    'profile': selected,
    'revision': profile?['revision'] ?? '',
  };
  bool get proxyFallback => connected && status['route_fallback'] == true;
  void requireProfile(Json args) {
    final id = args['profile'] as String? ?? selected;
    final owner = profiles.where((p) => p['id'] == id).firstOrNull;
    if (id == null || !isProfileConnected(id)) {
      throw StateError(tr('文件操作所属连接已改变，请刷新后重试'));
    }
    if (args['revision'] != null && args['revision'] != owner?['revision']) {
      throw StateError(tr('连接配置已更新，请刷新后重新选择文件'));
    }
  }

  Future<void> start(
    String engine,
    String state,
    String peer,
    String launcher, {
    bool server = false,
    String? nativeFixtureRoot,
  }) async {
    try {
      await preferences.load(File('$state/desktop-settings.json'));
      desktopLocale.value = preferences.language;
      final p = await Process.start(engine, [
        if (server) '--tdlink-server',
        '--state',
        state,
        '--peer-bin',
        peer,
        '--launcher',
        launcher,
        if (nativeFixtureRoot != null) ...[
          '--native-local-fixture-root',
          nativeFixtureRoot,
        ],
      ]);
      _process = p;
      Timer? drainTimer;
      void disconnected(String message) {
        drainTimer?.cancel();
        if (_disposed || !identical(_process, p) || !available) return;
        if (quitting && _pending.isEmpty) {
          // The final reply was consumed. A closed pipe cannot revoke it.
          available = false;
          return;
        }
        fail(message);
      }

      p.stdout
          .transform(utf8.decoder)
          .transform(const LineSplitter())
          .listen(
            (line) {
              if (_disposed || !identical(_process, p)) return;
              try {
                accept(jsonDecode(line) as Json);
              } catch (_) {
                fail(tr('引擎返回无效数据'));
              }
            },
            onError: (_) => disconnected(tr('引擎通信中断')),
            // exitCode can resolve before the final stdout frames are delivered.
            // EOF is definitive even while a quit request is still pending.
            onDone: () => disconnected(tr('引擎通信中断')),
          );
      // Keep stderr drained without exposing private configuration in the UI.
      p.stderr.drain<void>();
      unawaited(
        p.exitCode.then((code) {
          if (_disposed || !identical(_process, p) || !available) return;
          void exited() =>
              disconnected(tr('本地引擎已退出（{arg0}）。请重新启动客户端。', [code]));
          if (quitting) {
            // A descendant can keep stdout open indefinitely. Only after
            // engine exit, allow a short interval to drain a final reply.
            drainTimer = Timer(const Duration(seconds: 1), exited);
          } else {
            exited();
          }
        }),
      );
      available = true;
      if (server) {
        await refreshStatus();
        return;
      }
      // Operation notifications are opt-in. Older engines still support
      // the explicit reads made when a view opens or an action completes.
      try {
        await request('subscribe', {'operations': true});
      } on StateError {
        // No subscription operation in earlier engine versions.
      }
      await loadProfiles();
      await refreshStatus();
      final version = status['version'];
      if (version is String) {
        unawaited(
          updates.start(
            version,
            File('$state/update-settings.json'),
            managed: File(
              '${File(engine).parent.path}/distribution-msix',
            ).existsSync(),
          ),
        );
      }
    } catch (e) {
      fail(tr('无法启动本地引擎：{arg0}', [e]));
    }
  }

  @visibleForTesting
  void accept(Json message) {
    if (_disposed) return;
    final id = message['id'] as int;
    if (id > _id) _id = id;
    if (message['event'] == 'operation') {
      if (message['op'] == 'upload' || message['op'] == 'download') {
        if (message['running'] != true &&
            (message['profile'] == null || message['profile'] == selected)) {
          _directoryStale = true;
        }
        notifyListeners();
        return;
      }
      if (message['running'] == true) {
        _engineOperations.add(id);
        if (!_busy) {
          activeId = id;
          activity = tr('正在处理连接或文件操作');
        }
      } else {
        _engineOperations.remove(id);
        if (!_busy && activeId == id) {
          activeId = null;
          activity = '';
        }
        if (message['configuration'] is Map) {
          _applyProfiles(
            Map<String, dynamic>.from(message['configuration'] as Map),
          );
        }
        if (message['status'] is Map) {
          _applyStatus(Map<String, dynamic>.from(message['status'] as Map));
        }
        _directoryStale = true;
        _browseGeneration++;
        if (!quitting &&
            message['op'] != 'quit' &&
            (_showFiles || message['status'] is! Map)) {
          unawaited(refreshView());
        }
      }
      notifyListeners();
      return;
    }
    if (message['event'] == 'progress') {
      final task = transfers.where((t) => t.id == id).firstOrNull;
      if (task != null) {
        task.done = message['done'] as int;
        task.total = message['total'] as int;
        notifyListeners();
      }
      return;
    }
    if (message.containsKey('event')) return;
    // A malformed final frame must still be visible to fail() until its
    // payload has been decoded and the request has actually completed.
    final reply = _pending[id];
    if (reply == null) {
      return;
    }
    if (message['ok'] == true) {
      reply.complete(Map<String, dynamic>.from(message['result'] as Map));
    } else {
      final text = message['error'] as String;
      reply.completeError(
        message['code'] == 'reauthorize'
            ? AuthorizationExpired(text)
            : StateError(text),
      );
    }
    _pending.remove(id);
  }

  @visibleForTesting
  void fail(String message) {
    available = false;
    _engineOperations.clear();
    status = {};
    entries = [];
    _views.clear();
    _selectingProfile = null;
    _selectionEpoch++;
    _browseGeneration++;
    error = message;
    for (final pending in _pending.values) {
      pending.completeError(StateError(message));
    }
    _pending.clear();
    notifyListeners();
  }

  Future<Json> request(String op, [Json args = const {}, int? requestId]) {
    if (!available || _process == null) {
      return Future.error(StateError(tr('本地引擎未运行')));
    }
    if (_pending.length >= 32 && op != 'cancel') {
      return Future.error(StateError(tr('请求正在处理中，请稍后重试')));
    }
    final id = requestId ?? ++_id;
    if (_pending.containsKey(id)) {
      return Future.error(StateError(tr('请求编号重复')));
    }
    final completer = Completer<Json>();
    _pending[id] = completer;
    try {
      _process!.stdin.writeln(jsonEncode({'id': id, 'op': op, 'args': args}));
    } catch (e) {
      _pending.remove(id);
      completer.completeError(e);
    }
    return completer.future;
  }

  int reserveRequestId() => ++_id;

  void _applyProfiles(Json result) {
    profiles = (result['profiles'] as List).cast<Json>();
    providers = ((result['providers'] as List?) ?? []).cast<Json>();
    _views.removeWhere(
      (id, view) => !profiles.any(
        (p) => p['id'] == id && p['revision'] == view['revision'],
      ),
    );
    for (final id in quotas.keys.toList()) {
      if (!profiles.any(
        (p) => p['id'] == id && p['revision'] == _quotaVersions[id],
      )) {
        quotas.remove(id);
        _quotaChecked.remove(id);
        _quotaVersions.remove(id);
      }
    }
    connectionErrors.removeWhere(
      (id, _) => !profiles.any((p) => p['id'] == id),
    );
    selected = connected
        ? status['profile'] as String?
        : result['selected'] as String?;
  }

  Future<void> loadProfiles() async {
    _applyProfiles(await request('profiles'));
    notifyListeners();
  }

  void _applyStatus(Json next) {
    _statusVersion++;
    final previous = status['profile'];
    final wasConnected = connected;
    if (wasConnected && previous is String && previous != next['profile']) {
      _views[previous] = {
        'path': path,
        'entries': entries.map((e) => Map<String, dynamic>.from(e)).toList(),
        'revision': profiles
            .where((p) => p['id'] == previous)
            .firstOrNull?['revision'],
        'checked': _directoryChecked,
        'stale': _directoryStale,
      };
    }
    status = next;
    _views.removeWhere(
      (id, view) =>
          !isProfileConnected(id) ||
          !profiles.any(
            (p) => p['id'] == id && p['revision'] == view['revision'],
          ),
    );
    if (connected) selected = status['profile'] as String? ?? selected;
    if (!connected ||
        previous != status['profile'] ||
        wasConnected != connected) {
      final view = connected ? _views[status['profile']] : null;
      entries = ((view?['entries'] as List?) ?? []).cast<Json>();
      path = view?['path'] as String? ?? '/';
      _directoryChecked = view?['checked'] as DateTime?;
      _browseGeneration++;
      _directoryStale = view?['stale'] as bool? ?? true;
    }
    _pollError = status['gateway_failed'] == true
        ? tr('配对连接已断开，请重连。')
        : status['mount_failed'] == true
        ? tr('挂载进程已退出；请卸载后重试。缓存已保留。')
        : null;
    if (_showQuota &&
        status['storage_usage'] == true &&
        available &&
        !quitting) {
      for (final profile in connectedProfiles) {
        unawaited(refreshQuota(profile['id'] as String));
      }
    }
  }

  Future<void> refreshQuota(String id, {bool force = false}) {
    if (!profiles.any((p) => p['id'] == id)) return Future.value();
    if (!available || quitting || !isProfileConnected(id)) {
      return Future.value();
    }
    final checked = _quotaChecked[id];
    if (!force &&
        checked != null &&
        DateTime.now().difference(checked) < const Duration(minutes: 5)) {
      return Future.value();
    }
    return _quotaRequests[id] ??= _readQuota(id);
  }

  Future<void> _readQuota(String id) async {
    final p = profiles.where((p) => p['id'] == id).firstOrNull;
    if (p == null) return;
    final revision = p['revision'];
    _quotaVersions[id] = revision;
    final old = quotas[id];
    quotas[id] = {...?old, 'loading': true};
    try {
      final result = await request('quota', {
        'profile': id,
        'revision': revision,
      });
      if (!_disposed &&
          profiles.any((p) => p['id'] == id && p['revision'] == revision)) {
        quotas[id] = result;
        _quotaChecked[id] = DateTime.now();
      }
    } catch (_) {
      if (!_disposed &&
          profiles.any((p) => p['id'] == id && p['revision'] == revision)) {
        quotas[id] = old?['usage'] is Map
            ? {...old!, 'loading': false, 'stale': true}
            : {'state': 'unavailable'};
        _quotaChecked[id] = DateTime.now();
      }
    } finally {
      _quotaRequests.remove(id);
      if (!_disposed) notifyListeners();
    }
  }

  // Keep the in-flight request until its reply arrives, including time spent
  // behind a long engine operation. A timer tick must never enqueue another.
  Future<void> refreshStatus() => _statusRefresh ??= _readStatus();
  Future<void> _readStatus() async {
    final epoch = _selectionEpoch;
    try {
      final next = await request('status');
      if (!_disposed && epoch == _selectionEpoch) _applyStatus(next);
    } catch (e) {
      if (epoch != _selectionEpoch) return;
      if (!_disposed) _pollError = '$e'.replaceFirst('Bad state: ', '');
      rethrow;
    } finally {
      _statusRefresh = null;
      if (!_disposed) notifyListeners();
    }
  }

  Future<void> pollNow({bool forceDirectory = false}) {
    if (forceDirectory) _directoryStale = true;
    return _polling ??= _pollOnce();
  }

  Future<void> _pollOnce() async {
    final wasShowingFiles = _showFiles;
    await Future<void>.value();
    try {
      if (busy ||
          !available ||
          quitting ||
          _disposed ||
          (wasShowingFiles && !_showFiles)) {
        return;
      }
      final previous = selected;
      final epoch = _selectionEpoch;
      await refreshStatus();
      if (_disposed || quitting || !available || epoch != _selectionEpoch) {
        return;
      }
      if (selected != previous) await loadProfiles();
      if (!busy &&
          connected &&
          available &&
          !quitting &&
          (!wasShowingFiles || _showFiles) &&
          (_directoryStale ||
              _directoryChecked == null ||
              DateTime.now().difference(_directoryChecked!) >=
                  const Duration(seconds: 15))) {
        await readDirectory(path);
      }
    } catch (e) {
      if (!_disposed && !quitting) {
        _pollError = '$e'.replaceFirst('Bad state: ', '');
        notifyListeners();
      }
    } finally {
      _polling = null;
    }
  }

  Future<void> action(String label, Future<void> Function() run) async {
    if (busy) {
      return;
    }
    final statusVersion = _statusVersion;
    busy = true;
    activity = label;
    error = null;
    notifyListeners();
    try {
      await run();
    } catch (e) {
      error = e.toString().replaceFirst('Bad state: ', '');
    } finally {
      busy = false;
      activity = '';
      activeId = null;
      notifyListeners();
      if (_showFiles || statusVersion == _statusVersion) {
        unawaited(refreshView());
      }
    }
  }

  // Optional maintenance restart: restore exactly the previously online IDs,
  // serially through this GUI-owned engine, then restore the selected account.
  Future<void> restoreConnectionsAtStartup(Iterable<String> ids) =>
      _restoreProfiles(ids.toSet());

  Future<void> connect([String? profileId]) {
    final id = profileId ?? selected;
    if (id != null && isProfileConnected(id)) {
      if (status['profile'] == id && _selectingProfile == null) {
        return Future.value();
      }
      return _selectConnected(id);
    }
    return action(tr('正在登录并连接'), () async {
      if (id == null) throw StateError(tr('请先添加连接'));
      if (connected && status['profile'] == id) return;
      _selectionEpoch++;
      _selectingProfile = null;
      _browseGeneration++;
      activeId = ++_id;
      try {
        late final Json result;
        try {
          result = await request('connect', {'id': id}, activeId);
          connectionErrors.remove(id);
          needsAuthorization.remove(id);
        } catch (e) {
          _recordConnectionError(id, e);
          return;
        }
        await refreshStatus();
        selected = id;
        if (result['entries'] is List) {
          path = '/';
          entries = (result['entries'] as List)
              .map((e) => {...e as Json, ...target})
              .toList();
        }
        _directoryStale = result['entries'] is! List;
        if (!_directoryStale) _directoryChecked = DateTime.now();
        if (autoMountOnConnect && connected && canMount && !mounted) {
          activity = tr('已连接，正在自动挂载');
          activeId = ++_id;
          notifyListeners();
          await request('mount', {
            'profile': id,
            'revision': profile?['revision'],
          }, activeId);
          await refreshStatus();
        }
        if (result['entries'] is List) {
          _directoryChecked = DateTime.now();
          _directoryStale = false;
        }
      } finally {
        await refreshStatus();
        if (connected) selected = status['profile'] as String;
        notifyListeners();
      }
    });
  }

  Future<void> _selectConnected(String id) async {
    final revision = profiles
        .where((p) => p['id'] == id)
        .firstOrNull?['revision'];
    if (revision == null || !available || quitting || _disposed) return;
    final epoch = ++_selectionEpoch;
    _selectingProfile = id;
    _browseGeneration++; // Invalidate the previous display before cancelling it.
    error = null;
    final oldRead = _directoryRequest;
    if (oldRead != null) {
      try {
        await request('cancel', {'id': oldRead});
      } catch (_) {
        /* selection reports errors */
      }
    }
    try {
      final result = await request('select', {'id': id, 'revision': revision});
      if (_disposed || quitting || epoch != _selectionEpoch) return;
      if (!profiles.any((p) => p['id'] == id && p['revision'] == revision)) {
        throw StateError(tr('连接配置已更新，请刷新后重试'));
      }
      _applyStatus(Map<String, dynamic>.from(result['status'] as Map));
    } catch (e) {
      if (!_disposed && epoch == _selectionEpoch) {
        error = '$e'.replaceFirst('Bad state: ', '');
      }
    } finally {
      if (!_disposed && epoch == _selectionEpoch) {
        _selectingProfile = null;
        notifyListeners();
        if (_showFiles) unawaited(refreshView());
      }
    }
  }

  /// When enabled, restore every authenticated account once per app process.
  /// Disconnect is session-only; startup restoration is a separate preference.
  /// The engine refuses browser login here and validates revision and binding.
  Future<void> restoreOnStartup() => _startupRestore ??=
      restoreConnectionsOnStartup ? _restoreProfiles(null) : Future.value();

  Future<void> _restoreProfiles(Set<String>? requested) =>
      action(tr('正在恢复网盘连接和挂载'), () async {
        _restoringStartup = true;
        try {
          final preferred = selected;
          final candidates = profiles
              .where(
                (p) =>
                    p['startup_ready'] == true &&
                    (requested == null || requested.contains(p['id'])),
              )
              .map((p) => Map<String, dynamic>.from(p))
              .toList();
          // Restore the previous browsing account last, retaining all others.
          final ordered = [
            ...candidates.where((p) => p['id'] != preferred),
            ...candidates.where((p) => p['id'] == preferred),
          ];
          final failures = <String>[];
          for (final p in ordered) {
            if (quitting || _disposed || !available) break;
            final id = p['id'] as String;
            final owner = {'profile': id, 'revision': p['revision']};
            try {
              activeId = reserveRequestId();
              await request('resume', {
                'id': id,
                'revision': p['revision'],
              }, activeId);
              connectionErrors.remove(id);
              needsAuthorization.remove(id);
              if (quitting || _disposed) break;
              await refreshStatus();
            } catch (e) {
              if (!quitting) {
                _recordConnectionError(id, e);
              }
              continue;
            }
            if (quitting || _disposed) break;
            if (autoMountOnConnect && mountSupported && !isProfileMounted(id)) {
              try {
                activeId = reserveRequestId();
                await request('mount', {...owner, 'startup': true}, activeId);
                if (!quitting && !_disposed) await refreshStatus();
              } catch (e) {
                if (!quitting) {
                  failures.add(
                    tr('{arg0}：自动挂载失败，{arg1}', [
                      p['name'],
                      '$e'.replaceFirst('Bad state: ', ''),
                    ]),
                  );
                }
              }
            }
          }
          if (!quitting && !_disposed) {
            await loadProfiles();
            await refreshStatus();
            if (failures.isNotEmpty) error = failures.join('\n');
          }
        } finally {
          _restoringStartup = false;
        }
      });
  Future<void> openWriteRecovery(String id) => action(tr('正在打开恢复目录'), () async {
    final result = await request('write_recovery', {'profile': id});
    final directories = result['directories'] as List;
    for (final directory in directories) {
      await openLocalDirectory(directory as String);
    }
  });
  Future<void> disconnect([String? profileId]) => action(tr('正在断开'), () async {
    final id = profileId ?? selected;
    _selectionEpoch++;
    _selectingProfile = null;
    await request('disconnect', {'id': ?id});
    if (id == selected) {
      _browseGeneration++;
      entries = [];
      path = '/';
    }
    await refreshStatus();
  });
  Future<void> browse(String target) =>
      action(tr('读取目录'), () => readDirectory(target));
  Future<void> readDirectory(String target) async {
    final generation = ++_browseGeneration;
    final identity = this.target;
    final requestId = ++_id;
    _directoryRequest = requestId;
    try {
      final result = await request('list', {
        'path': target,
        ...identity,
      }, requestId);
      if (generation != _browseGeneration ||
          !available ||
          _disposed ||
          quitting) {
        return;
      }
      _directoryChecked = DateTime.now();
      _directoryStale = false;
      path = target;
      entries = (result['entries'] as List)
          .map((e) => {...e as Json, ...identity})
          .toList();
      notifyListeners();
    } catch (_) {
      if (generation == _browseGeneration &&
          !_disposed &&
          available &&
          !quitting) {
        rethrow;
      }
    } finally {
      if (_directoryRequest == requestId) _directoryRequest = null;
    }
  }

  Future<void> mutate(String op, Json args) => action(tr('正在更新文件'), () async {
    requireProfile(args);
    await request(op, {...target, ...args});
    await readDirectory(path);
  });
  Future<void> transfer(String op, Json args) async {
    if (busy) return;
    try {
      requireProfile(args);
    } catch (e) {
      error = '$e'.replaceFirst('Bad state: ', '');
      notifyListeners();
      return;
    }
    args = {...target, ...args};
    final id = ++_id;
    final task = Transfer(id, op, args);
    transfers.insert(0, task);
    if (transfers.length > 100) {
      final old = transfers.last;
      if (old.phase != TransferPhase.running) transfers.removeLast();
    }
    notifyListeners();
    try {
      await request(op, args, id);
      task.phase = TransferPhase.completed;
      task.done = task.total;
      if (op == 'upload' && selected == args['profile'] && connected) {
        await readDirectory(path);
      }
    } catch (e) {
      task.phase = TransferPhase.failed;
      task.error = '$e'.replaceFirst('Bad state: ', '');
      if (selected == args['profile']) error = task.error;
    } finally {
      if (!_disposed) notifyListeners();
    }
  }

  Future<void> cancelTransfer(int id) =>
      request('cancel', {'id': id}).then((_) {});
  Future<void> cancel() async {
    final id = activeId ?? runningTransfers.firstOrNull?.id;
    if (id != null) {
      activity = tr('正在取消，等待当前网络读写返回');
      notifyListeners();
      await request('cancel', {'id': id});
    }
  }

  Future<void> mountToggle([String? profileId]) {
    final id = profileId ?? selected;
    final p = profiles.where((p) => p['id'] == id).firstOrNull;
    if (p == null) return Future.value();
    final op = isProfileMounted(id!) ? 'unmount' : 'mount';
    final owner = {'profile': id, 'revision': p['revision']};
    return action(op == 'unmount' ? tr('正在卸载') : tr('正在挂载'), () async {
      activeId = ++_id;
      await request(op, owner, activeId);
      await refreshStatus();
    });
  }

  Future<void> openMountFolder(
    String id, {
    Future<void> Function(String)? openDirectory,
  }) => action(tr('打开挂载'), () async {
    final mount = mountForProfile(id);
    if (mount == null || mount['failed'] == true || mount['path'] is! String) {
      throw StateError(tr('请先挂载此网盘；挂载异常时请卸载后重试'));
    }
    await (openDirectory ?? openLocalDirectory)(mount['path'] as String);
  });

  Future<String?> save(Json profile) async {
    String? id;
    await action(tr('保存连接'), () async {
      final result = await request('save_profile', profile);
      id = result['id'] as String?;
      await loadProfiles();
    });
    return id;
  }

  Future<Json?> shareAction(String op, Json args) async {
    Json? result;
    await action(
      op == 'share_start'
          ? tr('正在启动共享')
          : op == 'share_export'
          ? tr('正在导出连接文件')
          : tr('正在更新共享'),
      () async {
        activeId = ++_id;
        result = await request(op, args, activeId);
        await refreshStatus();
      },
    );
    return result;
  }

  Future<void> remove(String id) => action(tr('删除连接配置'), () async {
    await request('remove_profile', {'id': id});
    await loadProfiles();
  });
  Future<void> autostart(bool enabled) => action(tr('更新自启动设置'), () async {
    status = await request('autostart', {'enabled': enabled});
  });
  Future<void> retryDeletes() => action(tr('安排云端删除重试'), () async {
    await request('retry_deletes', {'id': status['profile'] ?? selected});
    await refreshStatus();
  });
  Future<void> clearCache() => action(tr('释放已同步缓存'), () async {
    await request('clear_cache', {'id': selected});
    await refreshStatus();
  });
  @protected
  Future<void> closeTransport() async => _process?.stdin.close();

  Future<bool> shutdown() {
    final existing = _shutdown;
    if (existing != null) return existing;
    final attempt = _shutdownOnce();
    _shutdown = attempt;
    unawaited(
      attempt.then((done) {
        if (!done) _shutdown = null;
      }),
    );
    return attempt;
  }

  Future<bool> _shutdownOnce() async {
    if ((busy && !_restoringStartup) || runningTransfers.isNotEmpty) {
      error = tr('请先完成或取消当前操作，再退出。');
      notifyListeners();
      return false;
    }
    quitting = true;
    activity = tr('正在退出，正在收尾连接…');
    notifyListeners();
    try {
      final unconfirmedEngine = available ? null : _process;
      if (available) {
        if (_restoringStartup && activeId != null) {
          await request('cancel', {'id': activeId});
        }
        await request('quit');
      }
      available = false;
      // The engine may close its pipe immediately after acknowledging quit.
      // That transport cleanup failure does not revoke the confirmed shutdown.
      try {
        await closeTransport().timeout(const Duration(seconds: 2));
      } catch (_) {}
      if (unconfirmedEngine != null) {
        // Losing the reply channel does not mean the process exited.
        // Keep the UI and its update checker alive if this retry times out.
        await unconfirmedEngine.exitCode.timeout(
          const Duration(seconds: 2),
          onTimeout: () => throw StateError(
            uiText(
              '本地引擎仍在运行，请稍后重试退出。',
              'The local engine is still running. Try quitting again shortly.',
            ),
          ),
        );
      }
      updates.dispose();
      return true;
    } catch (e) {
      quitting = false;
      activity = '';
      error = e is StateError ? e.message : '$e';
      notifyListeners();
      return false;
    }
  }

  @override
  void dispose() {
    _disposed = true;
    if (!quitting) updates.dispose();
    super.dispose();
  }
}
