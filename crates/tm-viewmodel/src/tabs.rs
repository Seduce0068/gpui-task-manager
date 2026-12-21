//! Pure view-tab state model shared by UI shells.
//!
//! Each [`ViewTab`] captures an independent process-list view configuration
//! (filter text, sort specification, tree-view toggle, and details-panel
//! visibility). [`TabBarState`] maintains the invariant that at least one tab
//! is always open and at most [`MAX_VIEW_TABS`] tabs exist at once.

use tm_core::SortSpec;

use crate::FilterPresetId;

/// Maximum number of simultaneously open view tabs.
pub const MAX_VIEW_TABS: usize = 12;

/// Default title for the initial view tab.
pub const DEFAULT_TAB_TITLE: &str = "すべて";

/// Snapshot of a single process-list view tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewTab {
    /// Monotonically increasing unique identifier for this tab.
    pub id: u64,
    /// Display title shown in the tab strip.
    pub title: String,
    /// Free-text process filter active in this tab.
    pub filter: String,
    /// Whether any filter field (including a named preset) was active when the
    /// tab was last synced, so inactive tabs can show the same badge as the
    /// active tab.
    pub filter_active: bool,
    /// Built-in filter preset driving this tab, if any.
    pub active_preset: Option<FilterPresetId>,
    /// Active sort column and direction for this tab.
    pub sort_spec: SortSpec,
    /// Whether the process list renders as a parent-child tree.
    pub tree_view: bool,
    /// Whether the process details panel is visible.
    pub details_visible: bool,
}

impl ViewTab {
    /// Builds a fresh default tab with the given identifier and title.
    #[must_use]
    pub fn new(
        id: u64,
        title: impl Into<String>,
        sort_spec: SortSpec,
        tree_view: bool,
        details_visible: bool,
    ) -> Self {
        Self {
            id,
            title: title.into(),
            filter: String::new(),
            filter_active: false,
            active_preset: None,
            sort_spec,
            tree_view,
            details_visible,
        }
    }
}

/// Ordered collection of view tabs with an active-tab cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabBarState {
    tabs: Vec<ViewTab>,
    active_index: usize,
    next_id: u64,
}

impl Default for TabBarState {
    fn default() -> Self {
        Self::new(SortSpec::default(), false, true)
    }
}

impl TabBarState {
    /// Creates a tab bar containing a single default tab matching the initial
    /// dashboard view settings.
    #[must_use]
    pub fn new(sort_spec: SortSpec, tree_view: bool, details_visible: bool) -> Self {
        let initial = ViewTab::new(1, DEFAULT_TAB_TITLE, sort_spec, tree_view, details_visible);
        Self {
            tabs: vec![initial],
            active_index: 0,
            next_id: 2,
        }
    }

    /// Returns all open tabs in display order.
    #[must_use]
    pub fn tabs(&self) -> &[ViewTab] {
        &self.tabs
    }

    /// Returns the number of open tabs (always at least `1`).
    #[must_use]
    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    /// Always returns `false` because at least one tab must remain open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// Returns the zero-based index of the active tab.
    #[must_use]
    pub fn active_index(&self) -> usize {
        self.active_index
    }

    /// Returns the currently active tab.
    #[must_use]
    pub fn active_tab(&self) -> &ViewTab {
        &self.tabs[self.active_index]
    }

    /// Returns `true` when another tab can be added or duplicated.
    #[must_use]
    pub fn can_add(&self) -> bool {
        self.tabs.len() < MAX_VIEW_TABS
    }

    /// Returns `true` when `index` is valid and at least two tabs are open.
    #[must_use]
    pub fn can_close(&self, index: usize) -> bool {
        index < self.tabs.len() && self.tabs.len() > 1
    }

    /// Returns `true` when closing all tabs except `index` would remove at
    /// least one tab.
    #[must_use]
    pub fn can_close_others(&self, index: usize) -> bool {
        index < self.tabs.len() && self.tabs.len() > 1
    }

    /// Returns `true` when at least one tab exists to the right of `index`.
    #[must_use]
    pub fn can_close_right(&self, index: usize) -> bool {
        index.saturating_add(1) < self.tabs.len()
    }

    /// Records the live dashboard view state onto the active tab before
    /// switching away or duplicating.
    pub fn sync_active(
        &mut self,
        filter: &str,
        sort_spec: SortSpec,
        tree_view: bool,
        details_visible: bool,
    ) {
        self.sync_active_with_filter_state(
            filter,
            !filter.trim().is_empty(),
            None,
            sort_spec,
            tree_view,
            details_visible,
        );
    }

    /// Records the live dashboard view state, including whether any filter
    /// field is active and which preset drives it.
    pub fn sync_active_with_filter_state(
        &mut self,
        filter: &str,
        filter_active: bool,
        active_preset: Option<FilterPresetId>,
        sort_spec: SortSpec,
        tree_view: bool,
        details_visible: bool,
    ) {
        if let Some(tab) = self.tabs.get_mut(self.active_index) {
            tab.filter.clear();
            tab.filter.push_str(filter);
            tab.filter_active = filter_active;
            tab.active_preset = active_preset;
            tab.sort_spec = sort_spec;
            tab.tree_view = tree_view;
            tab.details_visible = details_visible;
        }
    }

    /// Activates the tab at `index` and returns it if the active tab changed.
    pub fn select(&mut self, index: usize) -> Option<&ViewTab> {
        if index >= self.tabs.len() || index == self.active_index {
            return None;
        }
        self.active_index = index;
        self.tabs.get(self.active_index)
    }

    /// Appends a fresh empty-filter tab inheriting the given view defaults and
    /// activates it. Returns `None` if [`MAX_VIEW_TABS`] has been reached.
    pub fn add_new(
        &mut self,
        sort_spec: SortSpec,
        tree_view: bool,
        details_visible: bool,
    ) -> Option<&ViewTab> {
        if !self.can_add() {
            return None;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let title = next_duplicate_title(DEFAULT_TAB_TITLE, &self.tabs);
        self.tabs.push(ViewTab::new(
            id,
            title,
            sort_spec,
            tree_view,
            details_visible,
        ));
        self.active_index = self.tabs.len() - 1;
        self.tabs.get(self.active_index)
    }

    /// Duplicates the tab at `index`, inserting the copy immediately to its
    /// right and activating it. Returns `None` if `index` is out of range or
    /// [`MAX_VIEW_TABS`] has been reached.
    pub fn duplicate(&mut self, index: usize) -> Option<&ViewTab> {
        if !self.can_add() {
            return None;
        }
        let source = self.tabs.get(index)?.clone();
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let title = next_duplicate_title(&source.title, &self.tabs);
        let insert_at = index + 1;
        let copy = ViewTab {
            id,
            title,
            filter: source.filter,
            filter_active: source.filter_active,
            active_preset: source.active_preset,
            sort_spec: source.sort_spec,
            tree_view: source.tree_view,
            details_visible: source.details_visible,
        };
        self.tabs.insert(insert_at, copy);
        self.active_index = insert_at;
        self.tabs.get(self.active_index)
    }

    /// Closes the tab at `index` if more than one tab is open.
    ///
    /// Returns `Some(active_tab)` when the active tab itself was replaced (so
    /// the caller should apply the newly active tab to the dashboard), or
    /// `None` when either the close was rejected or the active tab stayed
    /// unchanged.
    pub fn close(&mut self, index: usize) -> Option<&ViewTab> {
        if !self.can_close(index) {
            return None;
        }
        let closed_active = index == self.active_index;
        self.tabs.remove(index);
        if index < self.active_index {
            self.active_index -= 1;
        } else if self.active_index >= self.tabs.len() {
            self.active_index = self.tabs.len() - 1;
        }
        if closed_active {
            self.tabs.get(self.active_index)
        } else {
            None
        }
    }

    /// Closes every tab except `keep_index` and activates the kept tab.
    ///
    /// Returns `Some(active_tab)` when the active tab changed, or `None` when
    /// `keep_index` was out of range or already the sole tab.
    pub fn close_others(&mut self, keep_index: usize) -> Option<&ViewTab> {
        if !self.can_close_others(keep_index) {
            return None;
        }
        let active_changed = keep_index != self.active_index;
        let kept = self.tabs.swap_remove(keep_index);
        self.tabs.clear();
        self.tabs.push(kept);
        self.active_index = 0;
        if active_changed {
            self.tabs.first()
        } else {
            None
        }
    }

    /// Closes every tab strictly to the right of `index`.
    ///
    /// Returns `Some(active_tab)` when the previously active tab was closed
    /// and the active cursor moved to `index`.
    pub fn close_right(&mut self, index: usize) -> Option<&ViewTab> {
        if !self.can_close_right(index) {
            return None;
        }
        let active_changed = self.active_index > index;
        self.tabs.truncate(index.saturating_add(1));
        if active_changed {
            self.active_index = index;
            self.tabs.get(self.active_index)
        } else {
            None
        }
    }
}

/// Computes the next unique numbered title for a duplicated or added tab.
///
/// If `base` already ends with `" (<digits>)"`, that suffix is stripped before
/// choosing the lowest unused number starting at `2`.
#[must_use]
pub fn next_duplicate_title(base: &str, existing: &[ViewTab]) -> String {
    let stem = strip_copy_suffix(base);
    let mut n: usize = 2;
    loop {
        let candidate = format!("{stem} ({n})");
        if !existing.iter().any(|tab| tab.title == candidate) {
            return candidate;
        }
        n = n.saturating_add(1);
    }
}

fn strip_copy_suffix(title: &str) -> &str {
    if let Some(without_close) = title.strip_suffix(')') {
        if let Some((prefix, digits)) = without_close.rsplit_once(" (") {
            if !prefix.is_empty()
                && !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
            {
                return prefix;
            }
        }
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;
    use tm_core::{SortDirection, SortKey};

    #[test]
    fn default_tab_bar_has_single_unclosable_tab() {
        let bar = TabBarState::default();
        assert_eq!(bar.len(), 1);
        assert_eq!(bar.active_index(), 0);
        assert_eq!(bar.active_tab().title, DEFAULT_TAB_TITLE);
        assert!(!bar.can_close(0));
        assert!(!bar.can_close_others(0));
        assert!(!bar.can_close_right(0));
        assert!(bar.can_add());
    }

    #[test]
    fn duplicate_inserts_next_to_source_and_deduplicates_titles() {
        let mut bar = TabBarState::default();
        bar.sync_active(
            "firefox",
            SortSpec {
                key: SortKey::Memory,
                direction: SortDirection::Descending,
            },
            true,
            false,
        );

        let dup1 = bar.duplicate(0).expect("first duplicate should succeed");
        assert_eq!(dup1.title, "すべて (2)");
        assert_eq!(dup1.filter, "firefox");
        assert!(dup1.filter_active);
        assert_eq!(dup1.active_preset, None);
        assert!(dup1.tree_view);
        assert!(!dup1.details_visible);
        assert_eq!(bar.active_index(), 1);

        let dup2 = bar.duplicate(1).expect("second duplicate should succeed");
        assert_eq!(dup2.title, "すべて (3)");
        assert_eq!(bar.active_index(), 2);
        assert_eq!(bar.len(), 3);
    }

    #[test]
    fn preset_filter_state_survives_tab_switches_and_duplication() {
        let mut bar = TabBarState::default();
        bar.sync_active_with_filter_state(
            "",
            true,
            Some(FilterPresetId::HighCpu),
            SortSpec::default(),
            false,
            true,
        );
        let duplicate = bar.duplicate(0).expect("duplicate");
        assert!(duplicate.filter_active);
        assert_eq!(duplicate.active_preset, Some(FilterPresetId::HighCpu));

        // Whitespace-only free text is not an active filter, matching
        // `Filter::is_active()` on the dashboard.
        bar.sync_active("   ", SortSpec::default(), false, true);
        assert!(!bar.active_tab().filter_active);
        assert_eq!(bar.active_tab().active_preset, None);
    }

    #[test]
    fn tab_bar_enforces_max_view_tabs_bound() {
        let mut bar = TabBarState::default();
        for _ in 1..MAX_VIEW_TABS {
            assert!(bar.add_new(SortSpec::default(), false, true).is_some());
        }
        assert_eq!(bar.len(), MAX_VIEW_TABS);
        assert!(!bar.can_add());
        assert!(bar.add_new(SortSpec::default(), false, true).is_none());
        assert!(bar.duplicate(0).is_none());
    }

    #[test]
    fn close_adjusts_active_index_and_never_closes_last_tab() {
        let mut bar = TabBarState::default();
        bar.add_new(SortSpec::default(), false, true);
        bar.add_new(SortSpec::default(), true, true);
        assert_eq!(bar.active_index(), 2);

        // Closing a tab before active shifts active_index left without switching active tab.
        assert!(bar.close(0).is_none());
        assert_eq!(bar.active_index(), 1);
        assert_eq!(bar.len(), 2);

        // Closing the active tab activates its neighbor and returns it.
        let replacement = bar
            .close(1)
            .expect("closing active tab should return replacement");
        assert_eq!(replacement.title, "すべて (2)");
        assert_eq!(bar.active_index(), 0);
        assert_eq!(bar.len(), 1);

        // Last remaining tab cannot be closed.
        assert!(bar.close(0).is_none());
        assert_eq!(bar.len(), 1);
    }

    #[test]
    fn close_others_keeps_only_target_tab() {
        let mut bar = TabBarState::default();
        bar.add_new(SortSpec::default(), false, true);
        bar.add_new(SortSpec::default(), true, false);
        assert_eq!(bar.active_index(), 2);

        let active = bar
            .close_others(1)
            .expect("closing others on non-active tab should switch active");
        assert_eq!(active.title, "すべて (2)");
        assert_eq!(bar.len(), 1);
        assert_eq!(bar.active_index(), 0);
        assert!(!bar.can_close_others(0));
    }

    #[test]
    fn close_right_truncates_and_clamps_active_when_needed() {
        let mut bar = TabBarState::default();
        bar.add_new(SortSpec::default(), false, true);
        bar.add_new(SortSpec::default(), true, true);
        assert_eq!(bar.active_index(), 2);
        assert!(bar.can_close_right(0));
        assert!(!bar.can_close_right(2));

        let replacement = bar
            .close_right(0)
            .expect("active tab was to the right so active should clamp to 0");
        assert_eq!(replacement.title, DEFAULT_TAB_TITLE);
        assert_eq!(bar.len(), 1);
        assert_eq!(bar.active_index(), 0);
    }

    #[test]
    fn close_right_preserves_active_when_active_is_at_or_left_of_target() {
        let mut bar = TabBarState::default();
        bar.add_new(SortSpec::default(), false, true);
        bar.add_new(SortSpec::default(), true, true);
        bar.select(0);
        assert_eq!(bar.active_index(), 0);

        assert!(bar.close_right(1).is_none());
        assert_eq!(bar.len(), 2);
        assert_eq!(bar.active_index(), 0);
    }

    #[test]
    fn close_right_handles_usize_max_without_overflow_or_emptying_tabs() {
        let mut bar = TabBarState::default();
        bar.add_new(SortSpec::default(), false, true);
        assert!(!bar.can_close_right(usize::MAX));
        assert!(bar.close_right(usize::MAX).is_none());
        assert_eq!(bar.len(), 2);
        assert_eq!(bar.active_index(), 1);
    }
}
