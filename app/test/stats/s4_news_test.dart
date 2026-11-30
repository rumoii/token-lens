import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:token_lens_app/news_controller.dart';
import 'package:token_lens_app/news_gateway.dart';
import 'package:token_lens_app/stats/preferences.dart';
import 'package:token_lens_app/stats/settings_page.dart';
import 'package:token_lens_app/stats/theme/palette.dart';
import 'package:token_lens_app/stats_controller.dart';
import 'package:token_lens_app/stats/widgets/primitives.dart';

import '../news_controller_schedule_test.dart' show ManualTimer, period;
import '../support/fake_news_gateway.dart';
import 'fake_gateway.dart';
import 'onboarding_flow_test.dart' as onboarding;

class NewsFixture {
  final gateway = FakeNewsGateway(cached: cachedNews);
  final timers = <ManualTimer>[];
  DateTime now = demoNow;
  late final controller = NewsController(
    gateway,
    now: () => now,
    periodicTimer: (duration, callback) {
      final timer = ManualTimer(callback);
      if (duration == period) timers.add(timer);
      return timer;
    },
  );
}

class OnboardingController extends StatsController {
  OnboardingController(
    super.gateway, {
    super.news,
    super.store,
    super.preferences,
  });
  late Future<void> syncFromChoice;

  @override
  Future<void> startOnboardingSync({
    bool? localOnly,
    VoidCallback? onReadyToSync,
  }) => syncFromChoice = super.startOnboardingSync(
    localOnly: localOnly,
    onReadyToSync: onReadyToSync,
  );
}

const newsOn = UiPreferences(onboarded: true, autoCheckUpdates: false);
const offNotSaved = '这个设置没能保存。这次已停止刷新 AI 热点，但下次打开可能又会刷新。';
const onNotSaved = '这个设置没能保存。这次已开始刷新 AI 热点，但下次打开可能又会关闭。';
const localOnlyNotSaved =
    '「只用本地统计」没能保存，所以还没开始统计。请再点一次「开始统计」；一直失败的话，请检查数据目录能否写入。';

class NewsPreferencesStore extends PreferencesStore {
  NewsPreferencesStore(super.directory);
  final writes = <UiPreferences>[];
  final responses = <Future<bool> Function()>[];
  late Future<bool> lastWrite;

  @override
  Future<bool> write(UiPreferences preferences) {
    writes.add(preferences);
    return lastWrite = responses.isEmpty
        ? super.write(preferences)
        : responses
              .removeAt(0)()
              .then((allow) => allow ? super.write(preferences) : false);
  }
}

Future<Directory> tempPreferences(WidgetTester tester) async {
  final dir = (await tester.runAsync(
    () => Directory.systemTemp.createTemp('s4-news-choice-'),
  ))!;
  addTearDown(() => dir.delete(recursive: true));
  return dir;
}

Future<void> setReadOnly(Directory dir, bool readOnly) async {
  final path = File.fromUri(dir.uri.resolve('ui-preferences.json')).path;
  final result = await Process.run('attrib.exe', [
    readOnly ? '+R' : '-R',
    path,
  ]);
  expect(result.exitCode, 0, reason: '${result.stdout}${result.stderr}');
}

Future<void> mountSettings(WidgetTester tester, StatsController c) async {
  tester.view.devicePixelRatio = 1;
  tester.view.physicalSize = const Size(1100, 1800);
  addTearDown(tester.view.resetDevicePixelRatio);
  addTearDown(tester.view.resetPhysicalSize);
  await tester.pumpWidget(
    MaterialApp(
      theme: const LensPalette(false).theme,
      home: Scaffold(
        body: SingleChildScrollView(child: StatsSettingsPage(controller: c)),
      ),
    ),
  );
  await tester.pumpAndSettle();
}

Finder newsSwitch() =>
    find.ancestor(of: find.text('AI 热点'), matching: find.byType(LensSwitch));

Future<void> expectNoNewsAfterRestart(UiPreferences saved) async {
  final fixture = NewsFixture();
  final c = StatsController(
    FakeStatsGateway(),
    preferences: saved,
    news: fixture.controller,
  );
  try {
    await c.start();
    fixture.now = fixture.now.add(period);
    for (final timer in fixture.timers) {
      timer.fire();
    }
    await fixture.controller.refresh();
    expect(fixture.gateway.refreshCalls, 0);
    expect(fixture.timers, isEmpty);
  } finally {
    await c.shutdown();
    c.dispose();
    fixture.controller.dispose();
  }
}

void main() {
  for (final windowsReadOnly in [false, true]) {
    testWidgets(
      'S4 settings reports failed opt-out and persists retry '
      '(${windowsReadOnly ? 'Windows read-only rename' : 'injected failure'})',
      (tester) async {
        final dir = await tempPreferences(tester);
        final seed = PreferencesStore(dir);
        expect(await tester.runAsync(() => seed.write(newsOn)), isTrue);
        final store = NewsPreferencesStore(dir);
        final fixture = NewsFixture();
        final c = StatsController(
          FakeStatsGateway(),
          preferences: newsOn,
          store: store,
          news: fixture.controller,
        );
        addTearDown(fixture.controller.dispose);
        addTearDown(c.dispose);
        await c.start();
        await mountSettings(tester, c);
        final oldTimer = fixture.timers.single;
        expect(fixture.gateway.refreshCalls, 1);
        if (windowsReadOnly) {
          await tester.runAsync(() => setReadOnly(dir, true));
        } else {
          store.responses.add(() async => false);
        }
        try {
          await tester.runAsync(() async {
            await tester.tap(newsSwitch());
            expect(oldTimer.isActive, isFalse);
            expect(await store.lastWrite, isFalse);
          });
          await tester.pumpAndSettle();
          expect(tester.widget<LensSwitch>(newsSwitch()).value, isFalse);
          fixture.now = fixture.now.add(period);
          oldTimer.fire();
          await fixture.controller.refresh();
          expect(fixture.gateway.refreshCalls, 1);
          expect(
            (await tester.runAsync(PreferencesStore(dir).read))!.newsEnabled,
            isTrue,
          );
          expect(find.text(offNotSaved), findsOneWidget);
        } finally {
          if (windowsReadOnly) {
            await tester.runAsync(() => setReadOnly(dir, false));
          }
        }
        await tester.runAsync(() async {
          await tester.tap(find.widgetWithText(LensTextLink, '重试'));
          expect(await store.lastWrite, isTrue);
        });
        await tester.pumpAndSettle();
        expect(find.text(offNotSaved), findsNothing);
        expect(find.widgetWithText(LensTextLink, '重试'), findsNothing);
        final saved = (await tester.runAsync(PreferencesStore(dir).read))!;
        expect(saved.newsEnabled, isFalse);
        expect(saved.onboarded, isTrue);
        await c.shutdown();
        await expectNoNewsAfterRestart(saved);
      },
      skip: windowsReadOnly && !Platform.isWindows,
    );
  }

  testWidgets('S4 onboarding waits for a saved opt-out before doing work', (
    tester,
  ) async {
    final dir = await tempPreferences(tester);
    final store = NewsPreferencesStore(dir)..responses.add(() async => false);
    final fixture = NewsFixture();
    final gateway = onboarding.OnboardingGateway();
    final c = OnboardingController(
      gateway,
      news: fixture.controller,
      store: store,
      preferences: const UiPreferences(autoCheckUpdates: false),
    );
    addTearDown(fixture.controller.dispose);
    addTearDown(c.dispose);
    await c.start();
    await onboarding.mount(tester, c, platform: TargetPlatform.windows);
    final checkbox = find.ancestor(
      of: find.textContaining('只用本地统计'),
      matching: find.byType(LensCheckbox),
    );
    await tester.tap(checkbox);
    await tester.pumpAndSettle();
    Future<void> start() => tester.runAsync(() async {
      await tester.tap(find.widgetWithText(TextButton, '开始统计'));
      await c.syncFromChoice;
    });
    await start();
    await tester.pumpAndSettle();
    expect(
      (fixture.gateway.refreshCalls, gateway.syncs, gateway.shortcutCreates),
      (0, 0, 0),
    );
    expect(c.preferences.onboarded, isFalse);
    expect(tester.widget<LensCheckbox>(checkbox).value, isTrue);
    expect(find.text(localOnlyNotSaved), findsOneWidget);
    await tester.pump(const Duration(minutes: 31));
    expect(
      (fixture.gateway.refreshCalls, gateway.syncs, gateway.shortcutCreates),
      (0, 0, 0),
    );

    await start();
    await tester.pumpAndSettle();
    expect(find.text('统计好了'), findsOneWidget);
    expect(find.text(localOnlyNotSaved), findsNothing);
    expect(
      (fixture.gateway.refreshCalls, gateway.syncs, gateway.shortcutCreates),
      (0, 1, 1),
    );
    expect(
      (await tester.runAsync(PreferencesStore(dir).read))!.newsEnabled,
      isFalse,
    );
    await tester.runAsync(() async {
      await tester.tap(find.widgetWithText(TextButton, '去看看'));
      await store.lastWrite;
    });
    await tester.pumpAndSettle();
    final saved = (await tester.runAsync(PreferencesStore(dir).read))!;
    expect(saved.newsEnabled, isFalse);
    expect(saved.onboarded, isTrue);
    await c.shutdown();
    await expectNoNewsAfterRestart(saved);
  });

  testWidgets('S4 rapid switches ignore earlier news save receipts', (
    tester,
  ) async {
    final dir = await tempPreferences(tester);
    final older = Completer<bool>(), newer = Completer<bool>();
    final store = NewsPreferencesStore(dir)
      ..responses.addAll([() => older.future, () => newer.future]);
    final fixture = NewsFixture();
    final c = StatsController(
      FakeStatsGateway(),
      preferences: newsOn,
      store: store,
      news: fixture.controller,
    );
    addTearDown(fixture.controller.dispose);
    addTearDown(c.dispose);
    await c.start();
    await mountSettings(tester, c);
    final oldTimer = fixture.timers.single;
    await tester.runAsync(() => tester.tap(newsSwitch()));
    expect(oldTimer.isActive, isFalse);
    final olderWrite = store.lastWrite;
    await tester.pumpAndSettle();
    expect(find.text('正在保存…'), findsOneWidget);
    await tester.tap(newsSwitch());
    await tester.pumpAndSettle();
    newer.complete(false);
    await tester.pumpAndSettle();
    expect(find.text(onNotSaved), findsOneWidget);
    final latestTimer = fixture.timers.last;
    await tester.runAsync(() async {
      final oldWrite = store.writes.first;
      expect(oldWrite.newsEnabled, isFalse);
      older.complete(true);
      expect(await olderWrite, isTrue);
    });
    await tester.pumpAndSettle();
    expect(tester.widget<LensSwitch>(newsSwitch()).value, isTrue);
    expect(latestTimer.isActive, isTrue);
    expect(find.text(onNotSaved), findsOneWidget);
    await c.shutdown();
  });

  testWidgets(
    'S4 retry writes the current full preferences while other edits save',
    (tester) async {
      final dir = await tempPreferences(tester);
      final retry = Completer<bool>(), appearance = Completer<bool>();
      final store = NewsPreferencesStore(dir)
        ..responses.addAll([
          () async => false,
          () => retry.future,
          () => appearance.future,
        ]);
      final c = StatsController(
        FakeStatsGateway(),
        preferences: newsOn,
        store: store,
      );
      addTearDown(c.dispose);
      await mountSettings(tester, c);
      await tester.tap(newsSwitch());
      await tester.pumpAndSettle();
      expect(find.text(offNotSaved), findsOneWidget);
      await tester.tap(find.widgetWithText(LensTextLink, '重试'));
      await tester.pumpAndSettle();
      expect(find.text('正在保存…'), findsOneWidget);
      expect(find.text(offNotSaved), findsOneWidget);
      final retryLink = find.widgetWithText(LensTextLink, '重试');
      expect(tester.widget<LensTextLink>(retryLink).onTap, isNull);
      final retryWrite = store.lastWrite;
      final edit = c.setPreferences(c.preferences.copyWith(appearance: 'dark'));
      retry.complete(false);
      expect(await retryWrite, isFalse);
      await tester.pumpAndSettle();
      expect(find.text('正在保存…'), findsOneWidget);
      appearance.complete(false);
      await edit;
      await tester.pumpAndSettle();
      expect(find.text(offNotSaved), findsOneWidget);
      await tester.runAsync(() async {
        await tester.tap(find.widgetWithText(LensTextLink, '重试'));
        expect(await store.lastWrite, isTrue);
      });
      await tester.pumpAndSettle();
      expect(find.text(offNotSaved), findsNothing);
      final saved = (await tester.runAsync(PreferencesStore(dir).read))!;
      expect(saved.newsEnabled, isFalse);
      expect(saved.appearance, 'dark');
    },
  );

  test(
    'S4 startup and re-enable control news fetches without deleting cache',
    () async {
      final fixture = NewsFixture();
      final news = fixture.controller;
      final c = StatsController(
        FakeStatsGateway(),
        preferences: const UiPreferences(
          onboarded: true,
          newsEnabled: false,
          autoCheckUpdates: false,
        ),
        news: news,
      );
      addTearDown(news.dispose);
      addTearDown(c.dispose);
      await c.start();
      expect(fixture.gateway.refreshCalls, 0);
      expect(fixture.gateway.snapshotCalls, 0);
      expect(fixture.timers, isEmpty);
      await news.refresh();
      expect(fixture.gateway.refreshCalls, 0);

      await c.setPreferences(c.preferences.copyWith(newsEnabled: true));
      await Future<void>.delayed(Duration.zero);
      expect(fixture.gateway.refreshCalls, 1);
      expect(fixture.timers.single.isActive, isTrue);
      await news.setRead([cachedItem.id], true);
      await news.toggleStar(cachedItem.id);
      final oldTimer = fixture.timers.single;

      await c.setPreferences(c.preferences.copyWith(newsEnabled: false));
      expect(oldTimer.isActive, isFalse);
      fixture.now = fixture.now.add(period);
      oldTimer.fire();
      expect(fixture.gateway.refreshCalls, 1);

      await c.setPreferences(c.preferences.copyWith(newsEnabled: true));
      await Future<void>.delayed(Duration.zero);
      expect(fixture.timers, hasLength(2));
      expect(fixture.timers.last.isActive, isTrue);
      expect(news.snapshot.items.single.read, isTrue);
      expect(news.snapshot.starred.single.id, cachedItem.id);
      expect(fixture.gateway.shutdownCalls, 0);
      expect(c.preferences.autoCheckUpdates, isFalse);
    },
  );

  test(
    'S4 rapid re-enable waits for cancellation and never revives the old timer',
    () async {
      final fixture = NewsFixture();
      final news = fixture.controller;
      addTearDown(news.dispose);
      final request = Completer<NewsSnapshot>();
      fixture.gateway.nextRefresh = request.future;
      final starting = news.start();
      await Future<void>.delayed(Duration.zero);
      expect(fixture.gateway.refreshCalls, 1);
      final stopping = news.setEnabled(false);
      final restarting = news.setEnabled(true);
      expect(fixture.gateway.cancelCalls, 1);
      expect(fixture.gateway.refreshCalls, 1);
      expect(fixture.timers, isEmpty);
      fixture.gateway.nextRefresh = null;
      request.complete(cachedNews);
      await Future.wait([starting, stopping, restarting]);
      expect(fixture.gateway.refreshCalls, 2);
      expect(fixture.timers.single.isActive, isTrue);
    },
  );

  testWidgets('S4 retry can change the news choice after a failed sync', (
    tester,
  ) async {
    final fixture = NewsFixture();
    final gateway = onboarding.OnboardingGateway()..syncFailure = 'synthetic';
    final c = StatsController(gateway, news: fixture.controller);
    addTearDown(fixture.controller.dispose);
    addTearDown(c.dispose);
    await onboarding.mount(tester, c);
    await onboarding.click(tester, '开始统计');
    expect(c.phase, StatsSyncPhase.error);
    expect(fixture.timers.single.isActive, isTrue);

    await tester.tap(find.byType(LensCheckbox));
    await tester.pumpAndSettle();
    gateway.syncFailure = null;
    await onboarding.click(tester, '重试');
    expect(find.text('统计好了'), findsOneWidget);
    expect(c.preferences.newsEnabled, isFalse);
    expect(fixture.timers.single.isActive, isFalse);
    expect(fixture.gateway.refreshCalls, 1);
  });

  for (final localOnly in [false, true]) {
    testWidgets(
      'S4 onboarding saves news choice $localOnly independently of updates',
      (tester) async {
        final dir = (await tester.runAsync(
          () => Directory.systemTemp.createTemp('s4-onboard-'),
        ))!;
        addTearDown(() => dir.delete(recursive: true));
        final fixture = NewsFixture();
        final news = fixture.controller;
        final store = PreferencesStore(dir);
        final c = OnboardingController(
          onboarding.OnboardingGateway(),
          news: news,
          store: store,
          preferences: const UiPreferences(autoCheckUpdates: false),
        );
        addTearDown(news.dispose);
        await c.start();
        await onboarding.mount(tester, c);
        expect(fixture.gateway.refreshCalls, 0);
        expect(fixture.timers, isEmpty);
        if (localOnly) {
          await tester.tap(find.byType(LensCheckbox));
          await tester.pumpAndSettle();
        }
        await tester.runAsync(() async {
          await tester.tap(find.widgetWithText(TextButton, '开始统计'));
          await c.syncFromChoice;
        });
        await tester.pumpAndSettle();
        await tester.runAsync(() async {
          await tester.tap(find.widgetWithText(TextButton, '去看看'));
          await c.store!.flush();
        });
        await tester.pumpAndSettle();
        expect(c.preferences.onboarded, isTrue);
        expect(c.preferences.newsEnabled, !localOnly);
        expect(fixture.gateway.refreshCalls, localOnly ? 0 : 1);
        expect(fixture.timers, hasLength(localOnly ? 0 : 1));
        final saved = (await tester.runAsync(store.read))!;
        expect(saved.newsEnabled, !localOnly);
        expect(saved.autoCheckUpdates, isFalse);
        await tester.pumpWidget(const SizedBox());
        c.dispose();
      },
    );
  }
}
