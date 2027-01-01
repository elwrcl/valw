//! The cover as animated squares: grey at rest, coloured where the pointer
//! was, and going through coarse blocks when the track changes. The effect
//! and its timings come from samyns/Unit-3 (MIT, assets/licenses).

use std::time::{Duration, Instant};

use super::cover::{CELLS, Cover, SIDE};

/// A track change: blocks grow for half the steps, then shrink.
const STEP: Duration = Duration::from_millis(30);
const STEPS: u32 = 12;
/// How far the pointer's light reaches, in squares.
const BRUSH: i32 = 2;
/// Light lost per second.
const FADE: f32 = 0.8;

pub struct Mosaic {
    cover: Cover,
    /// The cover to swap in, until the blocks are at their coarsest.
    next: Option<Cover>,
    change: Option<Instant>,
    step: u32,
    /// How lit each square is, 0 to 1.
    heat: [f32; CELLS],
    last: Instant,
    /// Something changed since the last `tick`.
    fresh: bool,
}

impl Mosaic {
    pub fn new(cover: Cover, now: Instant) -> Mosaic {
        Mosaic {
            cover,
            next: None,
            change: None,
            step: 0,
            heat: [0.0; CELLS],
            last: now,
            fresh: true,
        }
    }

    /// Shows `cover` at once.
    pub fn show(&mut self, cover: Cover) {
        self.cover = cover;
        self.next = None;
        self.change = None;
        self.step = 0;
        self.heat = [0.0; CELLS];
        self.fresh = true;
    }

    /// Changes to `cover` through the coarse blocks.
    pub fn set(&mut self, cover: Cover, now: Instant) {
        if self.next.is_none() && self.cover == cover {
            return;
        }
        // Not yet swapped: only what comes next changes.
        if self.next.replace(cover).is_none() {
            self.change = Some(now);
            self.step = 0;
        }
        self.fresh = true;
    }

    /// Lights the squares around `at` (0 to 1 both ways).
    pub fn hover(&mut self, at: (f32, f32), now: Instant) {
        if !self.lit() {
            // Nothing was fading, so no time has passed for it.
            self.last = now;
        }
        let cell = |v: f32| (v * SIDE as f32).floor() as i32;
        let (cx, cy) = (cell(at.0), cell(at.1));
        for dy in -BRUSH..=BRUSH {
            for dx in -BRUSH..=BRUSH {
                let (x, y) = (cx + dx, cy + dy);
                if !(0..SIDE as i32).contains(&x) || !(0..SIDE as i32).contains(&y) {
                    continue;
                }
                let d = ((dx * dx + dy * dy) as f32).sqrt();
                let strength = (1.0 - d / (BRUSH as f32 + 0.5)).max(0.0).powi(2);
                let heat = &mut self.heat[y as usize * SIDE + x as usize];
                *heat = (*heat + strength * 0.9).min(1.0);
            }
        }
        self.fresh = true;
    }

    fn lit(&self) -> bool {
        self.heat.iter().any(|h| *h > 0.0)
    }

    /// Moves the animations on to `now`; call before drawing.
    pub fn tick(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f32();
        self.last = now;
        for h in &mut self.heat {
            *h = (*h - dt * FADE).max(0.0);
        }
        if let Some(start) = self.change {
            let t = now.saturating_duration_since(start).as_millis();
            self.step = (t / STEP.as_millis()).min(STEPS.into()) as u32;
            if self.step >= STEPS / 2
                && let Some(next) = self.next.take()
            {
                self.cover = next;
                self.heat = [0.0; CELLS];
            }
            if self.step == STEPS {
                self.change = None;
                self.step = 0;
            }
        }
        self.fresh = false;
    }

    /// Another frame is needed.
    pub fn animating(&self) -> bool {
        self.fresh || self.change.is_some() || self.lit()
    }

    /// Squares along one side right now: 32, fewer during a change.
    pub fn cells(&self) -> u32 {
        // Squares of 3, 6, ... 18 and back to 3 hundredths of the side.
        let growth = self.step.min(STEPS - self.step).min(STEPS / 2 - 1);
        match growth {
            0 => SIDE as u32,
            n => 100 / (3 + 3 * n),
        }
    }

    /// 64x32 RGBA: on the left the squares at rest, on the right their
    /// colours with how lit they are as alpha. Apart, because the light also
    /// fills the gaps between the squares.
    pub fn texture(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(CELLS * 8);
        for row in 0..SIDE {
            let cells = row * SIDE..(row + 1) * SIDE;
            for g in &self.cover.grey[cells.clone()] {
                out.extend([*g, *g, *g, 255]);
            }
            for i in cells {
                let [r, g, b] = self.cover.colour[i];
                out.extend([r, g, b, (self.heat[i] * 255.0).round() as u8]);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(grey: u8, colour: [u8; 3]) -> Cover {
        Cover {
            grey: [grey; CELLS],
            colour: [colour; CELLS],
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn hover_colours_then_fades() {
        let t = Instant::now();
        let mut m = Mosaic::new(flat(100, [200, 0, 0]), t);
        assert!(m.animating(), "the first frame");
        m.tick(t);
        assert!(!m.animating(), "at rest");
        // Long idle before the pointer comes: the light must still show.
        let t = t + ms(60_000);
        m.hover((0.5, 0.5), t);
        m.tick(t);
        // Square (16, 16), in the right half.
        let centre = (16 * 2 * SIDE + SIDE + 16) * 4;
        assert_eq!(m.texture()[centre..centre + 4], [200, 0, 0, 230]);
        assert_eq!(m.texture()[..4], [100, 100, 100, 255], "grey stays");
        assert_eq!(m.texture()[SIDE * 4 + 3], 0, "far away");
        m.tick(t + ms(500));
        let fading = m.texture()[centre + 3];
        assert!(fading > 0 && fading < 230);
        m.tick(t + ms(3000));
        assert_eq!(m.texture()[centre + 3], 0);
        assert!(!m.animating());
        // Corners don't reach outside.
        m.hover((0.0, 0.0), t);
        m.hover((1.0, 1.0), t);
    }

    #[test]
    fn change_grows_swaps_shrinks() {
        let t = Instant::now();
        let mut m = Mosaic::new(flat(10, [0; 3]), t);
        m.tick(t);
        m.set(flat(10, [0; 3]), t);
        assert!(!m.animating(), "the same cover");
        m.set(flat(250, [0; 3]), t);
        let mut seen = Vec::new();
        for step in 0..=12 {
            m.tick(t + ms(step * 30));
            seen.push((m.cells(), m.texture()[0]));
        }
        let cells: Vec<u32> = seen.iter().map(|s| s.0).collect();
        assert_eq!(cells, [32, 16, 11, 8, 6, 5, 5, 5, 6, 8, 11, 16, 32]);
        assert!(seen[..6].iter().all(|s| s.1 == 10));
        assert!(seen[6..].iter().all(|s| s.1 == 250));
        assert!(!m.animating());
    }

    #[test]
    fn a_newer_cover_replaces_the_waiting_one() {
        let t = Instant::now();
        let mut m = Mosaic::new(flat(10, [0; 3]), t);
        m.set(flat(100, [0; 3]), t);
        m.tick(t + ms(60));
        m.set(flat(200, [0; 3]), t + ms(60));
        m.tick(t + ms(360));
        assert_eq!(m.texture()[0], 200);
        assert!(!m.animating());
    }
}
