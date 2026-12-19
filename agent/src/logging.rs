use std::sync::atomic::{AtomicU8, Ordering};

use crate::args;
use crate::telemetry::{self, Level};

/// Minimum severity for structured events, set once from `--log-level`.
///
/// `0` = error, `1` = warn, `2` = info. `debug` and `trace` map to `2` because
/// the agent currently emits only Info/Warn/Error events, so there is nothing
/// lower-severity to reveal at those settings.
pub(crate) static LOG_THRESHOLD: AtomicU8 = AtomicU8::new(2);

/// Lower ranks are more severe; used for both `Level` and the CLI threshold.
fn level_rank(level: Level) -> u8 {
    match level {
        Level::Error => 0,
        Level::Warn => 1,
        Level::Info => 2,
    }
}

pub(crate) fn threshold_rank(level: args::LogLevel) -> u8 {
    match level {
        args::LogLevel::Error => 0,
        args::LogLevel::Warn => 1,
        args::LogLevel::Info | args::LogLevel::Debug | args::LogLevel::Trace => 2,
    }
}

/// Pure form of the threshold check (kept separate so it can be tested).
fn level_allowed(level: Level, minimum: args::LogLevel) -> bool {
    level_rank(level) <= threshold_rank(minimum)
}

/// Emits a structured event unless `--log-level` suppresses it.
pub(crate) fn emit(level: Level, event: &str, fields: serde_json::Value) {
    let minimum = match LOG_THRESHOLD.load(Ordering::Relaxed) {
        0 => args::LogLevel::Error,
        1 => args::LogLevel::Warn,
        _ => args::LogLevel::Info,
    };
    if level_allowed(level, minimum) {
        telemetry::emit(level, event, fields);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_level_filters_structured_events_without_changing_levels() {
        // Default keeps every existing event (no behaviour change by default).
        assert!(level_allowed(Level::Info, args::LogLevel::Info));
        assert!(level_allowed(Level::Warn, args::LogLevel::Info));
        assert!(level_allowed(Level::Error, args::LogLevel::Info));

        assert!(level_allowed(Level::Error, args::LogLevel::Error));
        assert!(!level_allowed(Level::Warn, args::LogLevel::Error));
        assert!(!level_allowed(Level::Info, args::LogLevel::Error));

        assert!(level_allowed(Level::Warn, args::LogLevel::Warn));
        assert!(!level_allowed(Level::Info, args::LogLevel::Warn));

        // The agent emits no Debug/Trace events, so those settings behave like
        // info; error-level exit telemetry is never suppressed.
        for minimum in [args::LogLevel::Debug, args::LogLevel::Trace] {
            assert!(level_allowed(Level::Info, minimum));
            assert!(level_allowed(Level::Error, minimum));
        }
        assert_eq!(
            LOG_THRESHOLD.load(Ordering::Relaxed),
            threshold_rank(args::LogLevel::Info)
        );
    }
}
