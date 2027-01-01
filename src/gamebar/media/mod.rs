//! What is playing, for the gamebar's MEDIA card. A worker thread asks the
//! players over D-Bus while the panel is open and sleeps while it is closed.

pub mod cover;
pub mod mosaic;
pub mod mpris;

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use self::cover::Cover;

/// How often the players are asked while the panel is open.
const POLL: Duration = Duration::from_millis(500);
/// The next look after a command, so its effect shows at once.
const SOON: Duration = Duration::from_millis(100);

/// One MPRIS player as it is now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Player {
    pub name: String,
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub art_url: String,
    pub track_id: Option<String>,
    pub position_us: i64,
    pub length_us: Option<i64>,
    pub can_toggle: bool,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_seek: bool,
}

/// What the card shows; the default is "no player".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    pub player: bool,
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub art_url: String,
    /// Whole seconds, so the card redraws at most once a second.
    pub position: u64,
    pub length: Option<u64>,
    pub can_toggle: bool,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_seek: bool,
}

impl From<&Player> for View {
    fn from(p: &Player) -> View {
        let secs = |us: i64| (us.max(0) / 1_000_000) as u64;
        View {
            player: true,
            playing: p.playing,
            title: p.title.clone(),
            artist: p.artist.clone(),
            art_url: p.art_url.clone(),
            position: secs(p.position_us),
            length: p.length_us.map(secs).filter(|l| *l > 0),
            can_toggle: p.can_toggle,
            can_next: p.can_next,
            can_prev: p.can_prev,
            can_seek: p.can_seek,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    Toggle,
    Next,
    Previous,
    /// To this second of the track.
    Seek(u64),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    View(View),
    /// The cover at `url`, or None if it could not be loaded.
    Cover {
        url: String,
        cover: Option<Box<Cover>>,
    },
}

/// The players, real or faked.
pub trait Bus {
    fn players(&mut self) -> Vec<Player>;
    fn run(&mut self, player: &Player, command: Command);
}

/// Picks the player to show, remembering which one was used last.
#[derive(Debug, Default)]
struct Chooser {
    playing: HashMap<String, bool>,
    last: Option<String>,
}

impl Chooser {
    /// The playing one, else the one that last started or stopped, else the
    /// first.
    fn choose<'a>(&mut self, players: &'a [Player]) -> Option<&'a Player> {
        for p in players {
            if self
                .playing
                .insert(p.name.clone(), p.playing)
                .is_some_and(|before| before != p.playing)
                || p.playing && self.last.is_none()
            {
                self.last = Some(p.name.clone());
            }
        }
        self.playing
            .retain(|name, _| players.iter().any(|p| p.name == *name));
        players
            .iter()
            .find(|p| p.playing)
            .or_else(|| players.iter().find(|p| Some(&p.name) == self.last.as_ref()))
            .or(players.first())
    }
}

enum Msg {
    Open,
    Close,
    Run(Command),
    Loaded(String, Option<Box<Cover>>),
    Quit,
}

/// The worker's handle. The thread ends when this is dropped.
pub struct Watcher {
    tx: Sender<Msg>,
}

impl Watcher {
    pub fn new(send: impl Fn(Event) + Send + 'static) -> Watcher {
        Watcher::with(mpris::SessionBus::default(), cover::load, send)
    }

    fn with(
        bus: impl Bus + Send + 'static,
        load: fn(&str) -> anyhow::Result<Cover>,
        send: impl Fn(Event) + Send + 'static,
    ) -> Watcher {
        let (tx, rx) = mpsc::channel();
        let loaded = tx.clone();
        let spawned = std::thread::Builder::new()
            .name("valw-media".into())
            .spawn(move || Worker::new(bus, load, send, loaded).run(rx));
        if let Err(e) = spawned {
            tracing::warn!("no media card: {e}");
        }
        Watcher { tx }
    }

    /// The panel opened: report now and keep reporting.
    pub fn open(&self) {
        let _ = self.tx.send(Msg::Open);
    }

    pub fn close(&self) {
        let _ = self.tx.send(Msg::Close);
    }

    pub fn run(&self, command: Command) {
        let _ = self.tx.send(Msg::Run(command));
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // The worker holds a sender itself, so the channel never just ends.
        let _ = self.tx.send(Msg::Quit);
    }
}

struct Worker<B, S> {
    bus: B,
    load: fn(&str) -> anyhow::Result<Cover>,
    send: S,
    loaded: Sender<Msg>,
    chooser: Chooser,
    shown: Option<Player>,
    /// The last view sent since the panel opened.
    sent: Option<View>,
    /// The cover loaded (or being loaded) last, kept for the next open.
    url: String,
    cover: Option<Option<Box<Cover>>>,
}

impl<B: Bus, S: Fn(Event)> Worker<B, S> {
    fn new(
        bus: B,
        load: fn(&str) -> anyhow::Result<Cover>,
        send: S,
        loaded: Sender<Msg>,
    ) -> Worker<B, S> {
        Worker {
            bus,
            load,
            send,
            loaded,
            chooser: Chooser::default(),
            shown: None,
            sent: None,
            url: String::new(),
            cover: None,
        }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        let mut open = false;
        let mut wait = POLL;
        loop {
            let msg = if open {
                match rx.recv_timeout(wait) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match rx.recv() {
                    Ok(msg) => Some(msg),
                    Err(_) => return,
                }
            };
            wait = POLL;
            match msg {
                Some(Msg::Open) => {
                    open = true;
                    self.sent = None;
                    self.poll();
                }
                Some(Msg::Close) => open = false,
                Some(Msg::Quit) => return,
                Some(Msg::Run(command)) => {
                    if let Some(p) = &self.shown {
                        self.bus.run(p, command);
                    }
                    wait = SOON;
                }
                Some(Msg::Loaded(url, cover)) => {
                    if url == self.url {
                        self.cover = Some(cover.clone());
                        (self.send)(Event::Cover { url, cover });
                    }
                }
                None => self.poll(),
            }
        }
    }

    fn poll(&mut self) {
        let players = self.bus.players();
        self.shown = self.chooser.choose(&players).cloned();
        let view = self.shown.as_ref().map(View::from).unwrap_or_default();
        if self.sent.as_ref() == Some(&view) {
            return;
        }
        let first = self.sent.is_none();
        let url = view.art_url.clone();
        (self.send)(Event::View(view.clone()));
        self.sent = Some(view);
        if url.is_empty() {
            return;
        }
        if url != self.url {
            self.url = url.clone();
            self.cover = None;
            let (load, loaded) = (self.load, self.loaded.clone());
            let spawned = std::thread::Builder::new()
                .name("valw-cover".into())
                .spawn(move || {
                    let cover = load(&url)
                        .map(Box::new)
                        .inspect_err(|e| tracing::info!("no cover: {e:#}"))
                        .ok();
                    let _ = loaded.send(Msg::Loaded(url, cover));
                });
            if let Err(e) = spawned {
                tracing::warn!("no cover: {e}");
            }
        } else if first && let Some(cover) = &self.cover {
            (self.send)(Event::Cover {
                url,
                cover: cover.clone(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn player(name: &str, playing: bool) -> Player {
        Player {
            name: name.into(),
            playing,
            title: format!("{name} title"),
            ..Player::default()
        }
    }

    #[test]
    fn playing_wins_then_last_then_first() {
        let mut c = Chooser::default();
        let name = |p: Option<&Player>| p.map(|p| p.name.clone());
        assert_eq!(name(c.choose(&[])), None);
        let paused = [player("a", false), player("b", false)];
        assert_eq!(name(c.choose(&paused)).as_deref(), Some("a"), "the first");
        let b_plays = [player("a", false), player("b", true)];
        assert_eq!(name(c.choose(&b_plays)).as_deref(), Some("b"));
        assert_eq!(name(c.choose(&paused)).as_deref(), Some("b"), "used last");
        assert_eq!(name(c.choose(&paused[..1])).as_deref(), Some("a"), "b quit");
    }

    #[derive(Clone, Default)]
    struct Fake {
        players: Arc<Mutex<Vec<Player>>>,
        polls: Arc<AtomicUsize>,
        ran: Arc<Mutex<Vec<(String, Command)>>>,
    }

    impl Bus for Fake {
        fn players(&mut self) -> Vec<Player> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            self.players.lock().unwrap().clone()
        }

        fn run(&mut self, p: &Player, c: Command) {
            self.ran.lock().unwrap().push((p.name.clone(), c));
        }
    }

    fn watch(fake: &Fake) -> (Watcher, Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        let load = |url: &str| {
            anyhow::ensure!(url != "bad", "broken");
            Ok(Cover::pattern(url, [1.0; 3]))
        };
        let w = Watcher::with(fake.clone(), load, move |e| {
            let _ = tx.send(e);
        });
        (w, rx)
    }

    fn next(rx: &Receiver<Event>) -> Event {
        rx.recv_timeout(Duration::from_secs(5)).expect("an event")
    }

    #[test]
    fn closed_watcher_does_not_poll() {
        let fake = Fake::default();
        let (w, rx) = watch(&fake);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(fake.polls.load(Ordering::SeqCst), 0);
        w.open();
        assert_eq!(next(&rx), Event::View(View::default()));
        w.close();
        // Through the queue: a command after the close has been handled.
        std::thread::sleep(Duration::from_millis(50));
        let polls = fake.polls.load(Ordering::SeqCst);
        std::thread::sleep(POLL + Duration::from_millis(200));
        assert_eq!(fake.polls.load(Ordering::SeqCst), polls);
    }

    #[test]
    fn command_goes_to_the_shown_player() {
        let fake = Fake::default();
        *fake.players.lock().unwrap() = vec![player("a", false), player("b", true)];
        let (w, rx) = watch(&fake);
        w.open();
        assert!(matches!(next(&rx), Event::View(v) if v.title == "b title"));
        w.run(Command::Next);
        *fake.players.lock().unwrap() = vec![];
        assert_eq!(next(&rx), Event::View(View::default()));
        assert_eq!(
            *fake.ran.lock().unwrap(),
            vec![("b".to_string(), Command::Next)]
        );
    }

    #[test]
    fn cover_follows_the_view_and_is_kept_for_the_next_open() {
        let fake = Fake::default();
        let with = |url: &str| Player {
            art_url: url.into(),
            ..player("a", false)
        };
        *fake.players.lock().unwrap() = vec![with("good")];
        let (w, rx) = watch(&fake);
        for _ in 0..2 {
            w.open();
            assert!(matches!(next(&rx), Event::View(v) if v.art_url == "good"));
            assert!(matches!(next(&rx), Event::Cover { url, cover: Some(_) } if url == "good"));
            w.close();
        }
        *fake.players.lock().unwrap() = vec![with("bad")];
        w.open();
        assert!(matches!(next(&rx), Event::View(_)));
        assert!(matches!(next(&rx), Event::Cover { url, cover: None } if url == "bad"));
    }
}
