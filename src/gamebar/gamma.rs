//! Gamma boost: the level setting and the ramp sent to the compositor.

/// Levels are tenths: 10 = 1.0 (no change) … 20 = 2.0.
pub const MIN_TENTHS: u8 = 10;
pub const MAX_TENTHS: u8 = 20;
pub const DEFAULT_TENTHS: u8 = 14;

pub const LEVEL_ERROR: &str = "gamma level must be 1.0–2.0 in steps of 0.1";

/// `"1"`, `"1.4"`, `" 2.0 "` → tenths.
pub fn parse_level(s: &str) -> Result<u8, String> {
    let s = s.trim();
    let (whole, frac) = s.split_once('.').unwrap_or((s, "0"));
    let digit = |t: &str| t.len() == 1 && t.as_bytes()[0].is_ascii_digit();
    if !digit(whole) || !digit(frac) {
        return Err(LEVEL_ERROR.into());
    }
    let tenths = (whole.as_bytes()[0] - b'0') * 10 + (frac.as_bytes()[0] - b'0');
    if (MIN_TENTHS..=MAX_TENTHS).contains(&tenths) {
        Ok(tenths)
    } else {
        Err(LEVEL_ERROR.into())
    }
}

/// Tenths → `"1.4"`.
pub fn format_level(tenths: u8) -> String {
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// The R, G and B ramps (each `size` long, in that order) for `tenths`.
pub fn ramp(size: u32, tenths: u8) -> Vec<u16> {
    let n = size.max(2) as usize;
    let exponent = 10.0 / f64::from(tenths.clamp(MIN_TENTHS, MAX_TENTHS));
    let channel: Vec<u16> = (0..size as usize)
        .map(|i| ((i as f64 / (n - 1) as f64).powf(exponent) * 65535.0).round() as u16)
        .collect();
    channel.repeat(3)
}

/// What the daemon must do with the Wayland gamma control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GEffect {
    /// Get a gamma control for this output.
    Acquire(String),
    /// Destroy the control (the compositor restores the ramp).
    Release,
    /// Send the ramp for `tenths`.
    Send { size: u32, tenths: u8 },
}

/// The gamma boost's state, without Wayland.
#[derive(Debug, Default)]
pub struct Ctl {
    output: Option<String>,
    size: Option<u32>,
    tenths: u8,
    busy: bool,
}

impl Ctl {
    pub fn new(tenths: u8) -> Ctl {
        Ctl {
            tenths,
            ..Ctl::default()
        }
    }

    pub fn on(&mut self, output: String) -> Vec<GEffect> {
        self.busy = false;
        if self.output.as_deref() == Some(output.as_str()) {
            return Vec::new();
        }
        let mut fx = self.off();
        self.output = Some(output.clone());
        fx.push(GEffect::Acquire(output));
        fx
    }

    pub fn off(&mut self) -> Vec<GEffect> {
        self.size = None;
        match self.output.take() {
            Some(_) => vec![GEffect::Release],
            None => Vec::new(),
        }
    }

    pub fn level(&mut self, tenths: u8) -> Vec<GEffect> {
        self.tenths = tenths;
        self.send()
    }

    /// The compositor told the control's ramp size.
    pub fn size(&mut self, n: u32) -> Vec<GEffect> {
        if self.output.is_none() {
            return Vec::new();
        }
        self.size = Some(n);
        self.send()
    }

    /// Another client holds the gamma. Ignored once we let go: a late
    /// `failed` (an output going away) is not a busy gamma.
    pub fn failed(&mut self) -> Vec<GEffect> {
        if self.output.is_none() {
            return Vec::new();
        }
        let fx = self.off();
        self.busy = true;
        fx
    }

    pub fn output_gone(&mut self, name: &str) -> Vec<GEffect> {
        if self.output.as_deref() == Some(name) {
            self.off()
        } else {
            Vec::new()
        }
    }

    pub fn tenths(&self) -> u8 {
        self.tenths
    }

    pub fn is_on(&self) -> bool {
        self.output.is_some()
    }

    pub fn json(&self) -> crate::gamebar::proto::GammaJson {
        crate::gamebar::proto::GammaJson {
            on: self.is_on(),
            level: f64::from(self.tenths) / 10.0,
            output: self.output.clone(),
            busy: self.busy,
        }
    }

    fn send(&self) -> Vec<GEffect> {
        match (&self.output, self.size) {
            (Some(_), Some(size)) => vec![GEffect::Send {
                size,
                tenths: self.tenths,
            }],
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT: &str = "HDMI-A-1";

    #[test]
    fn on_waits_for_size() {
        let mut c = Ctl::new(14);
        assert_eq!(c.on(OUT.into()), vec![GEffect::Acquire(OUT.into())]);
        assert_eq!(
            c.size(256),
            vec![GEffect::Send {
                size: 256,
                tenths: 14
            }]
        );
        let j = c.json();
        assert!(j.on && !j.busy);
        assert_eq!(j.output.as_deref(), Some(OUT));
        assert_eq!(j.level, 1.4);
    }

    #[test]
    fn level_change_while_on_resends() {
        let mut c = Ctl::new(14);
        c.on(OUT.into());
        c.size(256);
        assert_eq!(
            c.level(16),
            vec![GEffect::Send {
                size: 256,
                tenths: 16
            }]
        );
        assert_eq!(c.json().level, 1.6);
    }

    #[test]
    fn level_while_off_only_remembers() {
        let mut c = Ctl::new(14);
        assert_eq!(c.level(18), vec![]);
        c.on(OUT.into());
        assert_eq!(
            c.size(256),
            vec![GEffect::Send {
                size: 256,
                tenths: 18
            }]
        );
    }

    #[test]
    fn off_releases() {
        let mut c = Ctl::new(14);
        assert_eq!(c.off(), vec![]);
        c.on(OUT.into());
        assert_eq!(c.off(), vec![GEffect::Release]);
        let j = c.json();
        assert!(!j.on && j.output.is_none());
        assert!(!c.is_on());
    }

    #[test]
    fn failed_marks_busy_and_releases() {
        let mut c = Ctl::new(14);
        c.on(OUT.into());
        assert_eq!(c.failed(), vec![GEffect::Release]);
        let j = c.json();
        assert!(j.busy && !j.on);
        // A late size for the released control does nothing.
        assert_eq!(c.size(256), vec![]);
    }

    #[test]
    fn failed_while_off_is_not_busy() {
        // A late failed (e.g. the output went away) after we let go.
        let mut c = Ctl::new(14);
        c.on(OUT.into());
        c.output_gone(OUT);
        assert_eq!(c.failed(), vec![]);
        assert!(!c.json().busy);
    }

    #[test]
    fn on_again_clears_busy() {
        let mut c = Ctl::new(14);
        c.on(OUT.into());
        c.failed();
        assert_eq!(c.on(OUT.into()), vec![GEffect::Acquire(OUT.into())]);
        assert!(!c.json().busy);
    }

    #[test]
    fn retarget_releases_first() {
        let mut c = Ctl::new(14);
        c.on(OUT.into());
        c.size(256);
        assert_eq!(
            c.on("LVDS-1".into()),
            vec![GEffect::Release, GEffect::Acquire("LVDS-1".into())]
        );
        // The new control reports its own size before anything is sent.
        assert_eq!(c.level(15), vec![]);
        assert_eq!(
            c.size(1024),
            vec![GEffect::Send {
                size: 1024,
                tenths: 15
            }]
        );
    }

    #[test]
    fn on_same_output_twice_is_a_no_op() {
        let mut c = Ctl::new(14);
        c.on(OUT.into());
        c.size(256);
        assert_eq!(c.on(OUT.into()), vec![]);
    }

    #[test]
    fn output_removed_turns_gamma_off() {
        let mut c = Ctl::new(14);
        c.on(OUT.into());
        c.size(256);
        assert_eq!(c.output_gone("LVDS-1"), vec![]);
        assert_eq!(c.output_gone(OUT), vec![GEffect::Release]);
        assert!(!c.json().on);
    }

    #[test]
    fn ramp_identity_at_1_0() {
        let r = ramp(256, 10);
        assert_eq!(r.len(), 3 * 256);
        for i in 0..256 {
            let want = (i as f64 / 255.0 * 65535.0).round() as u16;
            assert_eq!(r[i], want, "R[{i}]");
            assert_eq!(r[256 + i], want, "G[{i}]");
            assert_eq!(r[512 + i], want, "B[{i}]");
        }
    }

    #[test]
    fn ramp_brightens_midtones() {
        let base = ramp(256, 10);
        let boosted = ramp(256, 14);
        assert!(boosted[128] > base[128]);
        assert_eq!(boosted[0], 0);
        assert_eq!(boosted[255], 65535);
        assert!(boosted[..256].windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn level_parse_accepts() {
        assert_eq!(parse_level("1"), Ok(10));
        assert_eq!(parse_level("1.0"), Ok(10));
        assert_eq!(parse_level("1.4"), Ok(14));
        assert_eq!(parse_level("2.0"), Ok(20));
        assert_eq!(parse_level(" 1.6 "), Ok(16));
    }

    #[test]
    fn level_parse_rejects() {
        for bad in ["0.9", "2.1", "2.5", "1.45", "abc", ""] {
            assert_eq!(parse_level(bad), Err(LEVEL_ERROR.to_string()), "{bad:?}");
        }
    }

    #[test]
    fn format_level_roundtrip() {
        for t in MIN_TENTHS..=MAX_TENTHS {
            assert_eq!(parse_level(&format_level(t)), Ok(t));
        }
        assert_eq!(format_level(14), "1.4");
        assert_eq!(format_level(20), "2.0");
    }
}
