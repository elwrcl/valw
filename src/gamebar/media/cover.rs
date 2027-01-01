//! A track's cover, reduced to the 32x32 squares of the mosaic.

use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use image::{ImageReader, Limits, RgbImage, imageops};

/// Squares along one side.
pub const SIDE: usize = 32;
pub const CELLS: usize = SIDE * SIDE;
/// Covers are small; more than this is not one.
const MAX_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Cover {
    /// What a square shows at rest.
    pub grey: [u8; CELLS],
    /// What it lights up in under the pointer.
    pub colour: [[u8; 3]; CELLS],
}

impl Cover {
    /// The middle square of `img`, averaged down to one colour per cell.
    pub fn from_image(img: &RgbImage) -> Cover {
        let side = img.width().min(img.height());
        let (x, y) = ((img.width() - side) / 2, (img.height() - side) / 2);
        let square = imageops::crop_imm(img, x, y, side, side).to_image();
        let small = imageops::thumbnail(&square, SIDE as u32, SIDE as u32);
        let mut cover = Cover {
            grey: [0; CELLS],
            colour: [[0; 3]; CELLS],
        };
        for (i, p) in small.pixels().enumerate() {
            let [r, g, b] = p.0.map(f32::from);
            let lum = 0.299 * r + 0.587 * g + 0.114 * b;
            // Stretched a little: dark covers stay readable.
            cover.grey[i] = ((lum - 10.0) * (255.0 / 235.0)).round().clamp(0.0, 255.0) as u8;
            cover.colour[i] = p.0;
        }
        cover
    }

    /// Noise brighter towards the middle, for tracks without a cover; the
    /// same `seed` gives the same picture. Lights up in `tint`.
    pub fn pattern(seed: &str, tint: [f32; 3]) -> Cover {
        let mut state = seed
            .bytes()
            .fold(42u64, |h, b| (h * 31 + u64::from(b)) % 2_147_483_647)
            .max(1);
        let mut noise = || {
            state = state * 16807 % 2_147_483_647;
            state as f32 / 2_147_483_647.0
        };
        let half = SIDE as f32 / 2.0;
        let grey = std::array::from_fn(|i| {
            let dx = ((i % SIDE) as f32 - half) / half;
            let dy = ((i / SIDE) as f32 - half) / half;
            let v = (1.0 - dx.hypot(dy) * 0.55) * 210.0 + noise() * 70.0 - 30.0;
            v.round().clamp(0.0, 255.0) as u8
        });
        Cover {
            grey,
            colour: [tint.map(|c| (c * 255.0).round() as u8); CELLS],
        }
    }
}

/// The path of a `file://` URL.
fn file_path(url: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let rest = url.strip_prefix("file://")?;
    let bytes = &rest.as_bytes()[rest.find('/')?..];
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(hex.unwrap_or(bytes[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    Some(std::ffi::OsString::from_vec(out).into())
}

fn limited(from: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    from.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_BYTES, "the cover is too big");
    Ok(bytes)
}

fn download(url: &str) -> Result<Vec<u8>> {
    let mut child = Command::new("curl")
        // First, so no ~/.curlrc changes what this does.
        .args(["-q", "-sfLg", "--max-time", "5", "--max-redirs", "5"])
        .args(["--proto", "=http,https", "--max-filesize"])
        .arg(MAX_BYTES.to_string())
        .args(["--url", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not run curl")?;
    let bytes = child
        .stdout
        .take()
        .context("no output from curl")
        .and_then(limited);
    if bytes.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let bytes = bytes?;
    ensure!(status.success(), "curl failed ({status})");
    Ok(bytes)
}

/// Fetches and reduces the cover at `url`. Blocks; not for the UI thread.
pub fn load(url: &str) -> Result<Cover> {
    let bytes = if let Some(path) = file_path(url) {
        let file = std::fs::metadata(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        // Opening a pipe would block for good.
        ensure!(file.is_file(), "{} is not a file", path.display());
        limited(std::fs::File::open(&path)?)?
    } else if url.starts_with("http://") || url.starts_with("https://") {
        download(url)?
    } else {
        bail!("unsupported cover address");
    };
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().context("could not read the cover")?;
    ensure!(img.width() > 0 && img.height() > 0, "the cover is empty");
    Ok(Cover::from_image(&img.to_rgb8()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn grey_and_colour_from_image() {
        let img = RgbImage::from_fn(64, 64, |x, _| {
            if x < 32 {
                Rgb([255, 0, 0])
            } else {
                Rgb([255; 3])
            }
        });
        let c = Cover::from_image(&img);
        assert_eq!(c.colour[0], [255, 0, 0]);
        // (0.299 * 255 - 10) * 255 / 235
        assert_eq!(c.grey[0], 72);
        assert_eq!(c.grey[SIDE - 1], 255);
    }

    #[test]
    fn wide_covers_are_cropped() {
        // Red edges beside a green middle square.
        let img = RgbImage::from_fn(128, 64, |x, _| {
            if (32..96).contains(&x) {
                Rgb([0, 255, 0])
            } else {
                Rgb([255, 0, 0])
            }
        });
        assert!(
            Cover::from_image(&img)
                .colour
                .iter()
                .all(|c| *c == [0, 255, 0])
        );
        // Smaller than the grid still works.
        Cover::from_image(&RgbImage::new(3, 1));
    }

    #[test]
    fn pattern_is_stable_per_seed() {
        let c = Cover::pattern("a", [1.0, 0.5, 0.0]);
        assert_eq!(c, Cover::pattern("a", [1.0, 0.5, 0.0]));
        assert_ne!(c.grey, Cover::pattern("b", [1.0; 3]).grey);
        assert_eq!(c.colour[7], [255, 128, 0]);
        let middle = c.grey[SIDE * SIDE / 2 + SIDE / 2];
        assert!(middle > c.grey[0]);
    }

    #[test]
    fn file_urls_are_decoded() {
        let p = |u| file_path(u).map(|p| p.to_str().unwrap().to_string());
        assert_eq!(p("file:///a/b%20c.png").as_deref(), Some("/a/b c.png"));
        assert_eq!(p("file:///%C3%BC.png").as_deref(), Some("/ü.png"));
        assert_eq!(p("file://localhost/a.png").as_deref(), Some("/a.png"));
        assert_eq!(p("file:///100%.png").as_deref(), Some("/100%.png"));
        assert_eq!(p("https://x/a.png"), None);
    }

    #[test]
    fn broken_and_other_schemes_fail() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.jpg");
        let url = format!("file://{}", file.display());
        assert!(load(&url).is_err(), "missing");
        std::fs::write(&file, b"not an image").unwrap();
        assert!(load(&url).is_err(), "broken");
        std::fs::File::create(&file)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert!(load(&url).is_err(), "too big");
        assert!(load(&format!("file://{}", dir.path().display())).is_err());
        assert!(load("data:image/png;base64,AAAA").is_err());
        assert!(load("-o/tmp/x").is_err());
        // Whatever its name says, a PNG is read as one.
        RgbImage::from_pixel(40, 40, Rgb([9, 99, 9]))
            .save_with_format(&file, image::ImageFormat::Png)
            .unwrap();
        assert_eq!(load(&url).unwrap().colour[0], [9, 99, 9]);
    }
}
