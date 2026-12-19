use std::borrow::Cow;
use std::cmp::Ordering;

use crate::model::{ProcessSnapshot, ProcessStatus};

use super::unicode::{cmp_ignore_case, nfc_fold_cow};

/// Column the process table is sorted by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SortKey {
    /// CPU usage.
    #[default]
    Cpu,
    /// Resident memory.
    Memory,
    /// Virtual memory (address space).
    VirtualMemory,
    /// Numeric PID.
    Pid,
    /// Process name (case-insensitive).
    Name,
    /// Owning user (case-insensitive).
    User,
    /// Scheduler state.
    Status,
    /// Thread count.
    Threads,
    /// Process start time.
    StartTime,
}

impl SortKey {
    /// Japanese column label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Memory => "メモリ",
            Self::VirtualMemory => "仮想メモリ",
            Self::Pid => "PID",
            Self::Name => "名前",
            Self::User => "ユーザー",
            Self::Status => "状態",
            Self::Threads => "スレッド",
            Self::StartTime => "起動時刻",
        }
    }

    /// Direction that makes sense as the first click for this column.
    pub const fn default_direction(self) -> SortDirection {
        match self {
            Self::Cpu | Self::Memory | Self::VirtualMemory => SortDirection::Descending,
            _ => SortDirection::Ascending,
        }
    }
}

/// Sort direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SortDirection {
    /// Smallest first.
    #[default]
    Ascending,
    /// Largest first.
    Descending,
}

impl SortDirection {
    /// Returns the opposite direction.
    pub const fn flipped(self) -> Self {
        match self {
            Self::Ascending => Self::Descending,
            Self::Descending => Self::Ascending,
        }
    }

    /// Arrow glyph for headers.
    pub const fn arrow(self) -> &'static str {
        match self {
            Self::Ascending => "▲",
            Self::Descending => "▼",
        }
    }
}

/// Which column and direction the table is sorted by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SortSpec {
    /// Active column.
    pub key: SortKey,
    /// Active direction.
    pub direction: SortDirection,
}

impl Default for SortSpec {
    fn default() -> Self {
        Self {
            key: SortKey::Cpu,
            direction: SortDirection::Descending,
        }
    }
}

impl SortSpec {
    /// Builds a spec using the column's default direction.
    pub fn new(key: SortKey) -> Self {
        Self {
            key,
            direction: key.default_direction(),
        }
    }

    /// Click behaviour: same column flips direction, another column resets to
    /// that column's default direction.
    pub fn toggle(&mut self, key: SortKey) {
        if self.key == key {
            self.direction = self.direction.flipped();
        } else {
            *self = Self::new(key);
        }
    }
}

/// Process table filter.
///
/// `text` is a whitespace-separated AND query matched against name, command
/// line, user name and PID, case-insensitively. Empty fields mean "no filter".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    /// Free-text query.
    pub text: String,
    /// Exact user name (case-insensitive).
    pub user: Option<String>,
    /// Exact scheduler state.
    pub status: Option<ProcessStatus>,
    /// Minimum CPU percentage. Non-finite thresholds are ignored by
    /// [`Filter::matches`] instead of silently hiding every row.
    pub min_cpu_percent: Option<f32>,
    /// Minimum resident memory in bytes.
    pub min_memory_bytes: Option<u64>,
    /// Minimum virtual memory in bytes.
    pub min_virtual_memory_bytes: Option<u64>,
}

impl Filter {
    /// Returns `true` when any filter field is set.
    pub fn is_active(&self) -> bool {
        !self.text.trim().is_empty()
            || self.user.is_some()
            || self.status.is_some()
            || self.min_cpu_percent.is_some()
            || self.min_memory_bytes.is_some()
            || self.min_virtual_memory_bytes.is_some()
    }

    /// Returns `true` when the process passes every active filter.
    pub fn matches(&self, process: &ProcessSnapshot) -> bool {
        CompiledFilter::new(self).matches(process)
    }
}

/// Pre-folded representation of a [`Filter`] reused across every row in a
/// [`filter_and_sort`] pass so query tokens and user filters are normalised
/// once per query instead of once per process.
struct CompiledFilter<'a> {
    min_cpu_percent: Option<f32>,
    min_memory_bytes: Option<u64>,
    min_virtual_memory_bytes: Option<u64>,
    status: Option<ProcessStatus>,
    user: Option<Cow<'a, str>>,
    tokens: Vec<(&'a str, Cow<'a, str>)>,
}

impl<'a> CompiledFilter<'a> {
    fn new(filter: &'a Filter) -> Self {
        let query = filter.text.trim();
        let tokens = if query.is_empty() {
            Vec::new()
        } else {
            query
                .split_whitespace()
                .map(|token| (token, nfc_fold_cow(token)))
                .collect()
        };
        Self {
            min_cpu_percent: filter.min_cpu_percent.filter(|min_cpu| min_cpu.is_finite()),
            min_memory_bytes: filter.min_memory_bytes,
            min_virtual_memory_bytes: filter.min_virtual_memory_bytes,
            status: filter.status,
            user: filter.user.as_deref().map(nfc_fold_cow),
            tokens,
        }
    }

    fn matches(&self, process: &ProcessSnapshot) -> bool {
        if let Some(min_cpu) = self.min_cpu_percent {
            // Normalise the process value only: a negative threshold (e.g. -1.0)
            // must still match processes displayed as 0.0%. Non-finite
            // thresholds were already filtered out in `CompiledFilter::new`.
            if normalise_percent(process.cpu_percent) < min_cpu {
                return false;
            }
        }
        if let Some(min_memory) = self.min_memory_bytes {
            if process.memory_bytes < min_memory {
                return false;
            }
        }
        if let Some(min_virtual_memory) = self.min_virtual_memory_bytes {
            if process.virtual_memory_bytes < min_virtual_memory {
                return false;
            }
        }
        if let Some(status) = self.status {
            if process.status != status {
                return false;
            }
        }
        if let Some(expected_user) = &self.user {
            if !process.user.as_deref().is_some_and(|process_user| {
                nfc_fold_cow(process_user).as_ref() == expected_user.as_ref()
            }) {
                return false;
            }
        }

        if self.tokens.is_empty() {
            return true;
        }
        let name = nfc_fold_cow(&process.name);
        let command = nfc_fold_cow(&process.command);
        let user = process.user.as_deref().map(nfc_fold_cow);
        let pid = process.key.pid.to_string();
        self.tokens.iter().all(|(token, folded_token)| {
            let folded_token: &str = folded_token;
            name.contains(folded_token)
                || command.contains(folded_token)
                || user
                    .as_deref()
                    .is_some_and(|user| user.contains(folded_token))
                || pid.contains(token)
        })
    }
}

/// Filters and sorts a process list, returning indices into `processes`.
///
/// The tie-breaker is always the numeric PID ascending, which makes the table
/// order deterministic even when many rows share the same CPU percentage.
pub fn filter_and_sort(
    processes: &[ProcessSnapshot],
    filter: &Filter,
    sort: SortSpec,
) -> Vec<usize> {
    let compiled = CompiledFilter::new(filter);
    let mut indices: Vec<usize> = processes
        .iter()
        .enumerate()
        .filter(|(_, process)| compiled.matches(process))
        .map(|(index, _)| index)
        .collect();

    if indices.len() <= 1 {
        return indices;
    }

    match sort.key {
        SortKey::Name | SortKey::User => {
            // Text columns fold once per surviving process instead of once per
            // comparison (O(k log k)) or across filtered-out rows (O(n)).
            let mut keyed: Vec<(usize, Cow<'_, str>)> = indices
                .iter()
                .map(|&index| {
                    let text = match sort.key {
                        SortKey::Name => processes[index].name.as_str(),
                        SortKey::User => processes[index].user.as_deref().unwrap_or(""),
                        _ => unreachable!(),
                    };
                    (index, nfc_fold_cow(text))
                })
                .collect();

            keyed.sort_by(|&(left_idx, ref left_key), &(right_idx, ref right_key)| {
                let ordering = left_key.as_ref().cmp(right_key.as_ref());
                let ordering = match sort.direction {
                    SortDirection::Ascending => ordering,
                    SortDirection::Descending => ordering.reverse(),
                };
                ordering.then_with(|| {
                    processes[left_idx]
                        .key
                        .pid
                        .cmp(&processes[right_idx].key.pid)
                })
            });

            for (slot, (index, _)) in indices.iter_mut().zip(keyed) {
                *slot = index;
            }
        }
        _ => {
            indices.sort_by(|&left, &right| {
                let ordering = compare(&processes[left], &processes[right], sort.key);
                let ordering = match sort.direction {
                    SortDirection::Ascending => ordering,
                    SortDirection::Descending => ordering.reverse(),
                };
                ordering.then_with(|| processes[left].key.pid.cmp(&processes[right].key.pid))
            });
        }
    }
    indices
}

/// Normalises a percentage the same way the UI displays it.
///
/// Non-finite values and negative values (including `-0.0`, whose sign bit
/// survives `clamp`) become positive zero. Callers that sort or filter CPU
/// percentages must use this so their decisions match the rendered `0.0%`.
pub fn normalise_percent(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

/// Compares percentages the same way the chart history and the formatter treat
/// them: non-finite and negative values are displayed as zero, so they must
/// sort as zero rather than jump to the front via `f32::total_cmp`.
fn cmp_percent(left: f32, right: f32) -> Ordering {
    normalise_percent(left).total_cmp(&normalise_percent(right))
}

pub(super) fn compare(left: &ProcessSnapshot, right: &ProcessSnapshot, key: SortKey) -> Ordering {
    match key {
        SortKey::Cpu => cmp_percent(left.cpu_percent, right.cpu_percent),
        SortKey::Memory => left.memory_bytes.cmp(&right.memory_bytes),
        SortKey::VirtualMemory => left.virtual_memory_bytes.cmp(&right.virtual_memory_bytes),
        SortKey::Pid => left.key.pid.cmp(&right.key.pid),
        SortKey::Name => cmp_ignore_case(&left.name, &right.name),
        SortKey::User => cmp_ignore_case(
            left.user.as_deref().unwrap_or(""),
            right.user.as_deref().unwrap_or(""),
        ),
        SortKey::Status => left.status.id().cmp(right.status.id()),
        SortKey::Threads => left.threads.unwrap_or(0).cmp(&right.threads.unwrap_or(0)),
        SortKey::StartTime => left.key.start_time_secs.cmp(&right.key.start_time_secs),
    }
}

// ---------------------------------------------------------------------------
// Self-contained Unicode NFC (UAX #15, Unicode 16.0).
