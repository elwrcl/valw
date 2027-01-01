//! Small versions of the wallpapers: made once, kept on disk, and read by
//! worker threads so the picker never waits for a 24-megapixel original.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, ensure};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbImage, imageops::FilterType};

/// A preview covers this, in px: the centre slot at its largest.
pub const SIZE: (u32, u32) = (960, 600);
/// Previews this far from the centre are held ready.
pub const NEAR: usize = 4;
const WORKERS: usize = 2;
const EXTENSIONS: [&str; 6] = ["jpg", "jpeg", "png", "webp", "bmp", "gif"];
/// Part of every name: raise it when previews change.
const VERSION: u64 = 1;

/// The images directly in `dir`, by name.
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let known = p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
            known && p.is_file()
        })
        .collect();
    files.sort();
    files
}

/// `$XDG_CACHE_HOME/valw/wallpapers`.
pub fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| crate::config::home().join(".cache"))
        .join("valw/wallpapers")
}

/// FNV-1a: stable across builds, unlike std's hasher.
fn hash(parts: &[&[u8]]) -> u64 {
    parts
        .iter()
        .flat_map(|p| p.iter().chain(&[0]))
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// What the names of `dir`'s previews start with.
fn prefix(dir: &Path) -> String {
    format!("{:016x}-", hash(&[dir.as_os_str().as_encoded_bytes()]))
}

/// The preview's file name; another one once the image has changed.
fn name(path: &Path) -> Result<String> {
    let meta = path.metadata()?;
    let modified = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let file = hash(&[
        path.as_os_str().as_encoded_bytes(),
        &meta.len().to_le_bytes(),
        &modified.to_le_bytes(),
        &VERSION.to_le_bytes(),
    ]);
    let dir = prefix(path.parent().unwrap_or(Path::new("/")));
    Ok(format!("{dir}{file:016x}.jpg"))
}

/// Reads `path` and shrinks it until it just covers `SIZE`.
fn make(path: &Path) -> Result<RgbImage> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(1024 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let turned = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder)?;
    let (w, h) = (img.width(), img.height());
    ensure!(w > 0 && h > 0, "the image is empty");
    img.apply_orientation(turned);
    let (w, h) = (img.width() as f32, img.height() as f32);
    let k = (SIZE.0 as f32 / w).max(SIZE.1 as f32 / h);
    if k < 1.0 {
        let to = |k: f32| {
            (
                ((w * k).round() as u32).max(1),
                ((h * k).round() as u32).max(1),
            )
        };
        // Averaging most of the way is fast; the last step keeps it crisp.
        if k < 0.5 {
            let (w, h) = to(k * 2.0);
            img = img.thumbnail_exact(w, h);
        }
        let (w, h) = to(k);
        img = img.resize_exact(w, h, FilterType::CatmullRom);
    }
    Ok(img.to_rgb8())
}

/// The preview of `path`, from `cache` or made now and put there. With
/// `read` false it only makes sure the cache has it.
fn preview(cache: &Path, path: &Path, read: bool) -> Result<Option<RgbImage>> {
    let file = cache.join(name(path)?);
    if file.is_file() {
        if !read {
            return Ok(None);
        }
        match image::open(&file) {
            Ok(img) => return Ok(Some(img.to_rgb8())),
            Err(e) => tracing::info!("making {} again: {e}", file.display()),
        }
    }
    let img = make(path).with_context(|| format!("could not read {}", path.display()))?;
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 92).encode_image(&img)?;
    // Without a cache the picker still works, just slower next time.
    if let Err(e) = std::fs::create_dir_all(cache)
        .map_err(Into::into)
        .and_then(|()| crate::output::write_atomic(&file, &jpeg))
    {
        tracing::warn!("could not keep a wallpaper preview: {e:#}");
    }
    Ok(read.then_some(img))
}

/// Deletes the previews of `dir`'s images that are gone or have changed.
fn clean(cache: &Path, dir: &Path, files: &[PathBuf]) {
    let keep: Vec<String> = files.iter().filter_map(|f| name(f).ok()).collect();
    let prefix = prefix(dir);
    for entry in std::fs::read_dir(cache).into_iter().flatten().flatten() {
        let found = entry.file_name();
        let Some(found) = found.to_str() else {
            continue;
        };
        if found.starts_with(&prefix) && !keep.iter().any(|k| k == found) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// How far apart `a` and `b` are in a circle of `n`.
pub fn distance(a: usize, b: usize, n: usize) -> usize {
    let d = a.abs_diff(b);
    d.min(n - d)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Slot {
    Todo,
    Working,
    /// On disk, not handed out.
    Cached,
    Sent,
    Broken,
}

/// Which preview to work on next.
struct Queue {
    slots: Vec<Slot>,
    centre: usize,
    stop: bool,
}

impl Queue {
    fn near(&self, i: usize) -> bool {
        distance(i, self.centre, self.slots.len()) <= NEAR
    }

    /// The nearest preview to hand out, else the nearest to put on disk
    /// (`false`).
    fn next(&mut self) -> Option<(usize, bool)> {
        let n = self.slots.len();
        let (i, near) = (0..n)
            .filter(|&i| match self.slots[i] {
                Slot::Todo => true,
                Slot::Cached => self.near(i),
                _ => false,
            })
            .map(|i| (distance(i, self.centre, n), i))
            .min()
            .map(|(_, i)| (i, self.near(i)))?;
        self.slots[i] = Slot::Working;
        Some((i, near))
    }

    /// Work on `i` ended; true if the result is to be handed out.
    fn done(&mut self, i: usize, loaded: bool, broken: bool) -> bool {
        let send = broken || (loaded && self.near(i));
        self.slots[i] = match (broken, send) {
            (true, _) => Slot::Broken,
            (false, true) => Slot::Sent,
            (false, false) => Slot::Cached,
        };
        send
    }

    /// The picker moved; it drops what is no longer near.
    fn recentre(&mut self, centre: usize) {
        self.centre = centre;
        for i in 0..self.slots.len() {
            if self.slots[i] == Slot::Sent && !self.near(i) {
                self.slots[i] = Slot::Cached;
            }
        }
    }
}

/// Image `.0`'s preview, or None if it can't be read.
pub type Loaded = (usize, Option<RgbImage>);

/// The worker threads; they stop after their current image once dropped.
pub struct Loader {
    shared: Arc<(Mutex<Queue>, Condvar)>,
}

fn lock(shared: &(Mutex<Queue>, Condvar)) -> MutexGuard<'_, Queue> {
    shared.0.lock().unwrap_or_else(|e| e.into_inner())
}

impl Loader {
    pub fn spawn(
        dir: &Path,
        files: Vec<PathBuf>,
        centre: usize,
        cache: PathBuf,
        send: impl Fn(Loaded) + Send + Clone + 'static,
    ) -> Loader {
        let shared = Arc::new((
            Mutex::new(Queue {
                slots: vec![Slot::Todo; files.len()],
                centre,
                stop: false,
            }),
            Condvar::new(),
        ));
        let files = Arc::new(files);
        for worker in 0..WORKERS {
            let (shared, files, cache) = (shared.clone(), files.clone(), cache.clone());
            let (send, dir) = (send.clone(), dir.to_path_buf());
            let spawned = std::thread::Builder::new()
                .name("valw-previews".into())
                .spawn(move || {
                    work(&shared, &files, &cache, send);
                    if worker == 0 {
                        clean(&cache, &dir, &files);
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!("no preview worker: {e}");
            }
        }
        Loader { shared }
    }

    pub fn recentre(&self, centre: usize) {
        lock(&self.shared).recentre(centre);
        self.shared.1.notify_all();
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        lock(&self.shared).stop = true;
        self.shared.1.notify_all();
    }
}

fn work(shared: &(Mutex<Queue>, Condvar), files: &[PathBuf], cache: &Path, send: impl Fn(Loaded)) {
    loop {
        let (i, read) = {
            let mut queue = lock(shared);
            loop {
                if queue.stop {
                    return;
                }
                if let Some(job) = queue.next() {
                    break job;
                }
                queue = shared.1.wait(queue).unwrap_or_else(|e| e.into_inner());
            }
        };
        // A decoder that panics on a strange file must not take the
        // worker (and the slot) with it.
        let result = std::panic::catch_unwind(|| preview(cache, &files[i], read))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the decoder failed")));
        let (img, broken) = match result {
            Ok(img) => (img, false),
            Err(e) => {
                tracing::info!("no preview: {e:#}");
                (None, true)
            }
        };
        if lock(shared).done(i, img.is_some(), broken) {
            send((i, img));
        }
        // What this one skipped may be near by now.
        shared.1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use std::time::Duration;

    fn save(path: &Path, w: u32, h: u32) {
        RgbImage::from_pixel(w, h, Rgb([10, 200, 30]))
            .save(path)
            .unwrap();
    }

    #[test]
    fn lists_images_by_name() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["b.PNG", "a.jpg", "notes.txt", "c.webp"] {
            std::fs::write(dir.path().join(f), b"x").unwrap();
        }
        std::fs::create_dir(dir.path().join("d.png")).unwrap();
        let names: Vec<_> = list(dir.path())
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["a.jpg", "b.PNG", "c.webp"]);
        assert!(list(Path::new("/nonexistent")).is_empty());
    }

    #[test]
    fn name_changes_with_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
        std::fs::write(&a, b"1").unwrap();
        std::fs::write(&b, b"1").unwrap();
        let before = name(&a).unwrap();
        assert_eq!(before, name(&a).unwrap());
        assert_ne!(before, name(&b).unwrap());
        std::fs::write(&a, b"22").unwrap();
        assert_ne!(before, name(&a).unwrap());
        assert!(before.starts_with(&prefix(dir.path())));
    }

    #[test]
    fn preview_covers_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.png");
        for ((w, h), want) in [
            ((3840, 2160), (1067, 600)),
            ((1000, 2000), (960, 1920)),
            ((1920, 1200), (960, 600)),
            ((640, 480), (640, 480)),
        ] {
            save(&file, w, h);
            let got = make(&file).unwrap();
            assert_eq!(got.dimensions(), want, "{w}x{h}");
            assert_eq!(got.get_pixel(5, 5).0, [10, 200, 30]);
        }
    }

    #[test]
    fn preview_turns_photos() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.jpg");
        save(&file, 300, 200);
        // An EXIF block that says "turned by 90 degrees", after the SOI.
        let jpeg = std::fs::read(&file).unwrap();
        let mut tiff = b"Exif\0\0II*\0\x08\0\0\0\x01\0".to_vec();
        tiff.extend([0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
        let mut out = jpeg[..2].to_vec();
        out.extend([0xff, 0xe1]);
        out.extend((tiff.len() as u16 + 2).to_be_bytes());
        out.extend(tiff);
        out.extend(&jpeg[2..]);
        std::fs::write(&file, out).unwrap();
        assert_eq!(make(&file).unwrap().dimensions(), (200, 300));
    }

    #[test]
    fn cache_is_used_and_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
        save(&a, 64, 64);
        save(&b, 64, 64);
        assert!(preview(&cache, &a, false).unwrap().is_none());
        preview(&cache, &b, true).unwrap().unwrap();
        let kept = cache.join(name(&a).unwrap());
        assert!(kept.is_file());
        // What is shown comes from the cache...
        save(&kept, 20, 20);
        let got = preview(&cache, &a, true).unwrap().unwrap();
        assert_eq!(got.width(), 20);
        // ...unless that is broken.
        std::fs::write(&kept, b"half").unwrap();
        let got = preview(&cache, &a, true).unwrap().unwrap();
        assert_eq!(got.width(), 64);

        let other = cache.join("0000000000000000-1.jpg");
        std::fs::write(&other, b"another folder's").unwrap();
        clean(&cache, dir.path(), std::slice::from_ref(&a));
        assert!(kept.is_file() && other.is_file());
        assert!(!cache.join(name(&b).unwrap()).exists());
    }

    fn queue(n: usize, centre: usize) -> Queue {
        Queue {
            slots: vec![Slot::Todo; n],
            centre,
            stop: false,
        }
    }

    #[test]
    fn near_ones_first_then_the_rest() {
        let mut q = queue(100, 0);
        let order: Vec<_> = std::iter::from_fn(|| {
            let job = q.next()?;
            assert_eq!(q.done(job.0, job.1, false), job.1);
            Some(job)
        })
        .collect();
        assert_eq!(order.len(), 100, "each once");
        assert_eq!(order[..3], [(0, true), (1, true), (99, true)]);
        assert_eq!(order.iter().filter(|j| j.1).count(), 2 * NEAR + 1);
        assert!(order[..2 * NEAR + 1].iter().all(|j| j.1));
    }

    #[test]
    fn leaving_the_window_reloads() {
        let mut q = queue(100, 0);
        assert_eq!(q.next(), Some((0, true)));
        // Moved away while it loaded: not handed out.
        q.recentre(50);
        assert!(!q.done(0, true, false));
        assert_eq!(q.next(), Some((50, true)));
        assert!(q.done(50, true, false));
        q.recentre(0);
        assert_eq!(q.next(), Some((0, true)), "again");
        assert!(q.done(0, true, false));
        q.recentre(50);
        assert_eq!(q.next(), Some((50, true)), "was dropped when it left");
    }

    #[test]
    fn broken_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
        std::fs::write(&a, b"no image").unwrap();
        save(&b, 64, 64);
        let (tx, rx) = std::sync::mpsc::channel();
        let loader = Loader::spawn(
            dir.path(),
            list(dir.path()),
            0,
            dir.path().join("cache"),
            move |l| {
                let _ = tx.send(l);
            },
        );
        let mut got: Vec<_> = (0..2)
            .map(|_| rx.recv_timeout(Duration::from_secs(10)).unwrap())
            .map(|(i, img)| (i, img.is_some()))
            .collect();
        got.sort();
        assert_eq!(got, [(0, false), (1, true)]);
        loader.recentre(1);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(loader);
        // The workers hold the sender; it goes when they end.
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
