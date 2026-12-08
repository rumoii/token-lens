import 'dart:async';

import 'package:flutter/material.dart';

import '../stats_controller.dart';
import '../stats_gateway.dart';
import 'theme/palette.dart';
import 'widgets/onboarding_content.dart';
import 'widgets/resource.dart';

class StatsOnboardingGate extends StatelessWidget {
  const StatsOnboardingGate({
    super.key,
    required this.controller,
    required this.child,
  });
  final StatsController controller;
  final Widget child;

  @override
  Widget build(BuildContext context) => AnimatedBuilder(
    animation: controller,
    builder: (context, _) {
      if (controller.preferences.onboarded) return child;
      return FutureBuilder<bool?>(
        key: ObjectKey(controller),
        future: controller.onboardingRequired(),
        builder: (context, snapshot) {
          if (snapshot.connectionState != ConnectionState.done ||
              (!snapshot.hasData && !snapshot.hasError)) {
            return ColoredBox(
              key: const Key('onboarding-loading'),
              color: LensPalette.of(context)['surface-0'],
              child: const SizedBox.expand(),
            );
          }
          return snapshot.data == false
              ? child
              : _OnboardingPage(controller: controller);
        },
      );
    },
  );
}

class _OnboardingPage extends StatefulWidget {
  const _OnboardingPage({required this.controller});
  final StatsController controller;
  @override
  State<_OnboardingPage> createState() => _OnboardingPageState();
}

class _OnboardingPageState extends State<_OnboardingPage> {
  late final discovery = LensResource<StatsDiscovery>(changed);
  late final ledgerTotals = LensResource<StatsBreakdownTotals>(changed);
  late final completed = LensResource<StatsSummary>(changed);
  late final completedTools = LensResource<StatsBreakdown>(changed);
  OnboardingStep step = OnboardingStep.discover;
  bool fresh = false;
  bool starting = false;
  late bool localOnly = !c.preferences.newsEnabled;
  bool createShortcut = true;
  bool? shortcutCreated;
  Future<void>? shortcutOperation;
  final elapsed = Stopwatch();
  StatsController get c => widget.controller;

  void changed() {
    if (mounted) setState(() {});
  }

  @override
  void initState() {
    super.initState();
    c.addListener(observe);
    discovery.read('discovery', () => c.gateway.discovery(fresh: fresh));
    ledgerTotals.read(
      'ledger',
      () => c.gateway.breakdownTotals('source', const StatsFilter()),
    );
  }

  void observe() {
    if (!mounted) return;
    if (step == OnboardingStep.counting) {
      if (c.phase == StatsSyncPhase.error) {
        elapsed.stop();
        step = OnboardingStep.discover;
      } else if (c.phase == StatsSyncPhase.success && !c.loading) {
        elapsed.stop();
        step = OnboardingStep.done;
        completed.read(
          'completed',
          () => c.gateway.summary(const StatsFilter()),
        );
        completedTools.read(
          'completed',
          () => c.gateway.breakdown('source', const StatsFilter()),
        );
      }
    }
    changed();
  }

  Future<void> start() async {
    if (starting) return;
    setState(() => starting = true);
    try {
      await c.startOnboardingSync(
        localOnly: localOnly,
        onReadyToSync: beginCounting,
      );
      observe();
    } finally {
      starting = false;
      changed();
    }
  }

  void beginCounting() {
    if (!mounted) return;
    elapsed
      ..reset()
      ..start();
    setState(() => step = OnboardingStep.counting);
    if (showShortcut && createShortcut && shortcutOperation == null) {
      shortcutCreated = null;
      shortcutOperation = c.gateway.createDesktopShortcut().then((result) {
        shortcutOperation = null;
        if (mounted) setState(() => shortcutCreated = result);
      });
    }
  }

  bool get showShortcut =>
      Theme.of(context).platform == TargetPlatform.windows &&
      c.gateway.shortcutGateway != null;

  @override
  void dispose() {
    elapsed.stop();
    c.removeListener(observe);
    discovery.dispose();
    ledgerTotals.dispose();
    completed.dispose();
    completedTools.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => OnboardingContent(
    controller: c,
    step: step,
    elapsed: elapsed.elapsed,
    discovery: discovery,
    hasLedgerRecords: (ledgerTotals.data?.totals.recordCount ?? 0) > 0,
    completed: completed,
    completedTools: completedTools,
    onStart: () => unawaited(start()),
    starting: starting,
    localOnly: localOnly,
    onLocalOnlyChanged: (value) => setState(() => localOnly = value),
    createShortcut: createShortcut,
    shortcutCreated: showShortcut && createShortcut ? shortcutCreated : null,
    onShortcutChanged: showShortcut
        ? (value) => setState(() => createShortcut = value)
        : null,
    onRescan: () {
      fresh = true;
      unawaited(discovery.reload());
    },
    onEnter: () =>
        unawaited(c.setPreferences(c.preferences.copyWith(onboarded: true))),
  );
}
