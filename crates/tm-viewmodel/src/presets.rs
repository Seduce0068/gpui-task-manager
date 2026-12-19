use tm_core::{Filter, ProcessStatus};

//
// ADR-012 deliberately keeps filters out of the persisted `Settings`: a filter
// describes "the work right now", not a display preference, and restoring one
// at startup would hide processes without explanation. These presets are therefore
// built-in, in-memory values only. They are never written to disk and never
// become part of the settings schema.

/// CPU threshold used by the "高 CPU" preset, in percent.
pub const PRESET_HIGH_CPU_PERCENT: f32 = 50.0;
/// Resident-memory threshold used by the "高メモリ" preset (256 MiB).
pub const PRESET_HIGH_MEMORY_BYTES: u64 = 256 * 1024 * 1024;
/// Virtual-memory threshold used by the "大きな仮想メモリ" preset (1 GiB).
pub const PRESET_LARGE_VIRTUAL_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;

/// Stable identity of a built-in filter preset (R1-I06).
///
/// A small `Copy` enum (rather than the [`Filter`] itself) keeps
/// [`crate::Command::ApplyFilterPreset`] cheap, `Eq` and safe to compare in tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FilterPresetId {
    /// No filtering at all.
    All,
    /// Processes using at least [`PRESET_HIGH_CPU_PERCENT`] CPU.
    HighCpu,
    /// Processes using at least [`PRESET_HIGH_MEMORY_BYTES`] resident memory.
    HighMemory,
    /// Processes with at least [`PRESET_LARGE_VIRTUAL_MEMORY_BYTES`] of address space.
    LargeVirtualMemory,
    /// Processes currently in the running state.
    Running,
}

impl FilterPresetId {
    /// Japanese label shown on the preset chip.
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "すべて",
            Self::HighCpu => "高 CPU",
            Self::HighMemory => "高メモリ",
            Self::LargeVirtualMemory => "大きな仮想メモリ",
            Self::Running => "実行中",
        }
    }
}

/// A named, immutable filter shortcut shared by both shells (R1-I06).
#[derive(Clone, Debug, PartialEq)]
pub struct FilterPreset {
    /// Stable identity of this preset.
    pub id: FilterPresetId,
    /// Japanese label shown to the user.
    pub label: &'static str,
    /// Filter applied when the preset is selected.
    pub filter: Filter,
}

/// Built-in filter presets in display order (R1-I06).
///
/// The `All` entry is first so a UI can offer it as the "reset" choice. The
/// thresholds are static on purpose: presets are in-memory shortcuts, not
/// persisted or user-editable settings (ADR-012).
pub static FILTER_PRESETS: &[FilterPreset] = &[
    FilterPreset {
        id: FilterPresetId::All,
        label: FilterPresetId::All.label(),
        filter: Filter {
            text: String::new(),
            user: None,
            status: None,
            min_cpu_percent: None,
            min_memory_bytes: None,
            min_virtual_memory_bytes: None,
        },
    },
    FilterPreset {
        id: FilterPresetId::HighCpu,
        label: FilterPresetId::HighCpu.label(),
        filter: Filter {
            text: String::new(),
            user: None,
            status: None,
            min_cpu_percent: Some(PRESET_HIGH_CPU_PERCENT),
            min_memory_bytes: None,
            min_virtual_memory_bytes: None,
        },
    },
    FilterPreset {
        id: FilterPresetId::HighMemory,
        label: FilterPresetId::HighMemory.label(),
        filter: Filter {
            text: String::new(),
            user: None,
            status: None,
            min_cpu_percent: None,
            min_memory_bytes: Some(PRESET_HIGH_MEMORY_BYTES),
            min_virtual_memory_bytes: None,
        },
    },
    FilterPreset {
        id: FilterPresetId::LargeVirtualMemory,
        label: FilterPresetId::LargeVirtualMemory.label(),
        filter: Filter {
            text: String::new(),
            user: None,
            status: None,
            min_cpu_percent: None,
            min_memory_bytes: None,
            min_virtual_memory_bytes: Some(PRESET_LARGE_VIRTUAL_MEMORY_BYTES),
        },
    },
    FilterPreset {
        id: FilterPresetId::Running,
        label: FilterPresetId::Running.label(),
        filter: Filter {
            text: String::new(),
            user: None,
            status: Some(ProcessStatus::Running),
            min_cpu_percent: None,
            min_memory_bytes: None,
            min_virtual_memory_bytes: None,
        },
    },
];

/// Looks up a built-in preset by identity.
///
/// Panics only for a value not listed in [`FILTER_PRESETS`], which is a
/// programming error in the caller rather than a runtime condition.
pub fn filter_preset(id: FilterPresetId) -> &'static FilterPreset {
    FILTER_PRESETS
        .iter()
        .find(|preset| preset.id == id)
        .expect("filter preset id must be listed in FILTER_PRESETS")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::tests::{dashboard, ingest_ticks};
    use crate::Command;
    use std::collections::HashSet;
    use tm_core::normalise_percent;

    #[test]
    fn filter_presets_are_built_in_unique_and_labelled() {
        assert_eq!(
            FILTER_PRESETS.first().expect("presets").id,
            FilterPresetId::All,
            "the reset choice must come first"
        );
        let mut ids = HashSet::new();
        for preset in FILTER_PRESETS {
            assert!(
                ids.insert(preset.id),
                "duplicate preset id: {:?}",
                preset.id
            );
            assert_eq!(preset.label, preset.id.label());
            assert_eq!(filter_preset(preset.id), preset);
        }
        for id in [
            FilterPresetId::All,
            FilterPresetId::HighCpu,
            FilterPresetId::HighMemory,
            FilterPresetId::LargeVirtualMemory,
            FilterPresetId::Running,
        ] {
            assert!(ids.contains(&id), "missing preset: {id:?}");
        }
        assert!(!filter_preset(FilterPresetId::All).filter.is_active());
        assert_eq!(
            filter_preset(FilterPresetId::HighCpu)
                .filter
                .min_cpu_percent,
            Some(PRESET_HIGH_CPU_PERCENT)
        );
        assert_eq!(
            filter_preset(FilterPresetId::HighMemory)
                .filter
                .min_memory_bytes,
            Some(PRESET_HIGH_MEMORY_BYTES)
        );
        assert_eq!(
            filter_preset(FilterPresetId::LargeVirtualMemory)
                .filter
                .min_virtual_memory_bytes,
            Some(PRESET_LARGE_VIRTUAL_MEMORY_BYTES)
        );
        assert_eq!(
            filter_preset(FilterPresetId::Running).filter.status,
            Some(ProcessStatus::Running)
        );
    }

    #[test]
    fn applying_a_preset_filters_the_table_and_marks_it_active() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        let all_count = dashboard.visible_count();
        assert_eq!(dashboard.active_filter_preset(), None);

        assert!(dashboard
            .apply(Command::ApplyFilterPreset(FilterPresetId::HighCpu))
            .is_empty());
        assert_eq!(
            dashboard.active_filter_preset(),
            Some(FilterPresetId::HighCpu)
        );
        let expected = dashboard
            .snapshot()
            .expect("snapshot")
            .processes
            .iter()
            .filter(|process| normalise_percent(process.cpu_percent) >= PRESET_HIGH_CPU_PERCENT)
            .count();
        assert_eq!(dashboard.visible_count(), expected);
        assert!(expected < all_count, "demo data must contain low-CPU rows");

        // Switching presets is a single effect-free command; "All" resets the
        // filter while keeping the marker so the UI can highlight that chip.
        dashboard.apply(Command::ApplyFilterPreset(FilterPresetId::All));
        assert_eq!(dashboard.visible_count(), all_count);
        assert_eq!(dashboard.active_filter_preset(), Some(FilterPresetId::All));
    }

    #[test]
    fn direct_filter_edits_clear_the_active_preset_marker() {
        let commands = [
            Command::SetFilterText("firefox".to_string()),
            Command::ClearFilter,
            Command::SetMinVirtualMemoryBytes(Some(1)),
        ];
        for command in commands {
            let mut dashboard = dashboard();
            ingest_ticks(&mut dashboard, 1);
            dashboard.apply(Command::ApplyFilterPreset(FilterPresetId::HighCpu));
            assert_eq!(
                dashboard.active_filter_preset(),
                Some(FilterPresetId::HighCpu)
            );
            dashboard.apply(command.clone());
            assert_eq!(
                dashboard.active_filter_preset(),
                None,
                "{command:?} changed the filter directly"
            );
        }
    }

    // -------------------------------------------- selected process series (R1-I08)
}
