use tm_core::{
    filter_and_sort, flatten_process_tree, ProcessKey, ProcessSnapshot, ProcessTreeRow, RingBuffer,
};

use crate::Dashboard;

impl Dashboard {
    /// Selected process identity.
    pub fn selected_key(&self) -> Option<ProcessKey> {
        self.selected
    }

    /// Selected process row, resolved against the latest snapshot.
    pub fn selected_process(&self) -> Option<&ProcessSnapshot> {
        let snapshot = self.snapshot.as_ref()?;
        snapshot.process(self.selected?)
    }

    /// CPU history of the selected process, oldest sample first (R1-I08).
    ///
    /// Values are normalised (non-finite and negative readings become zero) but
    /// are not capped at 100: a multicore process may legitimately exceed it,
    /// and the widget scales the sparkline to the observed maximum. The buffer
    /// is empty until a process is selected and the first snapshot is ingested.
    pub fn selected_cpu_history(&self) -> &RingBuffer<f32> {
        &self.selected_cpu_history
    }

    /// Copies the selected process's CPU history into a vector for rendering.
    pub fn selected_cpu_values(&self) -> Vec<f32> {
        self.selected_cpu_history.to_vec()
    }

    /// Indices into `snapshot.processes` for the rows the table shows, in display order.
    pub fn visible_indices(&self) -> &[usize] {
        &self.visible
    }

    /// Nesting depth for each visible row (0 for flat view and tree roots).
    pub fn visible_depths(&self) -> &[usize] {
        &self.visible_depths
    }

    /// Returns visible child markers aligned with `visible_indices`.
    pub fn visible_has_children(&self) -> &[bool] {
        &self.visible_has_children
    }

    /// Returns whether a process node is collapsed in tree view.
    pub fn is_collapsed(&self, key: ProcessKey) -> bool {
        self.collapsed.contains(&key)
    }

    /// Visible rows with process indices, tree depth, and child marker.
    pub fn visible_rows(&self) -> impl Iterator<Item = ProcessTreeRow> + '_ {
        self.visible
            .iter()
            .enumerate()
            .map(|(pos, &index)| ProcessTreeRow {
                index,
                depth: self.visible_depths.get(pos).copied().unwrap_or(0),
                has_children: self.visible_has_children.get(pos).copied().unwrap_or(false),
            })
    }

    /// Number of rows after filtering.
    pub fn visible_count(&self) -> usize {
        self.visible.len()
    }

    /// Position of the selected row inside the visible table.
    pub fn selected_visible_index(&self) -> Option<usize> {
        let selected = self.selected?;
        let snapshot = self.snapshot.as_ref()?;
        self.visible
            .iter()
            .position(|&index| snapshot.processes[index].key == selected)
    }

    pub(super) fn select_relative(&mut self, delta: i32) {
        if self.visible.is_empty() {
            self.selected = None;
            return;
        }
        let current = self.selected_visible_index().unwrap_or(0) as i64;
        let max = self.visible.len() as i64 - 1;
        let target = (current + delta as i64).clamp(0, max) as usize;
        if let Some(snapshot) = &self.snapshot {
            self.selected = Some(snapshot.processes[self.visible[target]].key);
            self.selection_hint = target;
        }
        self.sync_selected_cpu_history();
    }

    pub(super) fn recompute_visible(&mut self) {
        let previous_visible_count = self.visible.len();
        let Some(snapshot) = &self.snapshot else {
            self.visible.clear();
            self.visible_depths.clear();
            self.visible_has_children.clear();
            if previous_visible_count != 0 {
                self.bump_summary_generation();
            }
            return;
        };
        let base = filter_and_sort(&snapshot.processes, &self.filter, self.sort);
        if self.tree_view {
            let rows = flatten_process_tree(&snapshot.processes, &base, &self.collapsed);
            self.visible = rows.iter().map(|row| row.index).collect();
            self.visible_depths = rows.iter().map(|row| row.depth).collect();
            self.visible_has_children = rows.iter().map(|row| row.has_children).collect();
        } else {
            self.visible = base;
            self.visible_depths = vec![0; self.visible.len()];
            self.visible_has_children = vec![false; self.visible.len()];
        }
        if self.visible.len() != previous_visible_count {
            self.bump_summary_generation();
        }
        self.ensure_selection_visible();
        self.sync_selection_hint();
        self.sync_selected_cpu_history();
    }

    pub(super) fn ensure_selection_visible(&mut self) {
        // An explicitly cleared selection (`Select(None)`) must stay cleared;
        // recomputing the visible rows must not auto-select the first one.
        if self.selected.is_none() {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            self.selected = None;
            return;
        };
        if let Some(selected) = self.selected {
            if self
                .visible
                .iter()
                .any(|&index| snapshot.processes[index].key == selected)
            {
                return;
            }
        }
        self.selected = self
            .visible
            .first()
            .map(|&index| snapshot.processes[index].key);
    }

    pub(super) fn sync_selection_hint(&mut self) {
        if let Some(position) = self.selected_visible_index() {
            self.selection_hint = position;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::tests::{dashboard, ingest_ticks};
    use crate::Command;
    use tm_core::demo::demo_snapshot;
    use tm_core::{ProcessSnapshot, SortDirection, SortKey, SortSpec};

    #[test]
    fn default_sort_is_cpu_descending() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        let snapshot = dashboard.snapshot().expect("snapshot");
        let cpus: Vec<f32> = dashboard
            .visible_indices()
            .iter()
            .map(|&index| snapshot.processes[index].cpu_percent)
            .collect();
        assert!(cpus.windows(2).all(|pair| pair[0] >= pair[1]));
    }

    #[test]
    fn sorting_by_pid_is_ascending() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        dashboard.apply(Command::SetSortKey(SortKey::Pid));
        let snapshot = dashboard.snapshot().expect("snapshot");
        let pids: Vec<u32> = dashboard
            .visible_indices()
            .iter()
            .map(|&index| snapshot.processes[index].key.pid)
            .collect();
        assert!(pids.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn sorting_by_virtual_memory_defaults_to_descending() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        dashboard.apply(Command::SetSortKey(SortKey::VirtualMemory));
        let spec = dashboard.sort_spec();
        assert_eq!(spec.key, SortKey::VirtualMemory);
        assert_eq!(spec.direction, SortDirection::Descending);
        assert_eq!(spec.direction.arrow(), SortDirection::Descending.arrow());
        assert_eq!(spec.key.label(), "仮想メモリ");
        let snapshot = dashboard.snapshot().expect("snapshot");
        let values: Vec<u64> = dashboard
            .visible_indices()
            .iter()
            .map(|&index| snapshot.processes[index].virtual_memory_bytes)
            .collect();
        assert!(values.windows(2).all(|pair| pair[0] >= pair[1]));
    }

    #[test]
    fn filter_reduces_visible_rows() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        dashboard.apply(Command::SetFilterText("firefox".to_string()));
        assert_eq!(dashboard.visible_count(), 1);
        assert_eq!(
            dashboard.visible_indices().len(),
            1,
            "filter should keep one row"
        );
        dashboard.apply(Command::ClearFilter);
        assert!(dashboard.visible_count() > 1);
    }

    #[test]
    fn virtual_memory_filter_limits_visible_rows_and_clears() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        let snapshot = dashboard.snapshot().expect("snapshot").clone();
        let max_vm = snapshot
            .processes
            .iter()
            .map(|process| process.virtual_memory_bytes)
            .max()
            .expect("processes");
        let min_vm = snapshot
            .processes
            .iter()
            .map(|process| process.virtual_memory_bytes)
            .min()
            .expect("processes");

        dashboard.apply(Command::SetMinVirtualMemoryBytes(Some(max_vm)));
        assert_eq!(dashboard.filter().min_virtual_memory_bytes, Some(max_vm));
        assert!(dashboard.filter().is_active());
        assert_eq!(
            dashboard.visible_count(),
            snapshot
                .processes
                .iter()
                .filter(|process| process.virtual_memory_bytes >= max_vm)
                .count()
        );

        dashboard.apply(Command::SetMinVirtualMemoryBytes(None));
        assert_eq!(dashboard.filter().min_virtual_memory_bytes, None);
        assert!(!dashboard.filter().is_active());
        assert_eq!(dashboard.visible_count(), snapshot.processes.len());

        // Both the dedicated clear and ClearFilter must reset the threshold.
        dashboard.apply(Command::SetMinVirtualMemoryBytes(Some(min_vm)));
        dashboard.apply(Command::ClearFilter);
        assert_eq!(dashboard.filter().min_virtual_memory_bytes, None);
        assert_eq!(dashboard.visible_count(), snapshot.processes.len());
    }

    #[test]
    fn selection_survives_snapshots_and_moves_relative() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        dashboard.apply(Command::SelectRelative(1));
        let first = dashboard.selected_key().expect("selected");
        ingest_ticks(&mut dashboard, 1);
        assert_eq!(dashboard.selected_key(), Some(first));
        dashboard.apply(Command::SelectRelative(1));
        assert_ne!(dashboard.selected_key(), Some(first));
    }

    #[test]
    fn clearing_selection_stays_cleared_across_recompute_and_ingest() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(0));
        assert!(dashboard.selected_key().is_some());

        dashboard.apply(Command::Select(None));
        assert_eq!(dashboard.selected_key(), None);
        // Both re-sync paths must respect the explicit clear (R29 audit).
        dashboard.apply(Command::SetSortKey(SortKey::Pid));
        assert_eq!(dashboard.selected_key(), None);
        dashboard.ingest(demo_snapshot(1));
        assert_eq!(dashboard.selected_key(), None);
        dashboard.apply(Command::SetFilterText("abc".into()));
        assert_eq!(dashboard.selected_key(), None);
    }

    #[test]
    fn selection_falls_back_when_process_disappears() {
        let mut dashboard = dashboard();
        let mut snapshot = demo_snapshot(0);
        snapshot.processes.truncate(3);
        dashboard.ingest(snapshot);
        let selected = dashboard.selected_key().expect("selection");
        let mut next = demo_snapshot(1);
        next.processes.retain(|process| process.key != selected);
        dashboard.ingest(next);
        assert!(dashboard.selected_key().is_some());
        assert!(dashboard.selected_process().is_some());
    }

    #[test]
    fn selection_falls_back_to_the_same_row_position() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(0));
        dashboard.apply(Command::SelectRelative(2));
        let visible = dashboard.visible_indices().to_vec();
        assert!(visible.len() > 3, "need at least four rows for this test");

        let old_key = dashboard.selected_key().expect("selection");
        let position = dashboard
            .selected_visible_index()
            .expect("selected row position");
        assert_eq!(position, 2);
        // The process that will take the vacated slot at the same row index.
        let expected = dashboard.snapshot.as_ref().unwrap().processes[visible[3]].key;

        let mut next = demo_snapshot(1);
        next.processes.retain(|process| process.key != old_key);
        dashboard.ingest(next);

        // The vanished selection must fall back to the row that now occupies
        // the same position, not jump to the top of the list.
        assert_eq!(dashboard.selected_key(), Some(expected));
    }

    #[test]
    fn sort_spec_and_details_can_be_restored_exactly() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        let spec = SortSpec {
            key: SortKey::Name,
            direction: SortDirection::Ascending,
        };
        dashboard.apply(Command::SetSortSpec(spec));
        assert_eq!(dashboard.sort_spec(), spec);
        dashboard.apply(Command::SetDetailsVisible(false));
        assert!(!dashboard.details_visible());
        dashboard.apply(Command::SetDetailsVisible(true));
        assert!(dashboard.details_visible());
    }

    #[test]
    fn custom_snapshot_keeps_selection_valid() {
        let mut dashboard = dashboard();
        let mut snapshot = demo_snapshot(0);
        snapshot.processes = vec![ProcessSnapshot {
            key: ProcessKey::new(50, 10),
            name: "only".to_string(),
            cpu_percent: 1.0,
            ..ProcessSnapshot::default()
        }];
        dashboard.ingest(snapshot);
        assert_eq!(dashboard.selected_key(), Some(ProcessKey::new(50, 10)));
        assert_eq!(dashboard.visible_count(), 1);
    }

    #[test]
    fn tree_view_flattens_process_hierarchy() {
        let mut dashboard = dashboard();
        let mut snapshot = demo_snapshot(0);
        let parent = ProcessKey::new(100, 10);
        let child = ProcessKey::new(101, 11);
        let grandchild = ProcessKey::new(102, 12);
        snapshot.processes = vec![
            ProcessSnapshot {
                key: parent,
                parent_pid: None,
                name: "parent".to_string(),
                command: "parent".to_string(),
                cpu_percent: 1.0,
                ..ProcessSnapshot::default()
            },
            ProcessSnapshot {
                key: child,
                parent_pid: Some(parent.pid),
                name: "child".to_string(),
                command: "child".to_string(),
                cpu_percent: 2.0,
                ..ProcessSnapshot::default()
            },
            ProcessSnapshot {
                key: grandchild,
                parent_pid: Some(child.pid),
                name: "grandchild".to_string(),
                command: "grandchild".to_string(),
                cpu_percent: 3.0,
                ..ProcessSnapshot::default()
            },
        ];
        dashboard.ingest(snapshot);
        dashboard.apply(Command::SetSortSpec(SortSpec {
            key: SortKey::Pid,
            direction: SortDirection::Ascending,
        }));
        dashboard.apply(Command::SetTreeView(true));
        assert!(dashboard.tree_view());
        assert_eq!(dashboard.visible_indices(), &[0, 1, 2]);
        assert_eq!(dashboard.visible_depths(), &[0, 1, 2]);
        let rows: Vec<_> = dashboard.visible_rows().collect();
        assert_eq!(rows[0].index, 0);
        assert!(rows[0].has_children);
        assert_eq!(rows[1].index, 1);
        assert!(rows[1].has_children);
        assert_eq!(rows[2].index, 2);
        assert!(!rows[2].has_children);

        dashboard.apply(Command::ToggleTreeView);
        assert!(!dashboard.tree_view());
        assert_eq!(dashboard.visible_depths(), &[0, 0, 0]);
        assert!(dashboard.visible_rows().all(|row| !row.has_children));
    }

    #[test]
    fn set_tree_view_recomputes_visible_rows() {
        let mut dashboard = dashboard();
        let mut snapshot = demo_snapshot(0);
        snapshot.processes = vec![
            ProcessSnapshot {
                key: ProcessKey::new(10, 1),
                parent_pid: None,
                name: "root".to_string(),
                command: "root".to_string(),
                ..ProcessSnapshot::default()
            },
            ProcessSnapshot {
                key: ProcessKey::new(11, 2),
                parent_pid: Some(10),
                name: "leaf".to_string(),
                command: "leaf".to_string(),
                ..ProcessSnapshot::default()
            },
        ];
        dashboard.ingest(snapshot);
        dashboard.apply(Command::SetSortSpec(SortSpec {
            key: SortKey::Pid,
            direction: SortDirection::Ascending,
        }));
        assert_eq!(dashboard.visible_depths(), &[0, 0]);
        dashboard.apply(Command::SetTreeView(true));
        assert_eq!(dashboard.visible_depths(), &[0, 1]);
    }

    #[test]
    fn toggle_tree_node_collapses_children() {
        let mut dashboard = dashboard();
        let mut snapshot = demo_snapshot(0);
        let parent = ProcessKey::new(100, 10);
        let child = ProcessKey::new(101, 11);
        snapshot.processes = vec![
            ProcessSnapshot {
                key: parent,
                parent_pid: None,
                name: "parent".to_string(),
                command: "parent".to_string(),
                ..ProcessSnapshot::default()
            },
            ProcessSnapshot {
                key: child,
                parent_pid: Some(parent.pid),
                name: "child".to_string(),
                command: "child".to_string(),
                ..ProcessSnapshot::default()
            },
        ];
        dashboard.ingest(snapshot);
        dashboard.apply(Command::SetSortSpec(SortSpec {
            key: SortKey::Pid,
            direction: SortDirection::Ascending,
        }));
        dashboard.apply(Command::SetTreeView(true));
        assert_eq!(dashboard.visible_indices(), &[0, 1]);
        assert!(dashboard.visible_rows().next().unwrap().has_children);

        dashboard.apply(Command::ToggleTreeNode(parent));
        assert!(dashboard.is_collapsed(parent));
        assert_eq!(dashboard.visible_indices(), &[0]);
        let row = dashboard.visible_rows().next().unwrap();
        assert_eq!(row.index, 0);
        assert!(row.has_children);

        dashboard.apply(Command::ToggleTreeNode(parent));
        assert!(!dashboard.is_collapsed(parent));
        assert_eq!(dashboard.visible_indices(), &[0, 1]);
    }
}
