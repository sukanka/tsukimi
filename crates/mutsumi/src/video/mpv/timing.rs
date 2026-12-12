use std::time::{
    Duration,
    Instant,
};

use libmpv2::Mpv;

#[derive(Default)]
pub(super) struct DisplaySyncMonitor {
    first_drop: Option<(Instant, i64)>,
}

impl DisplaySyncMonitor {
    pub(super) fn reset(&mut self) {
        self.first_drop = None;
    }

    // mpv reports a cumulative count and can coalesce notifications. Only
    // query timing properties after a burst of output drops.
    fn repeated_drops(&mut self, now: Instant, count: i64) -> bool {
        const MIN_DROPS: i64 = 5;
        if count <= 0 {
            self.reset();
            return false;
        }
        if let Some((start, first)) = self.first_drop
            && now.duration_since(start) <= Duration::from_secs(1)
            && count >= first
        {
            if count - first + 1 < MIN_DROPS {
                return false;
            }
            self.reset();
            return true;
        }
        self.first_drop = Some((now, count));
        false
    }

    pub(super) fn on_drop_count(&mut self, mpv: &Mpv, count: i64) {
        if !self.repeated_drops(Instant::now(), count)
            || !mpv
                .get_property::<bool>("display-sync-active")
                .unwrap_or(false)
        {
            return;
        }
        let (Ok(display_fps), Ok(estimated_fps)) = (
            mpv.get_property::<f64>("display-fps"),
            mpv.get_property::<f64>("estimated-display-fps"),
        ) else {
            return;
        };
        if !refresh_rate_mismatch(display_fps, estimated_fps) {
            return;
        }

        // The proxy completes frame callbacks at GTK snapshot time. The
        // window can paint much less often than the monitor refreshes.
        match mpv.set_property("file-local-options/video-sync", "audio") {
            Ok(()) => tracing::warn!(
                display_fps,
                estimated_fps,
                dropped_frames = count,
                "Display sync is dropping frames, using audio sync for this file"
            ),
            Err(error) => tracing::warn!(%error, "Failed to switch to audio sync"),
        }
    }
}

fn refresh_rate_mismatch(display: f64, estimated: f64) -> bool {
    display.is_finite() && estimated > 0.0 && estimated < display * 0.75
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_slow_callbacks_from_refresh_rate_noise() {
        assert!(refresh_rate_mismatch(240.0, 57.0729));
        assert!(refresh_rate_mismatch(119.999, 60.0));
        assert!(!refresh_rate_mismatch(240.0, 180.0));
        assert!(!refresh_rate_mismatch(60.0, 57.0729));
        assert!(!refresh_rate_mismatch(240.0, 239.76));
        assert!(!refresh_rate_mismatch(0.0, 60.0));
        assert!(!refresh_rate_mismatch(240.0, 0.0));
        assert!(!refresh_rate_mismatch(240.0, f64::NAN));
    }

    #[test]
    fn requires_five_drops_within_one_second() {
        let mut monitor = DisplaySyncMonitor::default();
        let start = Instant::now();
        let later = start + Duration::from_millis(1001);
        assert!(!monitor.repeated_drops(start, 192));
        assert!(!monitor.repeated_drops(later, 196));
        assert!(!monitor.repeated_drops(later, 199));
        assert!(monitor.repeated_drops(later + Duration::from_secs(1), 200));
    }

    #[test]
    fn does_not_carry_drops_across_seeks_or_counter_resets() {
        let mut monitor = DisplaySyncMonitor::default();
        let now = Instant::now();
        assert!(!monitor.repeated_drops(now, 1));
        monitor.reset();
        assert!(!monitor.repeated_drops(now, 5));
        assert!(!monitor.repeated_drops(now, 0));
        assert!(!monitor.repeated_drops(now, 10));
        assert!(!monitor.repeated_drops(now, 1));
        assert!(monitor.repeated_drops(now + Duration::from_millis(250), 5));
    }
}
