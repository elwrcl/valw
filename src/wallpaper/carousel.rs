//! Where the wallpapers are: one big in the middle, smaller ones beside it,
//! gliding when the choice changes. In logical px of the output.

use std::time::{Duration, Instant};

use super::previews::SIZE;
pub use crate::picker::layout::Rect;

const GLIDE: Duration = Duration::from_millis(320);
/// Above and below the pictures: the labels and the bottom panel.
const TOP: f32 = 70.0;
const BOTTOM: f32 = 190.0;
/// By distance from the centre: offset and size relative to the centre
/// picture's width, and opacity.
const STOPS: [(f32, f32, f32); 4] = [
    (0.0, 1.0, 1.0),
    (0.35, 0.54, 0.65),
    (0.72, 0.35, 0.3),
    (0.95, 0.25, 0.0),
];

/// One visible picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot {
    pub index: usize,
    pub rect: Rect,
    pub alpha: f32,
    /// The chosen one.
    pub centre: bool,
}

pub struct Carousel {
    n: usize,
    /// Counts on past the ends, so gliding over them goes the short way.
    target: i64,
    from: f32,
    start: Instant,
}

impl Carousel {
    pub fn new(n: usize, index: usize, now: Instant) -> Carousel {
        Carousel {
            n,
            target: index as i64,
            from: index as f32,
            start: now,
        }
    }

    /// Chooses the picture `by` further on.
    pub fn step(&mut self, by: i64, now: Instant) {
        if self.n < 2 || by == 0 {
            return;
        }
        self.from = self.position(now);
        self.target += by;
        self.start = now;
    }

    pub fn index(&self) -> usize {
        match self.n {
            0 => 0,
            n => self.target.rem_euclid(n as i64) as usize,
        }
    }

    fn position(&self, now: Instant) -> f32 {
        let t = now.saturating_duration_since(self.start).as_secs_f32() / GLIDE.as_secs_f32();
        let left = (1.0 - t.clamp(0.0, 1.0)).powi(3);
        self.target as f32 + (self.from - self.target as f32) * left
    }

    pub fn moving(&self, now: Instant) -> bool {
        self.position(now) != self.target as f32
    }

    /// The signed way from the middle to picture `i`.
    fn offset(&self, i: usize, at: f32) -> f32 {
        let n = self.n as f32;
        let d = (i as f32 - at).rem_euclid(n);
        if d > n / 2.0 { d - n } else { d }
    }

    /// The visible pictures on an output of `size`, back to front.
    pub fn slots(&self, size: (f32, f32), now: Instant) -> Vec<Slot> {
        let at = self.position(now);
        let centre = self.centre(size);
        let chosen = self.index();
        let mut slots: Vec<(f32, Slot)> = (0..self.n)
            .filter_map(|i| {
                let d = self.offset(i, at);
                let far = d.abs();
                let last = STOPS.len() - 1;
                if far >= last as f32 {
                    return None;
                }
                let (a, b) = (STOPS[far as usize], STOPS[far as usize + 1]);
                let k = far.fract();
                let mix = |a: f32, b: f32| a + (b - a) * k;
                let scale = mix(a.1, b.1);
                let (w, h) = (centre.w * scale, centre.h * scale);
                let middle = size.0 / 2.0 + mix(a.0, b.0) * centre.w * d.signum();
                let slot = Slot {
                    index: i,
                    rect: Rect {
                        x: middle - w / 2.0,
                        y: centre.y + centre.h - h,
                        w,
                        h,
                    },
                    alpha: mix(a.2, b.2),
                    centre: i == chosen,
                };
                Some((far, slot))
            })
            .collect();
        slots.sort_by(|a, b| b.0.total_cmp(&a.0));
        slots.into_iter().map(|(_, s)| s).collect()
    }

    /// The middle picture at rest, on whole pixels.
    pub fn centre(&self, size: (f32, f32)) -> Rect {
        let aspect = SIZE.1 as f32 / SIZE.0 as f32;
        let space = (size.1 - TOP - BOTTOM).max(60.0);
        let w = (SIZE.0 as f32)
            .min(size.0 * 0.58)
            .min(space / aspect)
            .floor();
        let h = (w * aspect).floor();
        Rect {
            x: ((size.0 - w) / 2.0).round(),
            y: (TOP + (space - h) / 2.0).round(),
            w,
            h,
        }
    }

    /// How many steps away the picture at `p` is; 0 is the chosen one.
    pub fn hit(&self, size: (f32, f32), now: Instant, p: (f32, f32)) -> Option<i64> {
        let slots = self.slots(size, now);
        let hit = slots.iter().rev().find(|s| s.rect.contains(p))?;
        Some(self.offset(hit.index, self.target as f32).round() as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_HD: (f32, f32) = (1920.0, 1080.0);

    fn at(slots: &[Slot], i: usize) -> Slot {
        *slots.iter().find(|s| s.index == i).unwrap()
    }

    #[test]
    fn centre_is_big_and_on_top() {
        let now = Instant::now();
        let c = Carousel::new(8, 0, now);
        let slots = c.slots(FULL_HD, now);
        let order: Vec<usize> = slots.iter().map(|s| s.index).collect();
        assert_eq!(order.len(), 5);
        assert_eq!(order[4], 0);
        assert!(order[..2].contains(&2) && order[..2].contains(&6));
        let (mid, right, left) = (at(&slots, 0), at(&slots, 1), at(&slots, 7));
        assert!(mid.centre && !right.centre);
        assert_eq!((mid.rect.w, mid.rect.h), (960.0, 600.0), "1:1 previews");
        assert_eq!(mid.alpha, 1.0);
        assert!(left.rect.x < mid.rect.x && right.rect.x > mid.rect.x);
        assert_eq!(left.rect.w, right.rect.w);
        // All stand on one line.
        assert!((right.rect.y + right.rect.h - mid.rect.y - mid.rect.h).abs() < 0.01);
    }

    #[test]
    fn wraps_both_ways() {
        let now = Instant::now();
        let mut c = Carousel::new(8, 0, now);
        c.step(-1, now);
        assert_eq!(c.index(), 7);
        // It slides in from the left rather than passing all others.
        let mid = now + GLIDE / 4;
        assert!(at(&c.slots(FULL_HD, mid), 7).rect.x < c.centre(FULL_HD).x);
        c.step(2, now);
        assert_eq!(c.index(), 1);
        let done = now + GLIDE;
        assert!(c.moving(now) && !c.moving(done));
        let slots = c.slots(FULL_HD, done);
        assert_eq!(slots.last().unwrap().rect, c.centre(FULL_HD));
        let side = at(&slots, 7).rect;
        let p = (side.x + 2.0, side.y + side.h - 2.0);
        assert_eq!(c.hit(FULL_HD, done, p), Some(-2));
        assert_eq!(c.hit(FULL_HD, done, (960.0, 400.0)), Some(0));
        assert_eq!(c.hit(FULL_HD, done, (5.0, 5.0)), None);
    }

    #[test]
    fn small_folders_show_each_once() {
        let now = Instant::now();
        let none = Carousel::new(0, 0, now);
        assert!(none.slots(FULL_HD, now).is_empty() && none.index() == 0);
        for n in 1..6 {
            let mut c = Carousel::new(n, 0, now);
            c.step(1, now);
            assert_eq!(c.index(), 1 % n);
            for ms in [0, 100, 200, 400] {
                let slots = c.slots(FULL_HD, now + Duration::from_millis(ms));
                assert_eq!(slots.len(), n.min(slots.len()));
                let mut seen: Vec<_> = slots.iter().map(|s| s.index).collect();
                seen.sort();
                seen.dedup();
                assert_eq!(seen.len(), slots.len());
            }
        }
    }

    #[test]
    fn fast_steps_do_not_jump() {
        let mut now = Instant::now();
        let mut c = Carousel::new(20, 0, now);
        let mut before = c.position(now);
        for i in 0..60 {
            if i < 10 {
                c.step(1, now);
            }
            assert!((c.position(now) - before).abs() < 1e-3, "a step at {i}");
            now += Duration::from_millis(16);
            before = c.position(now);
        }
        assert_eq!(c.index(), 10);
        assert!(!c.moving(now));
    }

    #[test]
    fn fits_both_outputs() {
        let c = Carousel::new(1, 0, Instant::now());
        for size in [(1366.0, 768.0), FULL_HD, (1080.0, 1920.0), (640.0, 480.0)] {
            let r = c.centre(size);
            assert!(r.x >= 0.0 && r.y >= TOP && r.w > 0.0);
            assert!(r.y + r.h <= size.1 - BOTTOM + 1.0, "{size:?}");
        }
    }
}
