// SPDX-License-Identifier: GPL-3.0-or-later
//! Multi-touch gesture recognizer (Genesis sub-gap fill).
//!
//! One- and two-finger touch belongs to clients untouched. Three
//! fingers are the compositor's swipe vocabulary (up: overview,
//! down: close overview, left/right: workspace next/previous) and
//! four fingers are pinch/spread (pinch: overview, spread: close
//! overview) — the macOS trackpad/touchscreen set, adapted to the
//! surfaces Genesis actually has. The recognizer is a pure state
//! machine: the input path feeds it down/motion/up and acts on the
//! gesture it returns. Downs are still delivered to the client
//! (the `TouchHandle` stays balanced); when a gesture fires the
//! caller cancels the in-progress sequence, exactly as the old
//! three-finger swipe-up tracker did for the overview.

use std::collections::HashMap;

use smithay::{
    backend::input::TouchSlot,
    utils::{Logical, Point},
};

/// Centroid travel (logical px) before a three-finger swipe fires.
pub const SWIPE_PX: f64 = 100.0;
/// Each finger must travel at least this far along the swipe axis,
/// so one fast finger cannot drag two stationary ones into a swipe.
const SWIPE_MIN_FINGER_PX: f64 = 40.0;
/// Mean finger-to-centroid distance ratio for a four-finger pinch.
const PINCH_RATIO: f64 = 0.65;
/// Mean finger-to-centroid distance ratio for a four-finger spread.
const SPREAD_RATIO: f64 = 1.5;
/// A pinch/spread whose centroid also travelled this far is a swipe
/// that missed its finger count, not a pinch — it must not fire.
const PINCH_MAX_DRIFT_PX: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchGesture {
    SwipeUp,
    SwipeDown,
    SwipeLeft,
    SwipeRight,
    Pinch,
    Spread,
}

impl TouchGesture {
    pub fn name(self) -> &'static str {
        match self {
            TouchGesture::SwipeUp => "swipe-up",
            TouchGesture::SwipeDown => "swipe-down",
            TouchGesture::SwipeLeft => "swipe-left",
            TouchGesture::SwipeRight => "swipe-right",
            TouchGesture::Pinch => "pinch",
            TouchGesture::Spread => "spread",
        }
    }

    pub fn fingers(self) -> usize {
        match self {
            TouchGesture::Pinch | TouchGesture::Spread => 4,
            _ => 3,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TouchPoint {
    start: Point<f64, Logical>,
    last: Point<f64, Logical>,
}

#[derive(Debug, Default)]
pub struct TouchGestureRecognizer {
    slots: HashMap<TouchSlot, TouchPoint>,
    /// Fingers required by the live candidate (3 swipe, 4 pinch);
    /// `None` when no candidate is armed (too few/many fingers, a
    /// finger lifted early, or a gesture already fired).
    candidate: Option<usize>,
    fired: bool,
}

impl TouchGestureRecognizer {
    /// Feed a touch down. Returns `true` when this down arms a
    /// candidate (3rd or 4th finger) — the caller then suppresses
    /// raise/focus for it. Arming re-bases every finger's start to
    /// its current position, so travel before the candidate existed
    /// never counts toward the gesture.
    pub fn down(&mut self, slot: TouchSlot, at: Point<f64, Logical>) -> bool {
        self.slots.insert(
            slot,
            TouchPoint {
                start: at,
                last: at,
            },
        );
        if self.fired {
            return false;
        }
        match self.slots.len() {
            3 | 4 => {
                for point in self.slots.values_mut() {
                    point.start = point.last;
                }
                self.candidate = Some(self.slots.len());
                true
            }
            _ => {
                // 1-2 fingers: client touch. 5+: no vocabulary —
                // disarm until the sequence fully ends.
                self.candidate = None;
                false
            }
        }
    }

    /// Feed a touch motion. Returns the gesture once, when it fires.
    pub fn motion(&mut self, slot: TouchSlot, at: Point<f64, Logical>) -> Option<TouchGesture> {
        let point = self.slots.get_mut(&slot)?;
        point.last = at;
        let fingers = self.candidate?;
        if self.fired || self.slots.len() != fingers {
            return None;
        }
        let gesture = if fingers == 3 {
            self.swipe()
        } else {
            self.pinch()
        }?;
        self.fired = true;
        self.candidate = None;
        Some(gesture)
    }

    fn swipe(&self) -> Option<TouchGesture> {
        let n = self.slots.len() as f64;
        let (mut dx, mut dy): (f64, f64) = (0.0, 0.0);
        for point in self.slots.values() {
            dx += point.last.x - point.start.x;
            dy += point.last.y - point.start.y;
        }
        dx /= n;
        dy /= n;
        let (gesture, axis, cross) = if dy.abs() >= dx.abs() {
            (
                if dy < 0.0 {
                    TouchGesture::SwipeUp
                } else {
                    TouchGesture::SwipeDown
                },
                dy.abs(),
                dx.abs(),
            )
        } else {
            (
                if dx < 0.0 {
                    TouchGesture::SwipeLeft
                } else {
                    TouchGesture::SwipeRight
                },
                dx.abs(),
                dy.abs(),
            )
        };
        if axis <= SWIPE_PX || axis <= cross {
            return None;
        }
        // Coherence: every finger travelled along the axis, in the
        // gesture's direction, predominantly along it.
        let coherent = self.slots.values().all(|point| {
            let (fx, fy) = (point.last.x - point.start.x, point.last.y - point.start.y);
            let (along, across) = match gesture {
                TouchGesture::SwipeUp => (-fy, fx.abs()),
                TouchGesture::SwipeDown => (fy, fx.abs()),
                TouchGesture::SwipeLeft => (-fx, fy.abs()),
                TouchGesture::SwipeRight => (fx, fy.abs()),
                _ => unreachable!(),
            };
            along > SWIPE_MIN_FINGER_PX && along > across
        });
        coherent.then_some(gesture)
    }

    fn pinch(&self) -> Option<TouchGesture> {
        let centroid = |pick: fn(&TouchPoint) -> Point<f64, Logical>| {
            let n = self.slots.len() as f64;
            let (mut x, mut y) = (0.0, 0.0);
            for point in self.slots.values() {
                let p = pick(point);
                x += p.x;
                y += p.y;
            }
            Point::<f64, Logical>::from((x / n, y / n))
        };
        let start_c = centroid(|p| p.start);
        let last_c = centroid(|p| p.last);
        let drift = ((last_c.x - start_c.x).powi(2) + (last_c.y - start_c.y).powi(2)).sqrt();
        if drift > PINCH_MAX_DRIFT_PX {
            return None;
        }
        let mean_radius = |pick: fn(&TouchPoint) -> Point<f64, Logical>,
                           center: Point<f64, Logical>| {
            self.slots
                .values()
                .map(|point| {
                    let p = pick(point);
                    ((p.x - center.x).powi(2) + (p.y - center.y).powi(2)).sqrt()
                })
                .sum::<f64>()
                / self.slots.len() as f64
        };
        let start_r = mean_radius(|p| p.start, start_c);
        if start_r < 1.0 {
            return None;
        }
        let ratio = mean_radius(|p| p.last, last_c) / start_r;
        if ratio <= PINCH_RATIO {
            Some(TouchGesture::Pinch)
        } else if ratio >= SPREAD_RATIO {
            Some(TouchGesture::Spread)
        } else {
            None
        }
    }

    pub fn active_count(&self) -> usize {
        self.slots.len()
    }

    /// Whether a gesture already fired in this sequence (the
    /// overview tap path checks this before picking on release).
    pub fn fired(&self) -> bool {
        self.fired
    }

    /// Feed a touch up. A finger lifting before the gesture fires
    /// disarms the candidate — a partial swipe is a client touch
    /// sequence that happened to use three fingers, not a gesture.
    pub fn up(&mut self, slot: TouchSlot) {
        self.slots.remove(&slot);
        if self.slots.is_empty() {
            self.candidate = None;
            self.fired = false;
        } else if self.candidate.is_some_and(|f| self.slots.len() < f) {
            self.candidate = None;
        }
    }

    /// Cancel the whole sequence (the touch was cancelled).
    pub fn cancel(&mut self) {
        self.slots.clear();
        self.candidate = None;
        self.fired = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(i: u32) -> TouchSlot {
        TouchSlot::from(Some(i))
    }

    fn three_fingers(r: &mut TouchGestureRecognizer) {
        assert!(!r.down(slot(0), Point::from((100.0, 500.0))));
        assert!(!r.down(slot(1), Point::from((200.0, 500.0))));
        assert!(r.down(slot(2), Point::from((300.0, 500.0))));
    }

    #[test]
    fn three_finger_cardinal_swipes_fire() {
        for (end, want) in [
            ((0.0, -150.0), TouchGesture::SwipeUp),
            ((0.0, 150.0), TouchGesture::SwipeDown),
            ((-150.0, 0.0), TouchGesture::SwipeLeft),
            ((150.0, 0.0), TouchGesture::SwipeRight),
        ] {
            let mut r = TouchGestureRecognizer::default();
            three_fingers(&mut r);
            let mut got = None;
            for (i, x) in [100.0, 200.0, 300.0].into_iter().enumerate() {
                got = r.motion(slot(i as u32), Point::from((x + end.0, 500.0 + end.1)));
            }
            assert_eq!(got, Some(want), "delta {end:?}");
            // Fires once per sequence.
            assert_eq!(r.motion(slot(0), Point::from((100.0, 100.0))), None);
        }
    }

    #[test]
    fn swipe_below_threshold_or_incoherent_does_not_fire() {
        let mut r = TouchGestureRecognizer::default();
        three_fingers(&mut r);
        assert_eq!(r.motion(slot(0), Point::from((100.0, 450.0))), None);
        assert_eq!(r.motion(slot(1), Point::from((200.0, 450.0))), None);
        assert_eq!(r.motion(slot(2), Point::from((300.0, 450.0))), None);
        // One finger races up, the others stay: centroid passes the
        // threshold but coherence refuses.
        let mut r = TouchGestureRecognizer::default();
        three_fingers(&mut r);
        assert_eq!(r.motion(slot(0), Point::from((100.0, 100.0))), None);
        assert_eq!(r.motion(slot(1), Point::from((200.0, 490.0))), None);
        assert_eq!(r.motion(slot(2), Point::from((300.0, 490.0))), None);
    }

    #[test]
    fn travel_before_third_finger_does_not_count() {
        let mut r = TouchGestureRecognizer::default();
        r.down(slot(0), Point::from((100.0, 500.0)));
        r.down(slot(1), Point::from((200.0, 500.0)));
        // Two fingers swipe up 200px (client touch), then a third
        // lands: the candidate re-bases, so a small further move
        // must not fire.
        r.motion(slot(0), Point::from((100.0, 300.0)));
        r.motion(slot(1), Point::from((200.0, 300.0)));
        assert!(r.down(slot(2), Point::from((300.0, 300.0))));
        assert_eq!(r.motion(slot(0), Point::from((100.0, 260.0))), None);
        assert_eq!(r.motion(slot(1), Point::from((200.0, 260.0))), None);
        assert_eq!(r.motion(slot(2), Point::from((300.0, 260.0))), None);
    }

    #[test]
    fn finger_lifting_early_disarms() {
        let mut r = TouchGestureRecognizer::default();
        three_fingers(&mut r);
        r.motion(slot(0), Point::from((100.0, 350.0)));
        r.up(slot(2));
        assert_eq!(r.motion(slot(0), Point::from((100.0, 200.0))), None);
        assert_eq!(r.motion(slot(1), Point::from((200.0, 200.0))), None);
    }

    #[test]
    fn four_finger_pinch_and_spread_fire() {
        // Fingers on a 200px square around (300, 400).
        let corners = [
            (200.0, 300.0),
            (400.0, 300.0),
            (200.0, 500.0),
            (400.0, 500.0),
        ];
        for (scale, want) in [(0.4, TouchGesture::Pinch), (1.8, TouchGesture::Spread)] {
            let mut r = TouchGestureRecognizer::default();
            for (i, (x, y)) in corners.into_iter().enumerate() {
                r.down(slot(i as u32), Point::from((x, y)));
            }
            let mut got = None;
            for (i, (x, y)) in corners.into_iter().enumerate() {
                got = got.or_else(|| {
                    r.motion(
                        slot(i as u32),
                        Point::from((300.0 + (x - 300.0) * scale, 400.0 + (y - 400.0) * scale)),
                    )
                });
            }
            assert_eq!(got, Some(want), "scale {scale}");
        }
    }

    #[test]
    fn four_finger_swipe_is_not_a_pinch_and_five_fingers_disarm() {
        let mut r = TouchGestureRecognizer::default();
        for (i, x) in [100.0, 200.0, 300.0, 400.0].into_iter().enumerate() {
            r.down(slot(i as u32), Point::from((x, 500.0)));
        }
        for (i, x) in [100.0, 200.0, 300.0, 400.0].into_iter().enumerate() {
            assert_eq!(r.motion(slot(i as u32), Point::from((x, 300.0))), None);
        }
        // Fifth finger: no vocabulary, and lifting back to four
        // does not re-arm mid-sequence.
        let mut r = TouchGestureRecognizer::default();
        three_fingers(&mut r);
        assert!(r.down(slot(3), Point::from((400.0, 500.0))));
        assert!(!r.down(slot(4), Point::from((500.0, 500.0))));
        r.up(slot(4));
        for (i, x) in [100.0, 200.0, 300.0, 400.0].into_iter().enumerate() {
            assert_eq!(r.motion(slot(i as u32), Point::from((x, 300.0))), None);
        }
    }
}
