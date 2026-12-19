use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use tm_core::model::WindowVisibility;

/// Stored form of [`WindowVisibility`] inside the shared atomic.
const VISIBILITY_VISIBLE: u8 = 0;
/// Stored form of [`WindowVisibility`] inside the shared atomic.
const VISIBILITY_HIDDEN: u8 = 1;

pub(crate) fn encode_window_visibility(visibility: WindowVisibility) -> u8 {
    match visibility {
        WindowVisibility::Visible => VISIBILITY_VISIBLE,
        WindowVisibility::Hidden => VISIBILITY_HIDDEN,
    }
}

pub(crate) fn decode_window_visibility(value: u8) -> WindowVisibility {
    match value {
        VISIBILITY_HIDDEN => WindowVisibility::Hidden,
        // Every other stored value (including the default) is Visible, which
        // is also `WindowVisibility::default()`.
        _ => WindowVisibility::Visible,
    }
}

/// A cloneable, lock-free handle to a [`crate::NativeProbe`]'s window visibility.
///
/// The shell keeps one handle next to its `Arc<Mutex<...>>` probe slot so a
/// visibility change on the UI thread is a single atomic store: it never
/// waits for a background sample that is holding the probe mutex, and the
/// next snapshot built on the sampling thread observes the new value.
#[derive(Clone, Debug)]
pub struct WindowVisibilityHandle {
    pub(crate) value: Arc<AtomicU8>,
}

impl WindowVisibilityHandle {
    /// The visibility most recently stored through the probe or any handle.
    pub fn get(&self) -> WindowVisibility {
        decode_window_visibility(self.value.load(Ordering::Relaxed))
    }

    /// Stores `visibility` without taking any lock.
    pub fn set_window_visibility(&self, visibility: WindowVisibility) {
        self.value
            .store(encode_window_visibility(visibility), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NativeProbe;
    use tm_core::model::recommended_sampling_plan;
    use tm_core::port::SystemProbe;

    /// R2-PLATFORM-02: the embedded plan follows the shell-reported window
    /// state instead of hard-coding `Visible`.
    #[test]
    fn embedded_sampling_plan_follows_window_visibility() {
        use tm_core::model::{SamplingProfile, BACKGROUND_INTERVAL_MS};

        let mut probe = NativeProbe::new().expect("native probe");
        assert_eq!(probe.window_visibility(), WindowVisibility::Visible);
        probe.set_window_visibility(WindowVisibility::Hidden);
        assert_eq!(probe.window_visibility(), WindowVisibility::Hidden);

        let snapshot = probe.sample_native().expect("sample");
        assert_eq!(snapshot.sampling.profile, SamplingProfile::Background);
        assert_eq!(snapshot.sampling.interval_ms, BACKGROUND_INTERVAL_MS);
        assert_eq!(
            snapshot.sampling,
            recommended_sampling_plan(&snapshot.power, WindowVisibility::Hidden)
        );
    }

    /// R3-A: shells hold the probe behind the `SystemProbe` port, so the trait
    /// setter must reach the same field the inherent setter uses and keep the
    /// embedded sampling plan in sync (R2-PLATFORM-02).
    #[test]
    fn trait_window_visibility_setter_updates_native_probe() {
        use tm_core::model::SamplingProfile;

        let mut probe = NativeProbe::new().expect("native probe");
        assert_eq!(probe.window_visibility(), WindowVisibility::Visible);

        {
            // Deliberately go through a trait object so the inherent method
            // cannot be picked by method resolution.
            let port: &mut dyn SystemProbe = &mut probe;
            port.set_window_visibility(WindowVisibility::Hidden);
        }
        assert_eq!(probe.window_visibility(), WindowVisibility::Hidden);
        let snapshot = probe.sample_native().expect("sample");
        assert_eq!(snapshot.sampling.profile, SamplingProfile::Background);

        probe.set_window_visibility(WindowVisibility::Visible);
        assert_eq!(probe.window_visibility(), WindowVisibility::Visible);
    }

    #[test]
    fn window_visibility_handle_updates_the_probe_through_a_shared_reference() {
        // The handle exists so the UI thread never locks the probe: every
        // write below goes through `&self` (inherent setter or cloned
        // handle) while no exclusive borrow of the probe is held.
        let probe = NativeProbe::new().expect("native probe");
        let shared: &NativeProbe = &probe;
        assert_eq!(shared.window_visibility(), WindowVisibility::Visible);

        shared.set_window_visibility(WindowVisibility::Hidden);
        assert_eq!(probe.window_visibility(), WindowVisibility::Hidden);

        let handle = probe.window_visibility_handle();
        let cloned = handle.clone();
        assert_eq!(cloned.get(), WindowVisibility::Hidden);
        cloned.set_window_visibility(WindowVisibility::Visible);
        assert_eq!(probe.window_visibility(), WindowVisibility::Visible);
        assert_eq!(handle.get(), WindowVisibility::Visible);
        handle.set_window_visibility(WindowVisibility::Hidden);
        assert_eq!(shared.window_visibility(), WindowVisibility::Hidden);
    }
}
