use std::collections::HashSet;

use tm_core::{normalise_percent, NetworkCounters, ProcessKey, SystemSnapshot};

use crate::Dashboard;

impl Dashboard {
    /// Ingests a new snapshot and updates history, rates and selection.
    ///
    /// A paused dashboard stays frozen: an in-flight native sample (or the web
    /// sampler's next tick) can complete after the user pressed pause. Keep
    /// `Tick`, `ingest` and `ConfirmKill` under the same pause invariant.
    ///
    /// The exception is a wall-clock step back: when a regressed `sampled_at`
    /// arrives with network counters that have strictly advanced, the sample
    /// itself is newer than the baseline and only the clock is stale. The
    /// high-water mark and rate baseline are rebased onto it, so a *sustained*
    /// regression cannot keep accumulating rates from an obsolete baseline or
    /// pin a transient error forever (WB-CLOCK). Equal counters are not
    /// progress: an idle delayed sample stays late and cannot clear the newest
    /// transient error or roll the baseline back (SB-CLOCKFIX).
    pub fn ingest(&mut self, snapshot: SystemSnapshot) {
        if self.paused {
            // Keep the "paused" notice: an in-flight sample finishing now must
            // not clear it (R23 regression from R21/R22 interaction).
            return;
        }
        let generation_before = self.summary_generation;
        // An asynchronous sampler can deliver an older sample after a newer
        // one. Compare against the high-water mark rather than the last stored
        // `snapshot`: a repeated late arrival must not be able to walk the mark
        // backwards and eventually become the baseline itself.
        //
        // Cumulative network counters cannot be higher in an older sample. If
        // a "late" snapshot nevertheless carries counters that strictly
        // advanced past the current baseline, the sample is newer than the
        // baseline and only the wall clock stepped back (NTP/VM resume). Rebase
        // the mark and the baseline onto it so a *sustained* regression cannot
        // accumulate rates or pin a transient error forever (WB-CLOCK).
        //
        // Equality is NOT progress: on an idle network a delayed sample carries
        // the very same totals, so it stays late and must not clear the newest
        // transient error, rewind `last_ingested_at` or overwrite the baseline
        // and its physical-IF set (SB-CLOCKFIX).
        let wall_clock_regressed = self
            .last_ingested_at
            .is_some_and(|last| snapshot.sampled_at < last);
        let (total_rx, total_tx) = snapshot.network_totals();
        let counters_advanced = self.last_network.is_none_or(|(previous_rx, previous_tx)| {
            total_rx > previous_rx || total_tx > previous_tx
        });
        let is_late = wall_clock_regressed && !counters_advanced;
        if !is_late {
            self.last_ingested_at = Some(snapshot.sampled_at);
            // Only a current snapshot may clear a transient notice. Doing this
            // here covers every shell (native, live web, demo). Persistent
            // notices are never touched (SECURITY §5).
            self.clear_transient_status();
        }
        // `network_totals()` sums the cumulative counters of the physical
        // interfaces, so those totals are only comparable while the contributor
        // set is unchanged. A hot-plugged interface brings its own boot-time
        // counter: without a guard the aggregate delta looks like a one-frame
        // multi-GB/s spike (WC-IFHOT). Treat a changed set like the first sample
        // after startup — no rate for this frame, then re-baseline.
        let physical_interfaces: HashSet<String> = snapshot
            .network
            .interfaces
            .iter()
            .filter(|iface| !tm_core::model::is_virtual_interface(&iface.name))
            .map(|iface| iface.name.clone())
            .collect();
        // A late arrival must not overwrite the most recently accepted rate or
        // append to the chart history: its counters are stale (or its physical
        // interface set differs), so the computed rate can be a spurious 0 that
        // would replace `network_rates` and write a zero spike into `history`
        // (R2-BV01). Only current snapshots feed those series — the display
        // (snapshot/selection) is still refreshed below for every sample, so
        // CPU/memory percentages keep updating as before.
        if !is_late {
            let (rx_rate, tx_rate) = match self.last_network {
                Some((previous_rx, previous_tx))
                    if self.last_network_interfaces == physical_interfaces =>
                {
                    // Use the probe's monotonic elapsed time, not a wall-clock
                    // delta: NTP/VM resume can move `sampled_at` backwards and
                    // produce a 1000x rate spike (R49 audit).
                    let elapsed = snapshot.sampled_elapsed;
                    NetworkCounters::new(snapshot.network_totals().0, snapshot.network_totals().1)
                        .rate_since(NetworkCounters::new(previous_rx, previous_tx), elapsed)
                }
                _ => (0, 0),
            };
            self.network_rates = (rx_rate, tx_rate);
            let (total_rx, total_tx) = snapshot.network_totals();
            self.last_network = Some((total_rx, total_tx));
            self.last_network_interfaces = physical_interfaces;

            self.history.push(
                snapshot.cpu.total_percent,
                snapshot.memory.used_percent(),
                rx_rate,
                tx_rate,
            );
        }

        // Distinguish "no snapshot yet", "explicitly cleared" and "selected
        // process disappeared": only the first two cases may auto-select, and
        // `Select(None)` must stay cleared across recompute/ingest (R29 audit).
        let had_snapshot = self.snapshot.is_some();
        let had_selection = self.selected.is_some();
        let selected_still_exists = self
            .selected
            .is_some_and(|key| snapshot.process(key).is_some());
        // `recompute_visible()` re-syncs the hint against the *new* selection,
        // so preserve the previous row position for the disappearance fallback.
        // Prune exited processes from `collapsed` so long-running sessions do
        // not accumulate stale `ProcessKey` entries without bound.
        if !is_late && !self.collapsed.is_empty() {
            let live_keys: HashSet<ProcessKey> = snapshot.processes.iter().map(|p| p.key).collect();
            self.collapsed.retain(|key| live_keys.contains(key));
        }
        let previous_hint = self.selection_hint;
        self.snapshot = Some(snapshot);
        self.recompute_visible();
        if !had_snapshot || (had_selection && !selected_still_exists) {
            let fallback_index = self
                .visible
                .get(previous_hint.min(self.visible.len().saturating_sub(1)))
                .copied();
            let fallback_key = fallback_index.and_then(|index| {
                self.snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.processes[index].key)
            });
            self.selected = fallback_key;
        }
        self.ensure_selection_visible();
        self.sync_selection_hint();
        // A disappeared selection may have fallen back to a different process;
        // drop samples that belong to the previous identity before appending.
        self.sync_selected_cpu_history();
        if !is_late {
            if let Some(key) = self.selected {
                let cpu = self
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.process(key))
                    .map(|process| normalise_percent(process.cpu_percent));
                if let Some(cpu) = cpu {
                    self.selected_cpu_history.push(cpu);
                }
            }
        }
        if self.summary_generation == generation_before {
            self.bump_summary_generation();
        }
    }

    /// Drops the retained CPU series whenever the selection identity changes.
    ///
    /// Called from every path that can move the selection (explicit select,
    /// relative move, filter/sort recompute and snapshot fallback) so samples
    /// from process A are never shown as process B's history (R1-I08).
    pub(super) fn sync_selected_cpu_history(&mut self) {
        if self.selected != self.selected_cpu_history_key {
            self.selected_cpu_history.clear();
            self.selected_cpu_history_key = self.selected;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::dashboard::tests::{dashboard, firefox_key, ingest_ticks};
    use crate::{Command, HISTORY_CAPACITY, STATUS_PREFIX_ERROR};
    use tm_core::demo::demo_snapshot;

    fn snapshot_with_usb0(tick: u64, rx: u64, tx: u64) -> tm_core::SystemSnapshot {
        let mut snapshot = demo_snapshot(tick);
        snapshot
            .network
            .interfaces
            .push(tm_core::NetworkInterfaceSnapshot {
                name: "usb0".to_string(),
                received_bytes: rx,
                transmitted_bytes: tx,
            });
        snapshot
    }

    #[test]
    fn ingest_is_ignored_while_paused() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(0));
        let before_at = dashboard.snapshot().unwrap().sampled_at;
        let before_len = dashboard.history().len();

        dashboard.apply(Command::SetPaused(true));
        // An in-flight sample completing after pause must not move the display.
        dashboard.ingest(demo_snapshot(1));
        assert_eq!(dashboard.history().len(), before_len);
        assert_eq!(dashboard.snapshot().unwrap().sampled_at, before_at);

        dashboard.apply(Command::SetPaused(false));
        dashboard.ingest(demo_snapshot(2));
        assert_eq!(dashboard.history().len(), before_len + 1);
        assert_ne!(dashboard.snapshot().unwrap().sampled_at, before_at);
    }

    #[test]
    fn ingest_fills_history_and_rates() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 2);
        assert_eq!(dashboard.history().len(), 2);
        assert!(dashboard.snapshot().is_some());
        // wlan0 rx +1_234_567 over one second. The demo snapshot also carries a
        // `lo` interface (+4_096), which the overview must ignore: loopback
        // traffic is not network usage and would otherwise be double-counted.
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));
    }

    #[test]
    fn selected_cpu_history_tracks_only_the_selected_process() {
        let mut dashboard = dashboard();
        assert!(dashboard.selected_cpu_history().is_empty());
        assert_eq!(
            dashboard.selected_cpu_history().capacity(),
            HISTORY_CAPACITY
        );

        dashboard.ingest(demo_snapshot(0));
        let key = firefox_key();
        dashboard.apply(Command::Select(Some(key)));
        assert!(
            dashboard.selected_cpu_history().is_empty(),
            "a selection change starts a new series"
        );

        for tick in 1..=3 {
            dashboard.ingest(demo_snapshot(tick));
        }
        let values = dashboard.selected_cpu_values();
        assert_eq!(values.len(), 3);
        for (offset, &value) in values.iter().enumerate() {
            let expected = demo_snapshot(offset as u64 + 1)
                .process(key)
                .expect("firefox")
                .cpu_percent;
            assert_eq!(value, expected, "sample {offset}");
        }
        assert_eq!(
            dashboard.selected_cpu_history().earliest().copied(),
            Some(values[0])
        );
        assert_eq!(
            dashboard.selected_cpu_history().latest().copied(),
            Some(values[2])
        );

        let other = dashboard
            .snapshot()
            .expect("snapshot")
            .processes
            .iter()
            .find(|process| process.key != key)
            .expect("another process")
            .key;
        dashboard.apply(Command::Select(Some(other)));
        assert!(
            dashboard.selected_cpu_history().is_empty(),
            "the previous process's samples must not be attributed to the new one"
        );
        dashboard.ingest(demo_snapshot(4));
        assert_eq!(dashboard.selected_cpu_values().len(), 1);
        let expected = demo_snapshot(4)
            .process(other)
            .expect("selected process")
            .cpu_percent;
        assert_eq!(dashboard.selected_cpu_values()[0], expected);
    }

    #[test]
    fn cleared_and_replaced_selections_reset_the_cpu_series() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 3);
        assert_eq!(dashboard.selected_cpu_values().len(), 3);

        dashboard.apply(Command::Select(None));
        assert!(dashboard.selected_cpu_history().is_empty());
        dashboard.ingest(demo_snapshot(3));
        assert!(
            dashboard.selected_cpu_history().is_empty(),
            "no series while nothing is selected"
        );

        let key = firefox_key();
        dashboard.apply(Command::Select(Some(key)));
        dashboard.ingest(demo_snapshot(4));
        assert_eq!(dashboard.selected_cpu_values().len(), 1);

        // A disappearing process triggers the row-position fallback; the new
        // identity must not inherit the old process's samples.
        let old_key = dashboard.selected_key().expect("selection");
        let mut next = demo_snapshot(5);
        next.processes.retain(|process| process.key != old_key);
        dashboard.ingest(next);
        assert_ne!(dashboard.selected_key(), Some(old_key));
        assert_eq!(dashboard.selected_cpu_values().len(), 1);
    }

    #[test]
    fn selected_cpu_history_is_bounded_and_paused_ingests_add_nothing() {
        let mut dashboard = dashboard();
        for tick in 0..(HISTORY_CAPACITY as u64 + 5) {
            dashboard.ingest(demo_snapshot(tick));
        }
        assert_eq!(
            dashboard.selected_cpu_history().len(),
            HISTORY_CAPACITY,
            "the series must not grow without bound"
        );

        dashboard.apply(Command::SetPaused(true));
        dashboard.ingest(demo_snapshot(HISTORY_CAPACITY as u64 + 6));
        assert_eq!(dashboard.selected_cpu_history().len(), HISTORY_CAPACITY);
    }

    #[test]
    fn network_rates_ignore_wall_clock_regressions() {
        let mut dashboard = dashboard();
        let first = demo_snapshot(0);
        dashboard.ingest(first);
        let mut second = demo_snapshot(1);
        // Simulate an NTP step back: wall clock moves backwards while the
        // probe still reports a full one-second monotonic interval (R49).
        second.sampled_at = tm_core::Timestamp::from_millis(1);
        dashboard.ingest(second);
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));
    }

    #[test]
    fn sustained_clock_regression_does_not_accumulate_network_rates() {
        let mut regressing = dashboard();
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(0));
        assert_eq!(dashboard.network_rates(), (0, 0));
        let expected = (1_234_567, 321_456);

        // The wall clock steps back once and stays there while the probe keeps
        // producing one second of new traffic per tick (WB-CLOCK).
        for tick in 1..=4 {
            let mut snapshot = demo_snapshot(tick);
            snapshot.sampled_at = tm_core::Timestamp::from_millis(1);
            dashboard.ingest(snapshot);
            assert_eq!(
                dashboard.network_rates(),
                expected,
                "tick {tick} must not accumulate an obsolete baseline"
            );
        }

        // The same holds when the clock keeps drifting further backwards.
        regressing.ingest(demo_snapshot(0));
        let base = demo_snapshot(0).sampled_at.unix_millis;
        for tick in 1..=4 {
            let mut snapshot = demo_snapshot(tick);
            snapshot.sampled_at = tm_core::Timestamp::from_millis(base - tick * 1_000);
            regressing.ingest(snapshot);
            assert_eq!(
                regressing.network_rates(),
                expected,
                "progressively regressing tick {tick} must not accumulate an obsolete baseline"
            );
        }
    }

    #[test]
    fn sustained_clock_regression_clears_transient_status() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(0));
        dashboard.set_status("直近の取得失敗", true);
        assert!(dashboard.status().is_some_and(|status| status.is_error));

        for tick in 1..=4 {
            let mut snapshot = demo_snapshot(tick);
            snapshot.sampled_at = tm_core::Timestamp::from_millis(1);
            dashboard.ingest(snapshot);
            assert!(
                dashboard.status().is_none(),
                "a newer sample in a stepped-back clock era must clear the transient error (tick {tick})"
            );
        }

        // A genuinely older sample (lower counters *and* older clock) still
        // preserves the error: the late-arrival contract is unchanged.
        dashboard.set_status("直近の取得失敗", true);
        let mut older = demo_snapshot(0);
        older.sampled_at = tm_core::Timestamp::from_millis(0);
        dashboard.ingest(older);
        assert!(dashboard.status().is_some_and(|status| status.is_error));
    }

    #[test]
    fn forward_progress_after_clock_rebase_reports_normal_rates() {
        let mut dashboard = dashboard();
        let mut first = demo_snapshot(0);
        first.sampled_at = tm_core::Timestamp::from_millis(1);
        dashboard.ingest(first);
        assert_eq!(dashboard.network_rates(), (0, 0));

        let mut next = demo_snapshot(1);
        next.sampled_at = tm_core::Timestamp::from_millis(1_001);
        dashboard.ingest(next);
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));

        let mut later = demo_snapshot(2);
        later.sampled_at = tm_core::Timestamp::from_millis(2_001);
        dashboard.ingest(later);
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));
    }

    #[test]
    fn new_interface_does_not_spike_the_network_rate() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 3); // baseline: tick 2, steady traffic
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));

        // A physical interface appears with large boot-time counters. The
        // aggregate jumps by 50 GB/20 GB even though no traffic moved.
        dashboard.ingest(snapshot_with_usb0(3, 50_000_000_000, 20_000_000_000));
        assert_eq!(
            dashboard.network_rates(),
            (0, 0),
            "the hot-plug frame must re-baseline instead of reporting the new IF's boot counter"
        );

        // With the interface set stable again, only real traffic is reported.
        dashboard.ingest(snapshot_with_usb0(4, 50_000_000_000, 20_000_000_000));
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));
    }

    #[test]
    fn removed_interface_rebaselines_without_a_negative_rate() {
        let mut dashboard = dashboard();
        dashboard.ingest(snapshot_with_usb0(0, 50_000_000_000, 20_000_000_000));
        assert_eq!(dashboard.network_rates(), (0, 0));
        dashboard.ingest(snapshot_with_usb0(1, 50_000_000_000, 20_000_000_000));
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));

        // usb0 disappears: totals fall below the old baseline. The saturated
        // subtraction already yielded (0, 0) here; the set-change guard must
        // preserve that result and move the baseline to the reduced totals.
        dashboard.ingest(demo_snapshot(2));
        assert_eq!(dashboard.network_rates(), (0, 0));
        dashboard.ingest(demo_snapshot(3));
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));
    }

    #[test]
    fn late_snapshot_preserves_the_latest_transient_error() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(2));
        dashboard.set_status("直近の取得失敗", true);
        let before = dashboard.status().expect("transient error").clone();
        assert!(before.is_error);
        assert!(!before.persistent);

        // A sample taken before the newest one arrives out of order.
        let late = demo_snapshot(1);
        assert!(late.sampled_at < dashboard.snapshot().unwrap().sampled_at);
        dashboard.ingest(late);

        let after = dashboard
            .status()
            .expect("a late arrival must not clear the transient error");
        assert_eq!(*after, before);

        // A persistent notice is likewise untouched by a late arrival
        // (SECURITY §5): only an explicit set/clear may replace it.
        dashboard.set_persistent_status("起動時の警告");
        dashboard.ingest(demo_snapshot(0));
        let persistent = dashboard.status().expect("persistent survives");
        assert!(persistent.persistent);
        assert_eq!(
            persistent.text,
            format!("{STATUS_PREFIX_ERROR} 起動時の警告")
        );
    }

    #[test]
    fn late_snapshot_does_not_move_the_network_baseline() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(1)); // baseline becomes tick 1 counters
        assert_eq!(dashboard.network_rates(), (0, 0));
        dashboard.ingest(demo_snapshot(2)); // one tick of traffic since tick 1
        let expected = (1_234_567, 321_456);
        assert_eq!(dashboard.network_rates(), expected);

        // An out-of-order sample carrying older counters must not become the
        // new baseline, otherwise the next fresh sample would measure two
        // ticks of traffic from tick 0 and report twice the real rate.
        dashboard.ingest(demo_snapshot(0));

        dashboard.ingest(demo_snapshot(3));
        assert_eq!(
            dashboard.network_rates(),
            expected,
            "rate must still be measured from the newest baseline"
        );
    }

    #[test]
    fn late_snapshot_with_equal_counters_keeps_rates_and_history() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(1)); // baseline tick 1
        dashboard.ingest(demo_snapshot(2)); // one tick of traffic
        let expected_rate = (1_234_567, 321_456);
        assert_eq!(dashboard.network_rates(), expected_rate);
        let history_rx = dashboard.history().network_rx_rate.to_vec();
        let history_tx = dashboard.history().network_tx_rate.to_vec();
        let history_len = dashboard.history().len();

        dashboard.set_status("直近の取得失敗", true);

        // Identical counters to the newest accepted baseline, but an older
        // clock: equal counters are not progress, so this is a late arrival
        // (not a wall-clock rebase). Its rate would compute to a spurious 0,
        // which must neither overwrite `network_rates` nor be appended to
        // `history` (R2-BV01). The transient error must also survive (the
        // existing late_snapshot_* contract).
        let mut late = demo_snapshot(2);
        late.sampled_at = tm_core::Timestamp::from_millis(late.sampled_at.unix_millis - 2_000);
        assert_eq!(late.network_totals(), demo_snapshot(2).network_totals());
        assert!(late.sampled_at < dashboard.snapshot().unwrap().sampled_at);
        dashboard.ingest(late);

        assert_eq!(dashboard.network_rates(), expected_rate);
        assert_eq!(dashboard.history().len(), history_len);
        assert_eq!(dashboard.history().network_rx_rate.to_vec(), history_rx);
        assert_eq!(dashboard.history().network_tx_rate.to_vec(), history_tx);
        assert!(
            history_rx.last().is_some_and(|&rx| rx > 0),
            "a late arrival must not write a 0 spike into the rate history"
        );
        assert!(
            dashboard.status().is_some_and(|status| status.is_error),
            "a late arrival must not clear the transient error"
        );
    }

    #[test]
    fn late_snapshot_keeps_an_explicitly_cleared_selection() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(2));
        dashboard.apply(Command::Select(None));
        assert_eq!(dashboard.selected_key(), None);

        // Re-syncing against the late snapshot must not auto-select a row.
        dashboard.ingest(demo_snapshot(1));
        assert_eq!(dashboard.selected_key(), None);
    }

    #[test]
    fn idle_snapshot_with_older_timestamp_is_late_and_keeps_baseline() {
        let mut dashboard = dashboard();
        let current = demo_snapshot(3);
        let current_at = current.sampled_at;
        let current_totals = current.network_totals();
        dashboard.ingest(current);
        assert_eq!(dashboard.network_rates(), (0, 0));
        let baseline_interfaces = dashboard.last_network_interfaces.clone();

        dashboard.set_status("直近の取得失敗", true);
        assert!(dashboard.status().is_some_and(|status| status.is_error));

        // An idle delayed sample: `usb0` carries zero bytes so the cumulative
        // totals are unchanged, but sampled_at is older and the physical-IF set
        // differs. Equal counters are not progress, so this stays late instead
        // of being mistaken for a clock step back and rebased (SB-CLOCKFIX).
        let mut stale = snapshot_with_usb0(3, 0, 0);
        stale.sampled_at = tm_core::Timestamp::from_millis(current_at.unix_millis - 2_000);
        assert_eq!(stale.network_totals(), current_totals);
        assert!(stale.sampled_at < current_at);
        dashboard.ingest(stale);

        // The transient error, high-water mark, network baseline and IF set are
        // all preserved: none may be rolled back by the stale sample.
        assert!(
            dashboard.status().is_some_and(|status| status.is_error),
            "an idle late sample must not clear the newest transient error"
        );
        assert_eq!(dashboard.last_ingested_at, Some(current_at));
        assert_eq!(dashboard.last_network, Some(current_totals));
        assert_eq!(dashboard.last_network_interfaces, baseline_interfaces);

        // The next fresh sample still reports one tick of traffic from the
        // preserved baseline. Had the stale IF set been accepted, this frame
        // would look like a set change and report (0, 0) instead (WC-IFHOT).
        dashboard.ingest(demo_snapshot(4));
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));
    }

    #[test]
    fn advancing_counters_still_rebase_a_regressed_timestamp() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(1));
        dashboard.set_status("直近の取得失敗", true);

        // The clock steps back while the network stays active: both counters
        // advance, so this really is a new sample in a stepped-back clock era.
        // It must keep the 6c035fc contract and be rebased (WB-CLOCK).
        let mut regressed = demo_snapshot(2);
        regressed.sampled_at = tm_core::Timestamp::from_millis(1);
        let regressed_at = regressed.sampled_at;
        let regressed_totals = regressed.network_totals();
        assert!(regressed_at < dashboard.last_ingested_at.expect("high-water mark"));
        assert!(regressed_totals.0 > dashboard.last_network.expect("baseline").0);
        dashboard.ingest(regressed);

        assert!(
            dashboard.status().is_none(),
            "a genuinely newer sample must still clear the transient error"
        );
        assert_eq!(dashboard.last_ingested_at, Some(regressed_at));
        assert_eq!(dashboard.last_network, Some(regressed_totals));
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));
    }

    #[test]
    fn rebased_clock_regression_still_updates_rates_and_history() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(1)); // baseline tick 1: rate (0, 0)
        let history_before = dashboard.history().len();

        // The clock steps back, but the counters strictly advance: this is a
        // genuine new sample in the stepped-back era, not a late arrival.
        // WB-CLOCK rebases the mark/baseline, and the sample still feeds rates
        // and history just like any current sample.
        let mut regressed = demo_snapshot(2);
        regressed.sampled_at = tm_core::Timestamp::from_millis(1);
        dashboard.ingest(regressed);

        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));
        assert_eq!(dashboard.history().len(), history_before + 1);
        assert_eq!(
            dashboard.history().network_rx_rate.latest(),
            Some(&1_234_567)
        );
        assert_eq!(
            dashboard.last_ingested_at,
            Some(tm_core::Timestamp::from_millis(1))
        );
    }

    #[test]
    fn forward_progress_after_an_idle_streak_reports_normal_rates() {
        let mut dashboard = dashboard();
        let base_at = demo_snapshot(0).sampled_at;
        dashboard.ingest(demo_snapshot(0));
        assert_eq!(dashboard.network_rates(), (0, 0));

        // Idle ticks keep the counters equal while the wall clock moves
        // forward. They are current samples, never late arrivals, and must not
        // disturb the baseline.
        for tick in 1..=3 {
            let mut idle = demo_snapshot(0);
            idle.sampled_at = tm_core::Timestamp::from_millis(base_at.unix_millis + tick * 1_000);
            dashboard.ingest(idle);
            assert_eq!(dashboard.network_rates(), (0, 0));
        }

        // Traffic resumes: the rate is measured from the unchanged baseline.
        let mut moving = demo_snapshot(1);
        moving.sampled_at = tm_core::Timestamp::from_millis(base_at.unix_millis + 4_000);
        dashboard.ingest(moving);
        assert_eq!(dashboard.network_rates(), (1_234_567, 321_456));
    }

    #[test]
    fn late_snapshot_does_not_push_to_selected_cpu_history() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(2));
        dashboard.ingest(demo_snapshot(3));
        let before = dashboard.selected_cpu_values();
        assert_eq!(before.len(), 2);

        // An out-of-order late arrival must not append a stale sample to the
        // selected process's CPU history.
        let late = demo_snapshot(1);
        assert!(late.sampled_at < dashboard.last_ingested_at.expect("high-water mark"));
        dashboard.ingest(late);
        assert_eq!(dashboard.selected_cpu_values(), before);

        // The next current sample resumes appending normally.
        dashboard.ingest(demo_snapshot(4));
        assert_eq!(dashboard.selected_cpu_values().len(), 3);
    }

    #[test]
    fn ingest_prunes_exited_processes_from_collapsed_set() {
        let mut dashboard = dashboard();
        let snap0 = demo_snapshot(0);
        let live_key = snap0.processes[0].key;
        let exited_key = snap0.processes[1].key;
        dashboard.ingest(snap0);
        dashboard.apply(Command::SetTreeView(true));
        dashboard.apply(Command::ToggleTreeNode(live_key));
        dashboard.apply(Command::ToggleTreeNode(exited_key));
        assert!(dashboard.is_collapsed(live_key));
        assert!(dashboard.is_collapsed(exited_key));

        let mut snap1 = demo_snapshot(1);
        snap1.processes.retain(|p| p.key != exited_key);
        dashboard.ingest(snap1);
        assert!(dashboard.is_collapsed(live_key));
        assert!(!dashboard.is_collapsed(exited_key));
    }
}
