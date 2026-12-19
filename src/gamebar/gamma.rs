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

// Used once the daemon holds the gamma control (next change).
#[allow(dead_code)]
/// The R, G and B ramps (each `size` long, in that order) for `tenths`.
pub fn ramp(size: u32, tenths: u8) -> Vec<u16> {
    let n = size.max(2) as usize;
    let exponent = 10.0 / f64::from(tenths.clamp(MIN_TENTHS, MAX_TENTHS));
    let channel: Vec<u16> = (0..size as usize)
        .map(|i| ((i as f64 / (n - 1) as f64).powf(exponent) * 65535.0).round() as u16)
        .collect();
    channel.repeat(3)
}

#[cfg(test)]
mod tests {
    use super::*;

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
