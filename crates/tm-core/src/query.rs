//! Sorting and filtering for the process table.
//!
//! The UI keeps the process list immutable and works with indices, so sorting
//! and filtering never clone process rows. The view-model caches the resulting
//! index vector and recomputes it only when the snapshot, the sort spec or the
//! filter actually changes.

mod filter_sort;
#[cfg(test)]
mod tests;
mod tree;
mod unicode;
mod unicode_decomp_hi;
mod unicode_decomp_lo;
mod unicode_tables;

pub use filter_sort::{
    filter_and_sort, normalise_percent, Filter, SortDirection, SortKey, SortSpec,
};
pub use tree::{flatten_process_tree, ProcessTreeRow};
