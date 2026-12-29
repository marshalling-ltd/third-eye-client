//! Turns scrolling over the map into whole zoom levels.

/// What a click of a mouse wheel reports, in logical pixels.
const WHEEL_CLICK: f32 = 60.0;
/// How far a touchpad scrolls for one level.
const TOUCHPAD_TRAVEL: f32 = 130.0;
/// A pause this long ends a scroll; what it gathered is forgotten.
const SCROLL_END_MS: i64 = 250;

/// A wheel sends one event a click, a touchpad a stream of small ones. A click
/// is a level; the small ones add up to one.
#[derive(Debug, Default)]
pub(crate) struct ScrollZoom {
    travel: f32,
    last_event_ms: Option<i64>,
}

impl ScrollZoom {
    /// The levels to zoom for a scroll by `delta`: 1 in, -1 out or 0. Until the
    /// map is `ready` for the next level, at most one is kept for later.
    pub(crate) fn step(&mut self, delta: f32, now_ms: i64, ready: bool) -> i32 {
        if delta == 0.0 {
            return 0;
        }
        let starts = self
            .last_event_ms
            .replace(now_ms)
            .is_none_or(|last| now_ms - last >= SCROLL_END_MS);
        if starts || self.travel * delta < 0.0 {
            self.travel = 0.0;
        }
        // macOS reports a slow click as a fraction of one, so there the start
        // of any scroll counts.
        let click = delta % WHEEL_CLICK == 0.0 || (cfg!(target_os = "macos") && starts);
        self.travel = if click {
            TOUCHPAD_TRAVEL.copysign(delta)
        } else {
            (self.travel + delta).clamp(-TOUCHPAD_TRAVEL, TOUCHPAD_TRAVEL)
        };
        if !ready || self.travel.abs() < TOUCHPAD_TRAVEL {
            return 0;
        }
        self.travel = 0.0;
        if delta > 0.0 { 1 } else { -1 }
    }
}

#[cfg(test)]
mod tests {
    use super::ScrollZoom;

    #[test]
    fn a_wheel_click_is_one_level() {
        let mut zoom = ScrollZoom::default();
        assert_eq!(zoom.step(60.0, 1_000, true), 1);
        assert_eq!(zoom.step(60.0, 1_100, false), 0);
        assert_eq!(zoom.step(60.0, 1_200, true), 1);
        assert_eq!(zoom.step(-120.0, 1_400, true), -1);
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn a_touchpad_swipe_adds_up() {
        let mut zoom = ScrollZoom::default();
        // 400 px in 40 events
        let levels: i32 = (0..40)
            .map(|i| zoom.step(-10.0, 1_000 + i * 10, true))
            .sum();
        assert_eq!(levels, -3);
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn only_one_level_waits_for_the_map() {
        let mut zoom = ScrollZoom::default();
        for i in 0..40 {
            assert_eq!(zoom.step(10.0, 1_000 + i * 10, false), 0);
        }
        assert_eq!(zoom.step(10.0, 1_410, true), 1);
        assert_eq!(zoom.step(10.0, 1_420, true), 0);
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn a_new_scroll_starts_from_nothing() {
        let mut zoom = ScrollZoom::default();
        assert_eq!(zoom.step(125.0, 1_000, true), 0);
        assert_eq!(zoom.step(125.0, 2_000, true), 0);
        // nor does turning back
        assert_eq!(zoom.step(-125.0, 2_010, true), 0);
        assert_eq!(zoom.step(-10.0, 2_020, true), -1);
    }
}
