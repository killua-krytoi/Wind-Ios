//! What is playing on this computer, from the media controls of Windows (SPEC 30.1): Spotify, browsers and most players report to them.
//!
//! One thread of its own asks and listens, as an app that hangs may keep it waiting. The UI thread only gets finished [`Track`]s.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionMediaProperties as Properties, GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Storage::Streams::{Buffer, DataReader, InputStreamOptions};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::{Error, HSTRING, Result};

use crate::gfx::{Gfx, Picture};

#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub cover: Option<Arc<Cover>>,
    pub playing: bool,
    /// None for a stream without an end, and if the player does not tell.
    pub timeline: Option<Timeline>,
    pub can: Can,
}

/// What the player lets others do.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Can {
    pub play: bool,
    pub next: bool,
    pub previous: bool,
    pub seek: bool,
}

/// In seconds. Players tell the place only now and then, so it is counted on from there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Timeline {
    pub length: f64,
    pub place: f64,
    pub at: Instant,
    pub rate: f64,
}

impl Timeline {
    pub fn now(&self, playing: bool) -> f64 {
        let passed = if playing { self.at.elapsed().as_secs_f64() * self.rate } else { 0.0 };
        (self.place + passed).clamp(0.0, self.length)
    }
}

/// A square, opaque picture of at most [`LARGEST`] pixels.
#[derive(PartialEq)]
pub struct Cover(pub Picture);

impl std::fmt::Debug for Cover {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Cover({})", self.0.width)
    }
}

const LARGEST: usize = 512;

pub enum Ask {
    Play(bool),
    Next,
    Previous,
    /// In seconds.
    Seek(f64),
    /// Something has changed; true if it may be the cover.
    Look(bool),
    /// Players have come or gone.
    Sessions,
    End,
}

/// The way to the thread, which ends when this is dropped.
pub struct Media(Sender<Ask>);

impl Media {
    /// `tell` gets what is playing, first as soon as it is known and then after every change; None if there is nothing. Not on this thread.
    pub fn start(tell: impl Fn(Option<Track>) + Send + 'static) -> Self {
        let (ask, asked) = channel();
        let media = Self(ask.clone());
        std::thread::spawn(move || {
            let begun = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
            listen(&asked, &ask, tell);
            if begun {
                unsafe { CoUninitialize() };
            }
        });
        media
    }

    pub fn ask(&self, ask: Ask) {
        _ = self.0.send(ask);
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        self.ask(Ask::End);
    }
}

/// Between two tracks many players have no title or no cover for a moment. So long what was there before counts.
const GRACE: Duration = Duration::from_millis(1200);
/// Players tell of one change in several steps.
const PAUSE: Duration = Duration::from_millis(50);
/// Should an event get lost, or the service of Windows start anew.
const REGULARLY: Duration = Duration::from_secs(10);

fn listen(asked: &Receiver<Ask>, ask: &Sender<Ask>, tell: impl Fn(Option<Track>)) {
    let gfx = Gfx::new().ok();
    let mut listening = None;
    let mut told: Option<Option<Track>> = None;
    let mut doubtful: Option<Instant> = None;
    loop {
        if listening.is_none() {
            listening = Listening::new(ask).ok();
        }
        let mut now = match listening.as_mut().map(|l| l.look(gfx.as_ref())) {
            Some(Ok(now)) => now,
            Some(Err(_)) => {
                listening = None; // begins anew the next time
                None
            }
            None => None,
        };
        let former = told.as_ref().and_then(|told| told.as_ref());
        let is_doubtful = former.is_some_and(|former| now.as_ref().is_none_or(|now| now.cover.is_none() && former.cover.is_some()));
        doubtful = is_doubtful.then(|| doubtful.unwrap_or_else(Instant::now));
        let patience = doubtful.map(|since| GRACE.saturating_sub(since.elapsed())).filter(|left| !left.is_zero());
        if patience.is_some() {
            match &mut now {
                Some(now) => now.cover = former.and_then(|former| former.cover.clone()),
                None => now = former.cloned(),
            }
        }
        if told.as_ref() != Some(&now) {
            tell(now.clone());
            told = Some(now);
        }

        let mut wait = patience.unwrap_or(REGULARLY);
        loop {
            match asked.recv_timeout(wait) {
                Ok(Ask::End) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Ask::Sessions) => listening = None,
                Ok(ask) => {
                    if let Some(listening) = &mut listening {
                        listening.obey(ask);
                    }
                }
                Err(RecvTimeoutError::Timeout) => break,
            }
            wait = PAUSE;
        }
    }
}

/// The players, with an ear on each.
struct Listening {
    manager: Manager,
    of_manager: Vec<i64>,
    sessions: Vec<(Session, [i64; 3])>,
    /// The one that was shown last.
    chosen: Option<(HSTRING, Session)>,
    /// The cover, and what it belongs to. It takes the longest, so it is not asked for every time.
    cover: Option<([HSTRING; 3], Option<Arc<Cover>>)>,
    is_outdated: bool,
    /// What the player told last of the place, whether it played, and what came of it.
    told: Option<([i64; 4], bool, Timeline)>,
}

impl Listening {
    fn new(ask: &Sender<Ask>) -> Result<Self> {
        let manager = Manager::RequestAsync()?.join()?;
        let mut new = Self { manager, of_manager: vec![], sessions: vec![], chosen: None, cover: None, is_outdated: false, told: None };
        let tell = |what: fn() -> Ask| {
            let ask = ask.clone();
            move || _ = ask.send(what())
        };
        let (sessions, current) = (tell(|| Ask::Sessions), tell(|| Ask::Look(false)));
        new.of_manager.push(new.manager.SessionsChanged(&TypedEventHandler::new(move |_, _| { sessions(); Ok(()) }))?);
        new.of_manager.push(new.manager.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| { current(); Ok(()) }))?);
        for session in new.manager.GetSessions()? {
            let (media, playback, timeline) = (tell(|| Ask::Look(true)), tell(|| Ask::Look(false)), tell(|| Ask::Look(false)));
            // One that is just closing is left out; there will be another event.
            let ears = (|| -> Result<_> {
                Ok([
                    session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| { media(); Ok(()) }))?,
                    session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| { playback(); Ok(()) }))?,
                    session.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| { timeline(); Ok(()) }))?,
                ])
            })();
            if let Ok(ears) = ears {
                new.sessions.push((session, ears));
            }
        }
        Ok(new)
    }

    fn look(&mut self, gfx: Option<&Gfx>) -> Result<Option<Track>> {
        let current = self.manager.GetCurrentSession().and_then(|session| session.SourceAppUserModelId()).unwrap_or_default();
        let all: Vec<_> = self.sessions.iter().filter_map(|(session, _)| Some((session.SourceAppUserModelId().ok()?, is_playing(session), session.clone()))).collect();
        let former = self.chosen.take().map(|chosen| chosen.0);
        let apps: Vec<_> = all.iter().map(|(app, playing, _)| (app, *playing)).collect();
        let Some(number) = choose(&apps, &current, former.as_ref()) else { return Ok(None) };
        let (app, playing, session) = all[number].clone();
        self.chosen = Some((app, session.clone()));

        let Ok(properties) = session.TryGetMediaPropertiesAsync().and_then(|asked| asked.join()) else { return Ok(None) };
        let key = [properties.Title(), properties.Artist(), properties.AlbumTitle()].map(Result::unwrap_or_default);
        if key[0].is_empty() {
            return Ok(None);
        }
        if self.is_outdated || self.cover.as_ref().is_none_or(|(of, cover)| *of != key || cover.is_none()) {
            let new = gfx.and_then(|gfx| cover(&properties, gfx).ok());
            // The same one again stays the same one, so that nobody takes it for a change.
            let former = self.cover.take().and_then(|(_, cover)| cover);
            let cover = match (new, former) {
                (Some(new), Some(former)) if *former == new => Some(former),
                (new, _) => new.map(Arc::new),
            };
            self.cover = Some((key.clone(), cover));
            self.is_outdated = false;
        }
        let artist = if key[1].is_empty() { properties.AlbumArtist().unwrap_or_default() } else { key[1].clone() };
        let controls = session.GetPlaybackInfo().and_then(|info| info.Controls());
        let can = controls.map(|c| {
            let is = |answer: Result<bool>| answer.unwrap_or(false);
            Can {
                play: is(c.IsPlayPauseToggleEnabled()) || is(if playing { c.IsPauseEnabled() } else { c.IsPlayEnabled() }),
                next: is(c.IsNextEnabled()),
                previous: is(c.IsPreviousEnabled()),
                seek: is(c.IsPlaybackPositionEnabled()),
            }
        });
        Ok(Some(Track {
            title: key[0].to_string_lossy(),
            artist: artist.to_string_lossy(),
            cover: self.cover.as_ref().and_then(|(_, cover)| cover.clone()),
            playing,
            timeline: self.timeline(&session, playing).ok().flatten(),
            can: can.unwrap_or_default(),
        }))
    }

    /// Players tell of a pause at once, but of the place where it began only later or never: until then it is worked out from before.
    /// The same way it goes on after the pause.
    fn timeline(&mut self, session: &Session, playing: bool) -> Result<Option<Timeline>> {
        let line = session.GetTimelineProperties()?;
        let told = [line.StartTime()?.duration, line.EndTime()?.duration, line.Position()?.duration, line.LastUpdatedTime()?.universal_time];
        let rate = session.GetPlaybackInfo()?.PlaybackRate().and_then(|rate| rate.Value()).unwrap_or(1.0);
        let new = match self.told {
            Some((former, played, line)) if former == told => if played == playing { line } else { Timeline { place: line.now(played), at: Instant::now(), ..line } },
            _ => timeline(told, rate),
        };
        self.told = Some((told, playing, new));
        Ok((new.length > 0.5).then_some(new))
    }

    /// Without waiting for the player. What has come of it is heard like everything else.
    fn obey(&mut self, ask: Ask) {
        let Some((_, session)) = &self.chosen else { return self.is_outdated |= matches!(ask, Ask::Look(true)) };
        let is = |answer: Result<bool>| answer.unwrap_or(false);
        let controls = session.GetPlaybackInfo().and_then(|info| info.Controls());
        _ = match ask {
            Ask::Play(true) if controls.as_ref().is_ok_and(|c| is(c.IsPlayEnabled())) => session.TryPlayAsync(),
            Ask::Play(false) if controls.as_ref().is_ok_and(|c| is(c.IsPauseEnabled())) => session.TryPauseAsync(),
            Ask::Play(on) if on != is_playing(session) => session.TryTogglePlayPauseAsync(),
            Ask::Next => session.TrySkipNextAsync(),
            Ask::Previous => session.TrySkipPreviousAsync(),
            Ask::Seek(to) => session.TryChangePlaybackPositionAsync((to * SECOND) as i64),
            Ask::Look(cover) => return self.is_outdated |= cover,
            _ => return,
        };
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        if let [sessions, current] = self.of_manager[..] {
            _ = self.manager.RemoveSessionsChanged(sessions);
            _ = self.manager.RemoveCurrentSessionChanged(current);
        }
        for (session, [media, playback, timeline]) in &self.sessions {
            _ = session.RemoveMediaPropertiesChanged(*media);
            _ = session.RemovePlaybackInfoChanged(*playback);
            _ = session.RemoveTimelinePropertiesChanged(*timeline);
        }
    }
}

fn is_playing(session: &Session) -> bool {
    session.GetPlaybackInfo().and_then(|info| info.PlaybackStatus()).is_ok_and(|status| status == Status::Playing)
}

/// Whoever plays goes first, and among them the one Windows calls the current one; if nobody plays, the one that was shown last.
fn choose<T: PartialEq>(apps: &[(&T, bool)], current: &T, former: Option<&T>) -> Option<usize> {
    let find = |app: Option<&T>, playing: bool| apps.iter().position(|(a, plays)| app.is_none_or(|app| **a == *app) && (*plays || !playing));
    let former = |playing| former.and_then(|former| find(Some(former), playing));
    find(Some(current), true).or_else(|| former(true)).or_else(|| find(None, true)).or_else(|| former(false)).or_else(|| find(Some(current), false)).or_else(|| find(None, false))
}

/// Times of Windows count in tenths of a microsecond.
const SECOND: f64 = 1e7;
/// From the year 1601, where Windows begins to count, to 1970.
const TO_1970: f64 = 11_644_473_600.0;

fn timeline(told: [i64; 4], rate: f64) -> Timeline {
    let [start, end, place, when] = told.map(|time| time as f64 / SECOND);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |now| now.as_secs_f64()) + TO_1970;
    let age = now - when;
    // Some players never say when; then it counts from now on.
    let age = if (0.0..86_400.0).contains(&age) { age } else { 0.0 };
    let at = Instant::now().checked_sub(Duration::from_secs_f64(age)).unwrap_or_else(Instant::now);
    Timeline { length: end - start, place: place - start, at, rate }
}

/// Any program may play something and give any picture with it: large ones are refused.
fn cover(properties: &Properties, gfx: &Gfx) -> Result<Cover> {
    const MOST: u64 = 20_000_000;
    let stream = properties.Thumbnail()?.OpenReadAsync()?.join()?;
    let size = stream.Size()?;
    if size == 0 || size > MOST {
        return Err(Error::empty());
    }
    let read = stream.ReadAsync(&Buffer::Create(size as u32)?, size as u32, InputStreamOptions::None)?.join()?;
    let mut file = vec![0; read.Length()? as usize];
    DataReader::FromBuffer(&read)?.ReadBytes(&mut file)?;
    Ok(Cover(square(&gfx.decode(&file)?.premultiplied())))
}

/// The middle of a picture, no larger than needed.
fn square(picture: &Picture) -> Picture {
    let side = picture.width.min(picture.height);
    let (left, top) = ((picture.width - side) / 2, (picture.height - side) / 2);
    let mut middle = Picture::new(side, side);
    for (y, row) in middle.pixels.chunks_exact_mut(side * 4).enumerate() {
        row.copy_from_slice(&picture.pixels[((top + y) * picture.width + left) * 4..][..side * 4]);
        row.chunks_exact_mut(4).for_each(|pixel| pixel[3] = 255);
    }
    if side > LARGEST { middle.shrunk(LARGEST, LARGEST) } else { middle }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whoever_plays_is_shown() {
        let all = |a, b, c| [(&"a", a), (&"b", b), (&"c", c)];
        assert_eq!(choose(&all(true, true, false), &"b", Some(&"a")), Some(1)); // the current one
        assert_eq!(choose(&all(true, true, false), &"c", Some(&"b")), Some(1)); // it does not play: no change
        assert_eq!(choose(&all(true, false, false), &"c", Some(&"b")), Some(0));
        assert_eq!(choose(&all(false, false, false), &"c", Some(&"b")), Some(1)); // paused, and still there
        assert_eq!(choose(&all(false, false, false), &"c", Some(&"x")), Some(2));
        assert_eq!(choose(&all(false, false, false), &"x", None), Some(0));
        assert_eq!(choose(&[], &"x", None), None);
    }

    #[test]
    fn the_place_is_counted_on() {
        let line = Timeline { length: 100.0, place: 40.0, at: Instant::now() - Duration::from_secs(10), rate: 1.0 };
        assert!((line.now(true) - 50.0).abs() < 0.1 && line.now(false) == 40.0);
        assert_eq!(Timeline { place: 95.0, ..line }.now(true), 100.0);
    }

    #[test]
    fn covers_are_cut_square() {
        let mut wide = Picture::new(1200, 600);
        wide.pixels.chunks_exact_mut(4).enumerate().for_each(|(i, p)| p.fill(if (300..900).contains(&(i % 1200)) { 200 } else { 0 }));
        let cover = square(&wide);
        assert!((cover.width, cover.height) == (LARGEST, LARGEST) && cover.pixels.chunks_exact(4).all(|p| p[..3] == [200; 3] && p[3] == 255));
    }

    /// Tells nothing of what the user listens to but how long the words are.
    #[test]
    #[ignore = "listens to what is playing on this computer for 20 seconds"]
    fn it_hears_what_is_playing() {
        let begun = Instant::now();
        let folder = std::env::var("WIND_IOS_COVER").ok();
        let media = Media::start(move |track| {
            let Some(track) = track else { return println!("{:6.2} nothing", begun.elapsed().as_secs_f32()) };
            let place = track.timeline.map(|line| (line.now(track.playing), line.length));
            println!("{:6.2} title {} artist {} cover {:?} playing {} at {place:.2?} {:?}", begun.elapsed().as_secs_f32(), track.title.len(), track.artist.len(), track.cover, track.playing, track.can);
            if let (Some(folder), Some(cover), Ok(gfx)) = (&folder, &track.cover, Gfx::new()) {
                _ = gfx.png(&cover.0).map(|png| std::fs::write(std::path::Path::new(folder).join("cover.png"), png));
            }
        });
        std::thread::sleep(Duration::from_secs(20));
        drop(media);
    }
}
