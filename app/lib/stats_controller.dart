import 'l10n/app_strings.dart';
import 'l10n/sync_messages.dart';

import 'dart:async';

import 'package:flutter/foundation.dart';

import 'stats_cache.dart';
import 'stats_gateway.dart';
import 'stats/logic/period.dart';
import 'stats/logic/pricing_update.dart';
import 'stats/logic/tools.dart';
import 'stats/preferences.dart';
import 'news_controller.dart';
import 'runtime_errors.dart';
import 'update/update_check.dart';
import 'update/update_controller.dart';

class StatsHomeData {
  const StatsHomeData({
    required this.period,
    required this.summary,
    required this.days,
    required this.pairs,
    required this.matrix,
    required this.axis,
    required this.year,
    required this.yearTools,
    required this.recent,
    required this.sources,
    required this.pricing,
    required this.sidebar,
    this.previous,
    this.previousDays,
    this.previousHours,
    this.comparison,
  });
  final StatsPeriod period;
  final StatsSummary summary;
  final StatsTimeseries days, year;
  final StatsTimeseries? previousDays, previousHours;
  final StatsSummary? previous;
  final StatsComparison? comparison;
  final StatsBreakdown pairs, sidebar;
  final StatsBreakdownTotals yearTools;
  final StatsMatrix matrix;
  final PeriodAxis axis;
  final StatsSessions recent;
  final StatsSources sources;
  final StatsPricing pricing;
}

enum StatsSyncPhase { idle, running, conflict, success, error }

enum StatsSyncErrorKind { sync, status }

class StatsController extends ChangeNotifier {
  StatsController(
    StatsGateway gateway, {
    this.store,
    UiPreferences preferences = const UiPreferences(),
    this.news,
    DateTime Function()? clock,
    String Function()? systemLanguage,
    this.prefetchEnabled = true,
    this.updateRequest = requestUpdate,
    this.updateTimer = Timer.new,
    this.pricingRequest,
  }) : gateway = CachedStatsGateway(gateway, clock ?? DateTime.now),
       preferences = preferences,
       _period = preferences.defaultPeriod == 'last'
           ? preferences.period
           : StatsPeriod(preferences.defaultPeriod),
       clock = clock ?? DateTime.now,
       _systemLanguage = systemLanguage ?? _defaultLanguage;

  static String _defaultLanguage() => 'zh';
  final String Function() _systemLanguage;
  AppStrings get strings =>
      resolveStrings(preferences.language, _systemLanguage());
  String get unitSystem => preferences.unitSystemFor(strings.languageCode);
  final CachedStatsGateway gateway;
  final PreferencesStore? store;
  final DateTime Function() clock;
  final bool prefetchEnabled;
  final UpdateRequest updateRequest;
  final UpdateTimer updateTimer;
  final UpdateRequest? pricingRequest;
  late final updates = UpdateController(
    readPreferences: () => preferences,
    savePreferences: setPreferences,
    clock: clock,
    request: updateRequest,
    createTimer: updateTimer,
  )..addListener(_notify);
  late final pricingUpdates = PricingUpdateController(
    readPreferences: () => preferences,
    savePreferences: setPreferences,
    install: (text) => _priceEditor.installPriceCatalog(text),
    remove: () => _priceEditor.removePriceCatalog(),
    sync: reprice,
    clock: clock,
    request:
        pricingRequest ?? ((_, _, _) async => const UpdateResponse(503, '')),
  )..addListener(_notify);
  StatsPricingEditor get _priceEditor =>
      gateway.pricingEditor ??
      (throw UnsupportedError('Pricing editor unavailable'));

  Future<void> saveManualPrice(String text) async {
    await _priceEditor.saveManualPrice(text);
    await reprice();
  }

  Future<void> removeManualPrice(String model) async {
    await _priceEditor.removeManualPrice(model);
    await reprice();
  }

  Future<StatsHealth>? _health;
  Future<StatsHealth> health() => _health ??= gateway.health().then(
    (value) {
      updates.setCurrentVersion(value.version);
      return value;
    },
    onError: (Object error, StackTrace stack) {
      _health = null;
      Error.throwWithStackTrace(error, stack);
    },
  );
  UiPreferences preferences;
  StatsPeriod _period;
  StatsPeriod get period => _period.withWeekStart(preferences.weekStartsOn);
  final NewsController? news;
  bool _newsReady = false;
  Future<bool>? _pendingNewsSave;
  bool _newsSaveFailed = false;
  bool get savingNewsPreference => _pendingNewsSave != null;
  bool get newsPreferenceSaveFailed => _newsSaveFailed;

  void _applyNewsPreference() {
    if (news case final controller?) {
      unawaited(controller.setEnabled(_newsReady && preferences.newsEnabled));
    }
  }

  StatsHomeData? overview;
  StatsMiniUsage? miniUsage;
  DateTime? miniObservedAt;
  DateTime? miniUpdatedAt;
  bool miniMode = false, miniReadFailed = false;
  int miniRevision = 0;
  Future<void>? _miniRead;
  Timer? _miniMinuteTimer;
  bool _miniReadPending = false, _miniSyncPending = false;
  StatsSync? lastSync;
  String Function(AppStrings)? _error, _syncError;
  List<String> _warnings = const [];

  String? get error => _error?.call(strings);
  set error(String? text) => _error = text == null ? null : (_) => text;
  String? get syncError => _syncError?.call(strings);
  set syncError(String? text) => _syncError = text == null ? null : (_) => text;
  String? get warning => localizedWarnings(_warnings, strings);
  set warning(String? text) => _warnings = text == null ? const [] : [text];
  final resourceErrors = <String, String>{};
  StatsSyncPhase phase = StatsSyncPhase.idle;
  StatsSyncErrorKind? syncErrorKind;
  bool loading = false;
  bool sourcesReadSucceeded = false;
  int _ledgerVersion = 0, syncDiscoveryRevision = 0;
  int get ledgerVersion => _ledgerVersion;
  set ledgerVersion(int version) {
    if (version == _ledgerVersion) return;
    _ledgerVersion = version;
    gateway.clear();
  }

  Future<StatsDiscovery>? _emptyLedgerDiscovery;
  int? _emptyLedgerDiscoveryRevision;

  bool get emptyLedger =>
      sourcesReadSucceeded &&
      overview?.sources.sources.every((source) => source.records == 0) == true;

  Future<StatsDiscovery> discoverEmptyLedgerTools() {
    if (_emptyLedgerDiscoveryRevision != syncDiscoveryRevision) {
      _emptyLedgerDiscoveryRevision = syncDiscoveryRevision;
      _emptyLedgerDiscovery = null;
    }
    return _emptyLedgerDiscovery ??= Future.sync(gateway.discovery);
  }

  Iterable<String> get hiddenTools =>
      preferences.hiddenTools.where(tools.containsKey);
  bool isHidden(String? source) =>
      tools.containsKey(source) && preferences.hiddenTools.contains(source);
  String get hiddenScope => hiddenTools.join(',');

  StatsFilter visibleFilter(StatsFilter filter) {
    final hidden = hiddenTools.toList();
    if (hidden.isEmpty) return filter;
    return StatsFilter(
      from: filter.from,
      to: filter.to,
      source: filter.source,
      model: filter.model,
      project: filter.project,
      missing: filter.missing,
      excludeSources: hidden,
    );
  }

  Future<void> setToolVisible(String source, bool visible) {
    final ids = preferences.hiddenTools.toSet();
    if (visible) {
      ids.remove(source);
    } else {
      ids.add(source);
    }
    return setPreferences(preferences.copyWith(hiddenTools: ids.toList()));
  }

  Map<String, String> visibleQuery(Map<String, String> query) {
    if (isHidden(query['tool'])) query.remove('tool');
    if (isHidden(query['source'])) {
      query.remove('source');
      query.remove('session');
    }
    return query;
  }

  StatsSyncProgress? progress;
  bool recentlySynced = false, _hasSucceeded = false;
  int _syncId = 0;
  String? _dismissedReceipt;
  int _refreshedThrough = 0;
  Timer? _progressTimer, _syncedTimer;
  bool _pollingProgress = false;
  bool get firstSyncRunning =>
      phase == StatsSyncPhase.running &&
      (progress?.firstSync ?? !(_hasSucceeded || syncSuccessful));
  bool get fullSyncRunning =>
      firstSyncRunning || (phase == StatsSyncPhase.running && rereading);

  ({String id, String? reason, int issues})? get syncReceipt {
    if (busy) return null;
    final run = overview?.sources.lastRun;
    final active = _syncId > 0 && phase != StatsSyncPhase.idle;
    final id = active
        ? 'local:$_syncId'
        : 'ledger:${run?.id ?? run?.startedAt}';
    if (_dismissedReceipt == id) return null;
    final reason = active && phase == StatsSyncPhase.error
        ? syncFailureReason(syncError ?? strings.requestFailed, strings)
        : !active && ['failed', 'abandoned'].contains(run?.status)
        ? strings.recentSyncIncomplete
        : null;
    final issues = active
        ? (phase == StatsSyncPhase.success ? _warnings.length : 0)
        : (run?.anomalyCount ?? 0);
    return reason == null && issues == 0
        ? null
        : (id: id, reason: reason, issues: issues);
  }

  void dismissSyncReceipt(String id) {
    _dismissedReceipt = id;
    _notify();
  }

  void _startProgress() {
    final provider = gateway.progressGateway;
    if (provider == null) return;
    final id = _syncId;
    _progressTimer = Timer.periodic(
      const Duration(milliseconds: 300),
      (_) => unawaited(_pollProgress(provider, id)),
    );
  }

  Future<void> _pollProgress(StatsProgressGateway provider, int id) async {
    if (_pollingProgress || _closed || phase != StatsSyncPhase.running) return;
    _pollingProgress = true;
    try {
      final next = await provider.syncProgress();
      if (_closed ||
          _syncId != id ||
          phase != StatsSyncPhase.running ||
          next == null) {
        return;
      }
      progress = next;
      if (fullSyncRunning && next.index > _refreshedThrough + 1 && !loading) {
        _refreshedThrough = next.index - 1;
        ledgerVersion++;
        unawaited(_load());
      } else {
        _notify();
      }
    } catch (_) {
      // A failed progress sample can be retried while ingestion is still running.
    } finally {
      _pollingProgress = false;
    }
  }

  void _stopProgress() {
    _progressTimer?.cancel();
    _progressTimer = null;
    progress = null;
  }

  void _showSynced() {
    _hasSucceeded = true;
    recentlySynced = true;
    _syncedTimer?.cancel();
    _syncedTimer = Timer(const Duration(seconds: 4), () {
      recentlySynced = false;
      _notify();
    });
  }

  bool get busy =>
      phase == StatsSyncPhase.running ||
      phase == StatsSyncPhase.conflict ||
      phase == StatsSyncPhase.idle &&
          overview?.sources.lastRun?.status == 'running';
  bool get rereading => busy && _syncTrigger == 'reread';
  bool get syncFailed =>
      syncError != null ||
      phase == StatsSyncPhase.error ||
      ['failed', 'abandoned'].contains(overview?.sources.lastRun?.status);
  bool get syncSuccessful =>
      phase == StatsSyncPhase.success ||
      [
        'ok',
        'completed_with_anomalies',
      ].contains(overview?.sources.lastRun?.status);
  bool _closed = false, _disposed = false, _started = false;
  int _generation = 0, _statusGeneration = 0;
  bool _syncTimerEnabled = false;
  Timer? _timer, _conflictTimer;
  String? _syncTrigger;
  Future<void>? _sync, _shutdown, _statusRead;
  Future<bool?>? _onboardingRequired;
  final _reads = <Future<void>>{};
  void _notify() {
    if (!_closed && !_disposed) notifyListeners();
  }

  // Share the initial verdict across startup. Null means shutdown interrupted it.
  Future<bool?> onboardingRequired() =>
      _onboardingRequired ??= _readOnboardingRequired();

  Future<bool?> _readOnboardingRequired() async {
    if (_closed) return null;
    if (preferences.onboarded) return false;
    try {
      final summary = await gateway.summary(const StatsFilter());
      return _closed ? null : summary.totals.recordCount <= 0;
    } catch (error, stack) {
      if (_closed) return null;
      unawaited(
        writeRuntimeEvent(
          () => gateway.logError(
            'onboarding-summary',
            error.toString(),
            stack.toString(),
          ),
        ),
      );
      return true;
    }
  }

  Future<void> start() async {
    if (_started || _closed) return;
    _started = true;
    updates.start();
    if (pricingRequest != null && preferences.onboarded) pricingUpdates.start();
    unawaited(
      health().then<void>((_) {}, onError: (Object _, StackTrace _) {}),
    );
    final onboarding = onboardingRequired();
    _applyNewsPreference();
    if (preferences.newsEnabled) unawaited(news?.load());
    final loading = _load();
    final canStart = (await onboarding) == false;
    if (canStart && !_closed) {
      _newsReady = true;
      _applyNewsPreference();
    }
    await loading;
    if (!canStart || _closed) return;
    _startSyncTimer();
    await sync(trigger: 'startup');
  }

  Future<void> startOnboardingSync({
    bool? localOnly,
    VoidCallback? onReadyToSync,
  }) async {
    if (_closed) return;
    final enableNews = localOnly == null ? preferences.newsEnabled : !localOnly;
    if (enableNews != preferences.newsEnabled) {
      await setPreferences(preferences.copyWith(newsEnabled: enableNews));
    } else if (localOnly == true) {
      await retryNewsPreference();
    }
    if (localOnly == true) {
      while (!_closed && savingNewsPreference) {
        await _pendingNewsSave;
      }
      if (_newsSaveFailed || preferences.newsEnabled) return;
    }
    if (_closed) return;
    onReadyToSync?.call();
    _newsReady = true;
    _applyNewsPreference();
    _startSyncTimer();
    return syncErrorKind == StatsSyncErrorKind.status ? retryStatus() : sync();
  }

  void _startSyncTimer() {
    if (!_started || _closed || _syncTimerEnabled) return;
    _syncTimerEnabled = true;
    _restartSyncTimer();
  }

  void _restartSyncTimer() {
    if (!_syncTimerEnabled || _closed) return;
    _timer?.cancel();
    _timer = null;
    if (_sync != null) return;
    _timer = Timer(
      Duration(seconds: miniMode ? preferences.mini.seconds : 300),
      () {
        _timer = null;
        if (_sync != null) return;
        if (_statusRead != null || _miniRead != null || busy) {
          _restartSyncTimer();
          return;
        }
        unawaited(sync(trigger: 'timer'));
      },
    );
  }

  Future<void> setMiniMode(bool value) async {
    if (_closed || miniMode == value) return;
    miniMode = value;
    _restartSyncTimer();
    if (value) unawaited(dismissMiniHint());
    _notify();
    if (value) {
      _stopPrefetch();
      _scheduleMiniMinute();
      // A sync in flight will publish its own fresh snapshot.
      if (_sync == null && _statusRead == null) await _refreshMini();
    } else {
      _miniMinuteTimer?.cancel();
      await _load();
    }
  }

  Future<void> dismissMiniHint() => preferences.miniHintDismissed
      ? Future.value()
      : setPreferences(preferences.copyWith(miniHintDismissed: true));

  bool get miniSyncFailed => phase == StatsSyncPhase.error || miniReadFailed;

  void _scheduleMiniMinute() {
    if (!miniMode || _closed) return;
    final now = clock();
    const minute = Duration.microsecondsPerMinute;
    _miniMinuteTimer = Timer(
      Duration(microseconds: minute - now.microsecondsSinceEpoch % minute),
      () {
        _scheduleMiniMinute();
        unawaited(_refreshMini());
      },
    );
  }

  Future<void> _refreshMini({bool synced = false}) {
    if (!miniMode || _closed) return Future.value();
    _miniReadPending = true;
    _miniSyncPending |= synced;
    return _miniRead ??= Future<void>.microtask(_drainMiniReads);
  }

  Future<void> _drainMiniReads() async {
    try {
      while (_miniReadPending && miniMode && !_closed) {
        final synced = _miniSyncPending;
        _miniReadPending = _miniSyncPending = false;
        await _readMini(synced: synced);
      }
    } finally {
      _miniRead = null;
      _miniReadPending = _miniSyncPending = false;
    }
  }

  Future<void> _readMini({required bool synced}) async {
    final reader = gateway.miniGateway;
    if (reader == null) return;
    final now = clock();
    final window = preferences.mini.chartMinutes;
    final scope = hiddenScope;
    bool current() =>
        !_closed &&
        miniMode &&
        window == preferences.mini.chartMinutes &&
        scope == hiddenScope;
    try {
      final usage = await reader.miniUsage(now, window, hiddenTools.toList());
      if (!current()) {
        if (_miniReadPending) _miniSyncPending |= synced;
        return;
      }
      miniUsage = usage;
      miniObservedAt = now;
      miniReadFailed = false;
      if (synced) {
        miniUpdatedAt = now;
        miniRevision++;
      } else {
        final finished = overview?.sources.lastRun?.finishedAt;
        miniUpdatedAt ??= DateTime.tryParse(finished ?? '') ?? now;
      }
    } catch (_) {
      if (!current()) return;
      miniReadFailed = true;
    }
    _notify();
  }

  Future<void> _afterSync({required bool succeeded}) => miniMode
      ? succeeded
            ? _refreshMini(synced: true)
            : Future.value()
      : _load();

  Future<void> setPreferences(UiPreferences value) => _savePreferences(value);

  Future<void> retryNewsPreference() async {
    if (_newsSaveFailed && !savingNewsPreference) {
      await setPreferences(preferences);
    }
  }

  Future<void> _writePreferences(
    UiPreferences value, {
    required bool newsChanged,
  }) async {
    final save = store?.write(value);
    if (save == null) return;
    if (!newsChanged && !savingNewsPreference && !_newsSaveFailed) {
      await save;
      return;
    }

    // Every queued snapshot carries the news choice, including other edits.
    if (newsChanged) _newsSaveFailed = false;
    _pendingNewsSave = save;
    final saved = await save;
    if (_closed || !identical(_pendingNewsSave, save)) return;
    _pendingNewsSave = null;
    _newsSaveFailed = !saved;
    _notify();
  }

  Future<void> _savePreferences(
    UiPreferences value, {
    StatsPeriod? selected,
  }) async {
    if (_closed) return;
    final beforeHidden = hiddenScope;
    final oldPeriod = period;
    if (selected != null || value.period.query != preferences.period.query) {
      _period = selected ?? value.period;
    }
    final newsChanged = value.newsEnabled != preferences.newsEnabled;
    final cadenceChanged = value.mini.seconds != preferences.mini.seconds;
    final chartChanged =
        value.mini.chartMinutes != preferences.mini.chartMinutes;
    final enteredApp = value.onboarded && !preferences.onboarded;
    preferences = value;
    final save = _writePreferences(value, newsChanged: newsChanged);
    if (enteredApp && _started && pricingRequest != null) {
      pricingUpdates.start();
    }
    if (miniMode && cadenceChanged) _restartSyncTimer();
    if (newsChanged) _applyNewsPreference();
    final periodChanged =
        period.query != oldPeriod.query ||
        period.weekStartsOn != oldPeriod.weekStartsOn;
    final visibilityChanged = beforeHidden != hiddenScope;
    if (visibilityChanged) overview = null;
    _notify();
    final miniRead = miniMode && (chartChanged || visibilityChanged)
        ? _refreshMini()
        : null;
    if (periodChanged || visibilityChanged || enteredApp) await _load();
    await miniRead;
    await save;
  }

  Future<void> setPeriod(StatsPeriod period) =>
      _savePreferences(preferences.copyWith(period: period), selected: period);

  // The explicit retry reloads the current overview, including its dependencies.
  Future<void> load() {
    gateway.clear();
    return _load();
  }

  Future<void> _load() {
    if (_closed) return Future.value();
    _stopPrefetch();
    final work = _read(++_generation, period);
    _reads.add(work);
    unawaited(work.whenComplete(() => _reads.remove(work)));
    return work;
  }

  Future<StatsHomeData?> _queryOverview(
    StatsPeriod period,
    bool Function() current, {
    Map<String, String>? readErrors,
  }) {
    final now = clock();
    final range = period.range(now), compare = period.compare(now);
    final filter = visibleFilter(StatsFilter(from: range.from, to: range.to));
    final yearFilter = visibleFilter(
      StatsFilter(
        from: dayKey(DateTime(now.year, now.month, now.day - 364)),
        to: dayKey(now),
      ),
    );
    final prevFilter = visibleFilter(
      StatsFilter(from: compare?.from, to: compare?.to),
    );
    final comparison = gateway.comparisonGateway;
    const emptySnapshot = StatsSnapshot(
      generatedAt: '',
      priceVersion: '',
      tz: '',
      filters: StatsAppliedFilter(from: '', to: '', offsetMinutes: 0),
    );
    const emptyTotals = StatsTotals(
      grossTokens: 0,
      unpricedRecords: 0,
      recordCount: 0,
    );
    Future<T> resource<T>(String key, Future<T> request, T fallback) =>
        readErrors == null || request is StatsCacheHit<T>
        ? request
        : request.then(
            (value) => value,
            onError: (Object failure) {
              readErrors[key] = failure.toString();
              return fallback;
            },
          );

    final reads = waitForStats<Object?>([
      gateway.summary(filter),
      gateway.timeseries('day', filter),
      gateway.breakdown('source_model', filter),
      resource(
        'year',
        gateway.timeseries('day', yearFilter),
        overview?.year ??
            const StatsTimeseries(
              granularity: 'day',
              points: [],
              snapshot: emptySnapshot,
            ),
      ),
      resource(
        'yearTools',
        gateway.breakdownTotals('source', yearFilter),
        overview?.yearTools ??
            const StatsBreakdownTotals(
              by: 'source',
              groups: [],
              totals: emptyTotals,
              snapshot: emptySnapshot,
            ),
      ),
      resource(
        'recent',
        gateway.sessions(filter),
        overview?.recent ??
            const StatsSessions(items: [], snapshot: emptySnapshot),
      ),
      resource(
        'sources',
        gateway.sources(),
        overview?.sources ??
            const StatsSources(sources: [], snapshot: emptySnapshot),
      ),
      resource(
        'pricing',
        gateway.pricing(),
        overview?.pricing ??
            const StatsPricing(
              priceVersion: '',
              currency: 'USD',
              provisional: false,
              models: [],
              counts: StatsPriceCounts(
                verified: 0,
                aggregate: 0,
                unknown: 0,
                local: 0,
              ),
              snapshot: emptySnapshot,
            ),
      ),
      gateway.breakdown('source', filter),
      if (compare != null && period.period != 'today')
        gateway.summary(prevFilter)
      else
        StatsCacheHit<Object?>(null),
      if (compare != null)
        gateway.timeseries(
          period.period == 'today' ? 'hour' : 'day',
          prevFilter,
        )
      else
        StatsCacheHit<Object?>(null),
      if (compare != null && comparison != null)
        resource<StatsComparison?>(
          'comparison',
          comparison.comparison('project', filter, prevFilter),
          null,
        )
      else
        StatsCacheHit<Object?>(null),
    ]);
    return mapStats(reads, (results) {
      if (!current()) return null;
      final summary = results[0] as StatsSummary;
      final axis = period.axis(now, summary.activity.firstSeen);
      return mapStats(
        gateway.matrix(axis.granularity, 'source', filter),
        (matrix) => StatsHomeData(
          period: period,
          summary: summary,
          days: results[1] as StatsTimeseries,
          pairs: results[2] as StatsBreakdown,
          year: results[3] as StatsTimeseries,
          yearTools: results[4] as StatsBreakdownTotals,
          recent: results[5] as StatsSessions,
          sources: results[6] as StatsSources,
          pricing: results[7] as StatsPricing,
          sidebar: results[8] as StatsBreakdown,
          previous: results[9] as StatsSummary?,
          previousDays: period.period == 'today'
              ? null
              : results[10] as StatsTimeseries?,
          previousHours: period.period == 'today'
              ? results[10] as StatsTimeseries?
              : null,
          matrix: matrix,
          axis: axis,
          comparison: results[11] as StatsComparison?,
        ),
      );
    });
  }

  Future<void> _read(int ticket, StatsPeriod period) async {
    bool current() => !_closed && ticket == _generation;
    final readErrors = <String, String>{};
    var loaded = false;
    try {
      final request = _queryOverview(period, current, readErrors: readErrors);
      final StatsHomeData? data;
      if (request case StatsCacheHit<StatsHomeData?>(:final value)) {
        data = value;
      } else {
        loading = true;
        sourcesReadSucceeded = false;
        _notify();
        data = await request;
      }
      if (!current() || data == null) return;
      overview = data;
      error = null;
      resourceErrors
        ..clear()
        ..addAll(readErrors);
      sourcesReadSucceeded = !readErrors.containsKey('sources');
      if (!emptyLedger) _emptyLedgerDiscovery = null;
      _hasSucceeded |=
          syncSuccessful || overview!.sources.hasSuccessfulSync == true;
      loaded = true;
    } catch (failure) {
      if (!_closed && ticket == _generation) {
        _error = (strings) => strings.requestFailed0(failure);
      }
    } finally {
      if (!_closed && ticket == _generation) {
        loading = false;
        _notify();
        if (loaded && current()) _schedulePrefetch(ticket);
      }
    }
  }

  Timer? _prefetchTimer;
  int? _prefetchTicket;
  Future<void>? _prefetchWork;

  bool get _canPrefetch =>
      prefetchEnabled && preferences.onboarded && !_closed && !busy;

  void _stopPrefetch() {
    _prefetchTicket = null;
    _prefetchTimer?.cancel();
    _prefetchTimer = null;
  }

  void _schedulePrefetch(int ticket) {
    if (!_canPrefetch || ticket != _generation) return;
    _prefetchTicket = ticket;
    if (_prefetchTimer != null || _prefetchWork != null) return;
    _prefetchTimer = Timer(Duration.zero, () {
      _prefetchTimer = null;
      final ticket = _prefetchTicket!;
      _prefetchWork = _prefetch(ticket).whenComplete(() {
        _prefetchWork = null;
        final next = _prefetchTicket;
        if (next != null && next != ticket) _schedulePrefetch(next);
      });
    });
  }

  Future<void> _prefetch(int ticket) async {
    bool current() => _canPrefetch && !loading && _prefetchTicket == ticket;
    final selected = period;
    for (final name in const ['today', 'week', 'month', 'all']) {
      if (!current()) return;
      if (name == selected.period) continue;
      try {
        await _queryOverview(
          StatsPeriod(name).withWeekStart(selected.weekStartsOn),
          current,
        );
      } catch (_) {
        // Foreground reads can retry any failed query.
      }
    }
  }

  Future<void> sync({String trigger = 'manual'}) {
    if (_closed || phase == StatsSyncPhase.conflict) return Future.value();
    return _sync ??= _synchronize(trigger).whenComplete(() {
      _sync = null;
      _restartSyncTimer();
    });
  }

  Future<void> rereadLogs() => sync(trigger: 'reread');

  bool _repricePending = false;
  Future<bool> reprice() async {
    await _sync;
    if (_closed) return false;
    if (phase == StatsSyncPhase.conflict) {
      _repricePending = true;
      return false;
    }
    _repricePending = false;
    gateway.clear();
    await sync(trigger: 'pricing');
    if (phase == StatsSyncPhase.conflict) _repricePending = true;
    return !_closed && phase == StatsSyncPhase.success;
  }

  Future<void> _synchronize(String trigger) async {
    _stopPrefetch();
    _statusGeneration++;
    _conflictTimer?.cancel();
    _syncTrigger = trigger;
    _syncId++;
    _refreshedThrough = 0;
    recentlySynced = false;
    _syncedTimer?.cancel();
    phase = StatsSyncPhase.running;
    _startProgress();
    syncError = null;
    syncErrorKind = null;
    warning = null;
    _notify();
    try {
      // A first panel read may have started just before the user clicked retry.
      if (_miniRead case final read?) await read;
      if (_closed) return;
      final result = await gateway.sync(trigger: trigger);
      if (_closed) return;
      final wasFullSync = fullSyncRunning;
      _stopProgress();
      lastSync = result;
      syncDiscoveryRevision++;
      ledgerVersion++;
      _warnings = result.anomalies;
      phase = StatsSyncPhase.success;
      _hasSucceeded = true;
      if (!wasFullSync &&
          _warnings.isEmpty &&
          gateway.progressGateway != null) {
        _showSynced();
      }
      await _afterSync(succeeded: true);
    } catch (failure) {
      if (_closed) return;
      _stopProgress();
      if (failure.toString().contains('SYNC_BUSY')) {
        phase = StatsSyncPhase.conflict;
        _watchConflict(clock());
      } else {
        phase = StatsSyncPhase.error;
        syncErrorKind = StatsSyncErrorKind.sync;
        _syncError = (strings) => syncFailureMessage(failure, strings);
        // A failed ingestion can still have committed earlier files.
        syncDiscoveryRevision++;
        ledgerVersion++;
        await _afterSync(succeeded: false);
      }
    } finally {
      _notify();
    }
  }

  void _watchConflict(DateTime started) {
    _conflictTimer?.cancel();
    final ticket = _statusGeneration;
    _conflictTimer = Timer(const Duration(seconds: 2), () {
      if (_closed || ticket != _statusGeneration) return;
      unawaited(_checkStatus(started, ticket));
    });
  }

  Future<void> retryStatus() {
    if (_closed) return Future.value();
    if (_statusRead != null) return _statusRead!;
    if (_sync != null) return _sync!;
    _stopPrefetch();
    _conflictTimer?.cancel();
    final ticket = ++_statusGeneration;
    phase = StatsSyncPhase.conflict;
    syncError = null;
    syncErrorKind = null;
    _notify();
    return _checkStatus(clock(), ticket);
  }

  Future<void> _checkStatus(DateTime started, int ticket) => _statusRead ??=
      _readStatus(started, ticket).whenComplete(() => _statusRead = null);

  Future<void> _readStatus(DateTime started, int ticket) async {
    try {
      final status = await gateway.sourcesFresh();
      if (_closed || ticket != _statusGeneration) return;
      final run = status.lastRun;
      if (run?.status == 'ok' || run?.status == 'completed_with_anomalies') {
        ledgerVersion++;
        phase = StatsSyncPhase.success;
        syncError = null;
        syncErrorKind = null;
        _warnings = run!.anomalies;
        await _afterSync(succeeded: true);
      } else if (run?.status == 'failed' || run?.status == 'abandoned') {
        // An external run may have committed files before failing.
        ledgerVersion++;
        phase = StatsSyncPhase.error;
        syncErrorKind = StatsSyncErrorKind.sync;
        _syncError = (strings) => strings.recentSyncIncomplete;
        await _afterSync(succeeded: false);
      } else if (clock().difference(started) >= const Duration(minutes: 2)) {
        phase = StatsSyncPhase.error;
        syncErrorKind = StatsSyncErrorKind.sync;
        _syncError = (strings) => strings.theWaitTimedOutSyncMayStill;
      } else {
        _watchConflict(started);
      }
    } catch (failure) {
      if (_closed || ticket != _statusGeneration) return;
      phase = StatsSyncPhase.error;
      syncErrorKind = StatsSyncErrorKind.status;
      _syncError = (strings) => strings.syncStatusReadFailed(failure);
    }
    if (_repricePending && !_closed && phase != StatsSyncPhase.conflict) {
      unawaited(reprice());
    }
    _notify();
  }

  String get syncLabel {
    if (phase == StatsSyncPhase.conflict) {
      return strings.aSyncIsAlreadyRunningWaitingFor;
    }
    if (phase == StatsSyncPhase.running) return strings.syncing3;
    if (syncError != null) return syncError!;
    final run = overview?.sources.lastRun;
    if (run?.status == 'failed' || run?.status == 'abandoned') {
      return strings.recentSyncIncomplete;
    }
    if (run?.status == 'running') return strings.syncing3;
    final note =
        warning ?? localizedWarnings(run?.anomalies ?? const [], strings);
    if (note != null) return strings.syncFinishedWithWarnings(note);
    if (phase == StatsSyncPhase.success ||
        run?.status == 'ok' ||
        run?.status == 'completed_with_anomalies') {
      final finished = DateTime.tryParse(run?.finishedAt ?? '');
      if (finished == null) return strings.syncComplete;
      final minutes = (clock().difference(finished).inMilliseconds / 60000)
          .round()
          .clamp(0, 1 << 30);
      return minutes < 1
          ? strings.syncedJustNow
          : minutes < 60
          ? strings.syncedMinutesAgo(minutes)
          : minutes < 1440
          ? strings.syncedHoursAgo((minutes / 60).round())
          : strings.syncedDaysAgo((minutes / 1440).round());
    }
    return strings.noSyncHistory;
  }

  Future<void> shutdown() => _shutdown ??= _close();
  Future<void> _close() async {
    _closed = true;
    _stopPrefetch();
    updates.close();
    pricingUpdates.close();
    _generation++;
    _statusGeneration++;
    _timer?.cancel();
    _miniMinuteTimer?.cancel();
    _conflictTimer?.cancel();
    _stopProgress();
    _syncedTimer?.cancel();
    await gateway.shutdown();
    await _sync;
    await _statusRead;
    await _miniRead;
    await _prefetchWork;
    await Future.wait(_reads.toList());
    await _onboardingRequired;
    await store?.flush();
  }

  @override
  void dispose() {
    _disposed = true;
    unawaited(shutdown());
    updates.removeListener(_notify);
    updates.dispose();
    pricingUpdates.removeListener(_notify);
    pricingUpdates.dispose();
    super.dispose();
  }
}
