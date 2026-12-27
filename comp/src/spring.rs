// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A spring takes what the fingers let go to its place: the workspaces (workspaces.rs) and the overview (overview.rs).
//! It starts at the speed of the fingers, so the picture does not jump when they lift. It is critically damped: it gets
//! slower all the way and does not swing. Without fingers the speed is 0, and it starts softly.
//!
//! Distances are parts of the whole way: the width of the screen, or from the desktop to the open overview.

use std::time::Instant;

/// How strong it is, per second. From rest it is 95% there after 0.24 s
const STRENGTH: f64 = 20.0;
/// Closer than this it has arrived: half a physical pixel on a screen of 4096
const REST: f64 = 0.5 / 4096.0;

#[derive(Clone, Copy, Debug)]
pub struct Spring {
    from: f64,
    speed: f64,
    since: Instant,
}

impl Spring {
    /// `from` is the distance to its place now, and `speed` how fast that distance changes in a second
    pub fn new(from: f64, speed: f64, since: Instant) -> Self {
        Self { from, speed, since }
    }

    /// The distance that is left, and how fast it changes
    fn state(&self, now: Instant) -> (f64, f64) {
        let t = now.saturating_duration_since(self.since).as_secs_f64();
        let push = self.speed + STRENGTH * self.from;
        let fade = (-STRENGTH * t).exp();
        let left = (self.from + push * t) * fade;
        let speed = push * fade - STRENGTH * left;
        // Fast fingers with a short way left would take it past its place, and the other side would show. It stops there
        let past = left * self.from <= 0.0;
        // Fingers that lift on their way out still take it away from its place for a moment
        let near = left.abs() < REST && left * speed <= 0.0;
        if past || near {
            (0.0, 0.0)
        } else {
            (left, speed)
        }
    }

    pub fn left(&self, now: Instant) -> f64 {
        self.state(now).0
    }

    pub fn speed(&self, now: Instant) -> f64 {
        self.state(now).1
    }

    pub fn arrived(&self, now: Instant) -> bool {
        self.left(now) == 0.0
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const FRAME: Duration = Duration::from_nanos(1_000_000_000 / 120);

    /// The distance in each frame until it arrives
    fn frames(from: f64, speed: f64) -> Vec<f64> {
        let start = Instant::now();
        let spring = Spring::new(from, speed, start);
        let mut now = start;
        let mut way = vec![spring.left(now)];
        while !spring.arrived(now) {
            now += FRAME;
            way.push(spring.left(now));
            assert!(way.len() < 120, "from {from} at {speed}: still moves");
        }
        // It stays there
        assert!(spring.arrived(now + Duration::from_secs(9)));
        way
    }

    #[test]
    fn it_starts_at_the_speed_of_the_fingers() {
        let start = Instant::now();
        let soon = Duration::from_micros(10);
        for (from, speed) in [(0.64, 0.0), (0.64, -1.0), (0.85, -3.0), (-0.7, 2.0)] {
            let spring = Spring::new(from, speed, start);
            assert_eq!(spring.left(start), from);
            assert!((spring.speed(start) - speed).abs() < 1e-9);
            let moved = (spring.left(start + soon) - from) / soon.as_secs_f64();
            assert!((moved - speed).abs() < 0.01, "{moved} {speed}");
        }
    }

    #[test]
    fn it_never_goes_back_or_past_its_place() {
        for side in [1.0, -1.0] {
            for from in [1.0, 0.64, 0.3, 0.05, 0.001] {
                for speed in [0.0, -0.5, -3.0, -12.0, -40.0] {
                    let way = frames(side * from, side * speed);
                    for two in way.windows(2) {
                        let (one, next) = (side * two[0], side * two[1]);
                        assert!(
                            next >= 0.0 && next <= one,
                            "from {from} at {speed}: {one} {next}"
                        );
                    }
                }
            }
        }
        // Fingers that lift on their way out: it turns once, and only a little further out
        let way = frames(0.2, 0.9);
        let turn = way.iter().copied().fold(0.0, f64::max);
        assert!(turn > 0.2 && turn < 0.22, "{turn}");
    }

    #[test]
    fn it_stops_when_half_a_pixel_is_left() {
        let start = Instant::now();
        let step = Duration::from_micros(50);
        for (from, speed) in [(1.0, 0.0), (0.64, -1.0), (0.8, -4.0), (-0.36, 0.0)] {
            let spring = Spring::new(from, speed, start);
            let (mut now, mut last) = (start, from);
            while !spring.arrived(now) {
                last = spring.left(now);
                now += step;
            }
            // The screen of the TB375FC is 2944 pixels wide
            assert!(last.abs() * 2944.0 < 0.5, "{last}");
            assert_eq!(spring.left(now), 0.0);
            assert!(now - start < Duration::from_millis(600));
        }
        // Nothing is left to do
        assert!(Spring::new(0.0, -3.0, start).arrived(start));
        // Most of the way is quick
        let rest = Spring::new(1.0, 0.0, start).left(start + Duration::from_millis(240));
        assert!(rest < 0.05, "{rest}");
    }
}
