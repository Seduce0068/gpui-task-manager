use crate::model::ProcessSnapshot;

/// A row in a flattened process tree view.
///
/// `index` points into the original process slice. `depth` is 0 for root
/// processes (no parent present in the selected snapshot subset).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessTreeRow {
    /// Index into the source process slice.
    pub index: usize,
    /// Nesting depth from a root process.
    pub depth: usize,
    /// Whether this process has child processes in the flattened tree.
    pub has_children: bool,
}

/// Flattens selected process indices into depth-first tree order.
///
/// Parent-child relationships are resolved by matching [`ProcessSnapshot::parent_pid`]
/// to a PID present among `indices` in `processes`. If a parent is missing from
/// the selected subset, the process becomes a root. Sibling order preserves the
/// order of `indices` (typically the result of [`super::filter_and_sort`]).
///
/// When a process key is present in `collapsed`, its descendants are omitted from
/// the returned rows while the node remains marked as having children.
pub fn flatten_process_tree(
    processes: &[ProcessSnapshot],
    indices: &[usize],
    collapsed: &std::collections::HashSet<crate::model::ProcessKey>,
) -> Vec<ProcessTreeRow> {
    use std::collections::{HashMap, HashSet};

    let selected: HashSet<usize> = indices.iter().copied().collect();
    let pid_to_index: HashMap<u32, usize> = indices
        .iter()
        .copied()
        .filter_map(|idx| processes.get(idx).map(|p| (p.key.pid, idx)))
        .collect();

    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut roots: Vec<usize> = Vec::new();

    for &idx in indices {
        let Some(process) = processes.get(idx) else {
            continue;
        };
        let parent_idx = process
            .parent_pid
            .and_then(|ppid| pid_to_index.get(&ppid).copied())
            .filter(|&pidx| pidx != idx && selected.contains(&pidx));
        match parent_idx {
            Some(pidx) => children.entry(pidx).or_default().push(idx),
            None => roots.push(idx),
        }
    }

    // Iterative DFS avoids call-stack overflow on deep linear parent chains.
    #[allow(clippy::too_many_arguments)]
    fn walk_iterative(
        start_idx: usize,
        processes: &[ProcessSnapshot],
        children: &std::collections::HashMap<usize, Vec<usize>>,
        collapsed: &std::collections::HashSet<crate::model::ProcessKey>,
        visited: &mut HashSet<usize>,
        ignore_collapsed: bool,
        stack: &mut Vec<(usize, usize, bool)>,
        out: &mut Vec<ProcessTreeRow>,
    ) {
        stack.push((start_idx, 0, true));
        while let Some((idx, depth, emit)) = stack.pop() {
            // A malformed snapshot can contain a parent cycle; never visit a node
            // twice so the walk terminates and every process stays visible.
            if !visited.insert(idx) {
                continue;
            }
            let child_list = children.get(&idx);
            let has_children = child_list.is_some_and(|c| !c.is_empty());
            if emit {
                out.push(ProcessTreeRow {
                    index: idx,
                    depth,
                    has_children,
                });
            }
            // Always traverse the full hierarchy (even when the node is collapsed
            // or this is a marking-only pass) so `visited` accurately reflects
            // reachability. Only emission is suppressed for collapsed children.
            if let Some(child_list) = child_list {
                let is_collapsed = !ignore_collapsed
                    && processes
                        .get(idx)
                        .is_some_and(|process| collapsed.contains(&process.key));
                let child_emit = emit && !is_collapsed;
                let child_depth = depth.saturating_add(1);
                for &child in child_list.iter().rev() {
                    stack.push((child, child_depth, child_emit));
                }
            }
        }
    }

    let mut out = Vec::with_capacity(indices.len());
    let mut visited = HashSet::with_capacity(indices.len());
    let mut stack = Vec::new();
    for root in roots {
        walk_iterative(
            root,
            processes,
            &children,
            collapsed,
            &mut visited,
            false,
            &mut stack,
            &mut out,
        );
    }
    // Processes trapped in a cycle have no root and would otherwise vanish.
    // Everything reachable from a root is already visited, so only those
    // stranded nodes are emitted here. Collapse is ignored on this pass:
    // a collapsed cycle member must not hide its partner from the table.
    for &idx in indices {
        walk_iterative(
            idx,
            processes,
            &children,
            collapsed,
            &mut visited,
            true,
            &mut stack,
            &mut out,
        );
    }
    out
}
