use std::time::{Duration, Instant};
type Point = (i32, i32);

pub struct Edge {
    right: bool,
    local: Point,
    remote: Point,
    pos: (f64, f64),
    since: Option<Instant>,
    armed: bool,
}
fn scale(y: i32, from: i32, to: i32) -> i32 {
    ((y.clamp(0, from - 1) as f64) * (to - 1) as f64 / (from - 1) as f64).round() as i32
}
impl Edge {
    pub fn new(right: bool, local: Point, remote: Point) -> Self {
        Self {
            right,
            local,
            remote,
            pos: (0., 0.),
            since: None,
            armed: false,
        }
    }
    // A recent authenticated reconnect may happen while the pointer is already
    // at the edge. Still require the ordinary dwell; never replay input.
    pub fn arm_for_reconnect(&mut self) {
        self.armed = true;
        self.since = None;
    }
    pub fn ready(&mut self, (x, y): Point, now: Instant) -> bool {
        let distance = if self.right { self.local.0 - 1 - x } else { x };
        if distance >= 6 {
            self.armed = true;
        }
        if !self.armed || !(0..=1).contains(&distance) || !(0..self.local.1).contains(&y) {
            self.since = None;
            return false;
        }
        now.duration_since(*self.since.get_or_insert(now)) >= Duration::from_millis(32)
    }
    pub fn enter(&mut self, y: i32) -> Point {
        self.since = None;
        self.armed = false;
        let x = if self.right { 4 } else { self.remote.0 - 5 };
        let y = scale(y, self.local.1, self.remote.1);
        self.pos = (x as f64, y as f64);
        (x, y)
    }
    pub fn motion(&mut self, dx: f64, dy: f64, can_return: bool) -> Option<Point> {
        let x = self.pos.0 + dx;
        self.pos.1 = (self.pos.1 + dy).clamp(0., (self.remote.1 - 1) as f64);
        if can_return && ((self.right && x < 0.) || (!self.right && x > (self.remote.0 - 1) as f64))
        {
            return None;
        }
        self.pos.0 = x.clamp(0., (self.remote.0 - 1) as f64);
        Some((self.pos.0.round() as i32, self.pos.1.round() as i32))
    }
    pub fn home(&self) -> Point {
        (
            if self.right { self.local.0 - 13 } else { 12 },
            scale(self.pos.1.round() as i32, self.remote.1, self.local.1),
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recently_reconnected_edge_still_requires_dwell() {
        let mut e = Edge::new(true, (1920, 1080), (1920, 1080));
        let now = Instant::now();
        assert!(!e.ready((1919, 20), now));
        e.arm_for_reconnect();
        assert!(!e.ready((1919, 20), now));
        assert!(e.ready((1919, 20), now + Duration::from_millis(34)));
        e.enter(20);
        assert!(!e.ready((1919, 20), now + Duration::from_millis(70)));
    }
    #[test]
    fn both_sides() {
        for right in [true, false] {
            let mut e = Edge::new(right, (1920, 1080), (2560, 1440));
            let now = Instant::now();
            let x = if right { 1919 } else { 0 };
            assert!(!e.ready((x, 10), now));
            assert!(!e.ready((150, 10), now));
            assert!(!e.ready((x, 10), now));
            assert!(e.ready((x, 10), now + Duration::from_millis(34)));
            assert_eq!(e.enter(1079).1, 1439);
            let dx = if right { 1. } else { -1. };
            assert!(e.motion(dx * 8000., -8000., true).is_some());
            assert!(e.motion(-dx * 8000., 1., true).is_none());
            assert_eq!(e.home(), (if right { 1907 } else { 12 }, 1));
            assert!(!e.ready((x, 10), now));
        }
    }

    #[test]
    fn left_screen_returns_on_fractional_motion_past_the_edge() {
        let mut edge = Edge::new(false, (1920, 1080), (2560, 1440));
        edge.enter(0);
        assert_eq!(edge.motion(4., 0., true), Some((2559, 0)));
        assert_eq!(edge.motion(0., 2., true), Some((2559, 2)));
        assert_eq!(edge.motion(0.25, 0., true), None);
    }

    #[test]
    fn reverse_motion_during_handoff_keeps_remote_control() {
        for right in [false, true] {
            let mut edge = Edge::new(right, (1920, 1080), (2560, 1440));
            edge.enter(0);
            let outward = if right { -1. } else { 1. };
            let boundary = if right { 0 } else { 2559 };
            assert_eq!(
                edge.motion(outward * 100., 12., false),
                Some((boundary, 12))
            );
            assert_eq!(
                edge.motion(-outward * 10., 0., false),
                Some((boundary - (outward * 10.) as i32, 12))
            );
            assert_eq!(edge.motion(outward * 20., 0., true), None);
        }
    }
}
