//! Groups fire detections that would overlap on screen into one pin.
//!
//! Every satellite pass adds a detection per burning pixel, so a zoomed-out
//! map holds tens of thousands. Drawn one by one they cover whole continents.

use std::collections::HashMap;

/// Size, in pixels, of the squares fires are grouped by.
const CELL_PX: f64 = 64.0;

/// A fire detection, or several already counted together, placed on the map
/// at the current zoom.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PlacedFire {
    /// Position in world pixels. Not relative to the view, so panning never
    /// regroups.
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) count: u32,
    /// When the newest was detected (Unix ms).
    pub(crate) seen_ms: Option<i64>,
    /// Which resource it is; `None` if it came counted.
    pub(crate) index: Option<usize>,
}

/// Fires drawn as one pin, at the middle of its detections.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FireGroup {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) count: u32,
    pub(crate) newest_ms: Option<i64>,
    /// Which resource the first detection is; the only one if `count` is 1.
    pub(crate) index: Option<usize>,
}

/// One group per occupied square, in the order the squares are first met.
pub(crate) fn group_fires(fires: impl IntoIterator<Item = PlacedFire>) -> Vec<FireGroup> {
    let mut groups: Vec<FireGroup> = Vec::new();
    let mut by_cell: HashMap<(i64, i64), usize> = HashMap::new();
    for fire in fires {
        let cell = |px: f64| (px / CELL_PX).floor() as i64;
        let at = *by_cell
            .entry((cell(fire.x), cell(fire.y)))
            .or_insert(groups.len());
        if let Some(group) = groups.get_mut(at) {
            group.count = group.count.saturating_add(fire.count);
            let share = f64::from(fire.count) / f64::from(group.count.max(1));
            group.x += (fire.x - group.x) * share;
            group.y += (fire.y - group.y) * share;
            group.newest_ms = group.newest_ms.max(fire.seen_ms);
        } else {
            groups.push(FireGroup {
                x: fire.x,
                y: fire.y,
                count: fire.count,
                newest_ms: fire.seen_ms,
                index: fire.index,
            });
        }
    }
    groups
}

/// A count short enough for a pin: `7`, `999`, `1.2k`, `25k`.
pub(crate) fn short_count(count: u32) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..10_000 => format!("{}.{}k", count / 1_000, count % 1_000 / 100),
        _ => format!("{}k", count / 1_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fire(x: f64, y: f64, seen_ms: Option<i64>, index: usize) -> PlacedFire {
        PlacedFire {
            x,
            y,
            count: 1,
            seen_ms,
            index: Some(index),
        }
    }

    #[test]
    fn fires_close_on_screen_share_a_pin_at_their_middle() {
        let groups = group_fires([
            fire(10.0, 10.0, Some(5), 3),
            fire(200.0, 10.0, None, 4),
            fire(20.0, 30.0, Some(9), 7),
            fire(30.0, 50.0, None, 8),
        ]);
        assert_eq!(groups.len(), 2);
        let first = groups[0];
        assert!((first.x - 20.0).abs() < 1e-9 && (first.y - 30.0).abs() < 1e-9);
        assert_eq!(
            (first.count, first.newest_ms, first.index),
            (3, Some(9), Some(3))
        );
        assert_eq!(
            (groups[1].count, groups[1].newest_ms, groups[1].index),
            (1, None, Some(4))
        );
    }

    #[test]
    fn counted_fires_weigh_as_many() {
        let counted = PlacedFire {
            count: 3,
            index: None,
            ..fire(40.0, 0.0, None, 0)
        };
        let groups = group_fires([fire(0.0, 0.0, None, 0), counted]);
        assert_eq!((groups.len(), groups[0].count), (1, 4));
        assert!((groups[0].x - 30.0).abs() < 1e-9);
    }

    #[test]
    fn counts_stay_short() {
        let shown = [1, 999, 1_000, 1_250, 9_999, 25_041].map(short_count);
        assert_eq!(shown, ["1", "999", "1.0k", "1.2k", "9.9k", "25k"]);
    }
}
