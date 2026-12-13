use std::{io, time::Instant};

use rand::Rng;

use crate::{
    audio::Result,
    domain::{History, SECOND, Tick, Timeline},
    playback::{Backend, MAX_SPEED, MIN_SPEED, NORMAL_SPEED, Progress},
};

const SEEK_STEP: i64 = 10 * SECOND as i64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Command {
    RandomJump,
    TogglePause,
    Play,
    Pause,
    SeekForward,
    SeekBackward,
    Faster,
    Slower,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackState {
    Playing,
    Paused,
}

struct Track<P> {
    index: usize,
    progress: P,
    recorded: Tick,
}

#[derive(Clone)]
pub struct View {
    pub index: usize,
    pub local: Tick,
    pub position: Tick,
    pub track_duration: Tick,
    pub total: Tick,
    pub history: History,
    pub playback: Tick,
    pub session: Tick,
    pub jumps: u64,
    pub state: PlaybackState,
    pub speed: u8,
    pub notice: Option<String>,
}

pub struct Controller<B: Backend, R> {
    backend: B,
    rng: R,
    timeline: Timeline,
    history: History,
    current: Track<B::Progress>,
    next: Track<B::Progress>,
    state: PlaybackState,
    speed: u8,
    started: Instant,
    playback: Tick,
    jumps: u64,
    notice: Option<String>,
}

impl<B: Backend, R: Rng> Controller<B, R> {
    pub fn start(mut backend: B, count: usize, mut rng: R, started: Instant) -> Result<Self> {
        let timeline = Timeline::new((0..count).map(|index| backend.duration(index)))
            .ok_or("invalid or empty audio timeline")?;
        let history = History::new(timeline.total());
        let global = rng.gen_range(0..timeline.total());
        let (index, local) = timeline.resolve(global).ok_or("invalid initial position")?;
        let next_index = timeline.next(index);
        let prepared = backend.prepare(index, local)?;
        let prepared_next = backend.prepare(next_index, 0)?;
        let (current, next) = backend.replace(prepared, prepared_next, true);

        Ok(Self {
            backend,
            rng,
            timeline,
            history,
            current: Track {
                index,
                progress: current,
                recorded: local,
            },
            next: Track {
                index: next_index,
                progress: next,
                recorded: 0,
            },
            state: PlaybackState::Playing,
            speed: NORMAL_SPEED,
            started,
            playback: 0,
            jumps: 0,
            notice: None,
        })
    }

    fn record(&mut self) -> bool {
        // Commit successive portions of the active segment as the device pulls
        // samples. Interval merging keeps the segment contiguous across updates.
        let entry = self.timeline.entry(self.current.index);
        let duration = entry.end - entry.start;
        let end = self
            .current
            .progress
            .position()
            .clamp(self.current.recorded, duration);
        self.history
            .add(entry.start + self.current.recorded, entry.start + end);
        self.playback = self.playback.saturating_add(end - self.current.recorded);
        self.current.recorded = end;
        end == duration
    }

    pub fn refresh(&mut self) -> Result<()> {
        self.backend.check()?;
        while self.record() {
            self.current.progress.check()?;
            // Record the incoming track even if opening its successor fails.
            let index = self.timeline.next(self.next.index);
            let prepared = self.backend.prepare(index, 0);
            match prepared {
                Ok(track) => {
                    let next = Track {
                        index,
                        progress: self.backend.append(track),
                        recorded: 0,
                    };
                    self.current = std::mem::replace(&mut self.next, next);
                }
                Err(error) => {
                    self.backend.set_playing(false);
                    let entry = self.timeline.entry(self.next.index);
                    let end = self.next.progress.position().min(entry.end - entry.start);
                    self.history.add(entry.start, entry.start + end);
                    self.playback = self.playback.saturating_add(end);
                    return Err(error);
                }
            }
        }
        self.current.progress.check()
    }

    fn position(&self) -> Tick {
        self.timeline.entry(self.current.index).start + self.current.recorded
    }

    pub fn view(&self) -> View {
        let entry = self.timeline.entry(self.current.index);
        View {
            index: self.current.index,
            local: self.current.recorded,
            position: self.position(),
            track_duration: entry.end - entry.start,
            total: self.timeline.total(),
            history: self.history.clone(),
            playback: self.playback,
            session: self.started.elapsed().as_nanos().min(u128::from(Tick::MAX)) as Tick,
            jumps: self.jumps,
            state: self.state,
            speed: self.speed,
            notice: self.notice.clone(),
        }
    }

    pub fn handle(&mut self, command: Command) -> Result<()> {
        self.notice = None;
        if matches!(command, Command::Faster | Command::Slower) {
            self.speed = match command {
                Command::Faster => (self.speed + 1).min(MAX_SPEED),
                _ => (self.speed - 1).max(MIN_SPEED),
            };
            self.backend.set_speed(self.speed);
            return Ok(());
        }
        self.backend.set_playing(false);
        self.refresh()?;
        if matches!(
            command,
            Command::Play | Command::Pause | Command::TogglePause
        ) {
            self.state = match (command, self.state) {
                (Command::Play, _) | (Command::TogglePause, PlaybackState::Paused) => {
                    PlaybackState::Playing
                }
                _ => PlaybackState::Paused,
            };
        } else {
            let random = command == Command::RandomJump;
            let mut reset = false;
            let global = match command {
                Command::SeekForward => self.timeline.shift(self.position(), SEEK_STEP),
                Command::SeekBackward => self.timeline.shift(self.position(), -SEEK_STEP),
                _ => match self.history.random(&mut self.rng) {
                    Some(position) => position,
                    None => {
                        reset = true;
                        self.rng.gen_range(0..self.timeline.total())
                    }
                },
            };
            match self.move_to(global) {
                Ok(()) => {
                    if reset {
                        self.history.clear();
                    }
                    if random {
                        self.jumps += 1;
                    }
                }
                Err(error) => self.notice = Some(format!("Seek failed: {error}")),
            }
        }
        self.backend
            .set_playing(self.state == PlaybackState::Playing);
        Ok(())
    }

    fn move_to(&mut self, global: Tick) -> Result<()> {
        let (index, local) = self
            .timeline
            .resolve(global)
            .ok_or_else(|| io::Error::other("invalid seek position"))?;
        let next_index = self.timeline.next(index);
        let prepared = self.backend.prepare(index, local)?;
        let prepared_next = self.backend.prepare(next_index, 0)?;
        let (current, next) = self.backend.replace(prepared, prepared_next, false);
        self.current = Track {
            index,
            progress: current,
            recorded: local,
        };
        self.next = Track {
            index: next_index,
            progress: next,
            recorded: 0,
        };
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        self.backend.set_playing(false);
        self.refresh()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    use rand::{SeedableRng, rngs::StdRng};

    use super::*;

    #[derive(Clone, Default)]
    struct FakeProgress(Rc<Cell<Tick>>);

    impl Progress for FakeProgress {
        fn position(&self) -> Tick {
            self.0.get()
        }
        fn check(&self) -> Result<()> {
            Ok(())
        }
    }

    struct Fake {
        lengths: Vec<Tick>,
        playing: bool,
        speed: u8,
        queued: RefCell<Vec<FakeProgress>>,
        fail: Cell<bool>,
    }

    impl Backend for Fake {
        type Prepared = Tick;
        type Progress = FakeProgress;

        fn duration(&self, index: usize) -> Tick {
            self.lengths[index]
        }

        fn prepare(&self, _: usize, offset: Tick) -> Result<Tick> {
            if self.fail.get() {
                Err("test seek failure".into())
            } else {
                Ok(offset)
            }
        }

        fn replace(
            &mut self,
            current: Tick,
            next: Tick,
            playing: bool,
        ) -> (FakeProgress, FakeProgress) {
            self.queued.get_mut().clear();
            self.playing = playing;
            (self.append(current), self.append(next))
        }

        fn append(&mut self, offset: Tick) -> FakeProgress {
            let progress = FakeProgress(Rc::new(Cell::new(offset)));
            self.queued.get_mut().push(progress.clone());
            progress
        }

        fn set_playing(&mut self, playing: bool) {
            self.playing = playing;
        }
        fn set_speed(&mut self, tenths: u8) {
            self.speed = tenths;
        }
        fn check(&self) -> Result<()> {
            Ok(())
        }
    }

    fn controller(lengths: Vec<Tick>) -> Controller<Fake, StdRng> {
        let count = lengths.len();
        let fake = Fake {
            lengths,
            playing: false,
            speed: NORMAL_SPEED,
            queued: RefCell::default(),
            fail: Cell::new(false),
        };
        Controller::start(fake, count, StdRng::seed_from_u64(2), Instant::now()).unwrap()
    }

    fn advance(app: &Controller<Fake, StdRng>, local: Tick) {
        app.current.progress.0.set(local);
    }

    #[test]
    fn separate_media_play_and_pause_commands_are_idempotent() {
        let mut app = controller(vec![100 * SECOND]);
        for _ in 0..2 {
            app.handle(Command::Pause).unwrap();
            assert_eq!(app.view().state, PlaybackState::Paused);
            assert!(!app.backend.playing);
        }
        let position = app.position();
        app.handle(Command::SeekBackward).unwrap();
        assert_eq!(app.position(), app.timeline.shift(position, -SEEK_STEP));
        assert!(!app.backend.playing);
        for _ in 0..2 {
            app.handle(Command::Play).unwrap();
            assert_eq!(app.view().state, PlaybackState::Playing);
            assert!(app.backend.playing);
        }
    }

    #[test]
    fn speed_steps_are_bounded_and_preserve_position_and_pause() {
        let mut app = controller(vec![100 * SECOND]);
        assert_eq!(app.view().speed, NORMAL_SPEED);
        app.handle(Command::Faster).unwrap();
        assert_eq!(app.backend.speed, 11);
        assert!(app.backend.playing);

        app.handle(Command::TogglePause).unwrap();
        let position = app.position();
        app.handle(Command::Slower).unwrap();
        assert_eq!(app.view().speed, NORMAL_SPEED);
        for _ in 0..30 {
            app.handle(Command::Slower).unwrap();
        }
        assert_eq!(app.backend.speed, MIN_SPEED);
        assert_eq!(app.position(), position);
        assert!(!app.backend.playing);

        for _ in 0..30 {
            app.handle(Command::Faster).unwrap();
        }
        assert_eq!(app.backend.speed, MAX_SPEED);
        app.handle(Command::SeekForward).unwrap();
        assert_eq!(app.view().speed, MAX_SPEED);
        assert_eq!(app.backend.speed, MAX_SPEED);
        assert!(!app.backend.playing);
    }

    #[test]
    fn pause_seek_and_overlap_measure_only_consumed_audio() {
        let mut app = controller(vec![100 * SECOND]);
        assert!(app.backend.playing);
        assert!(app.history.intervals().is_empty());
        assert_eq!(app.jumps, 0);

        app.move_to(20 * SECOND).unwrap();
        advance(&app, 40 * SECOND);
        app.handle(Command::TogglePause).unwrap();
        assert_eq!(app.state, PlaybackState::Paused);
        assert!(!app.backend.playing);
        assert_eq!(app.playback, 20 * SECOND);

        app.handle(Command::SeekForward).unwrap();
        assert_eq!(app.position(), 50 * SECOND);
        assert!(!app.backend.playing);
        app.refresh().unwrap();
        assert_eq!(app.playback, 20 * SECOND);
        app.handle(Command::TogglePause).unwrap();
        assert!(app.backend.playing);
        advance(&app, 55 * SECOND);
        app.handle(Command::SeekBackward).unwrap();
        assert_eq!(app.position(), 45 * SECOND);
        assert!(app.backend.playing);
        advance(&app, 60 * SECOND);
        app.refresh().unwrap();
        assert_eq!(
            app.history.intervals(),
            &[20 * SECOND..40 * SECOND, 45 * SECOND..60 * SECOND]
        );
        assert_eq!(app.history.unique(), 35 * SECOND);
        assert_eq!(app.playback, 40 * SECOND);
    }

    #[test]
    fn sequential_wrap_keeps_history_and_counts_repeated_playback() {
        let mut app = controller(vec![20, 10]);
        app.move_to(28).unwrap();
        advance(&app, 10);
        app.next.progress.0.set(3);
        app.refresh().unwrap();
        assert_eq!(app.position(), 3);
        assert_eq!(app.history.intervals(), &[0..3, 28..30]);
        assert_eq!(app.playback, 5);
        advance(&app, 20);
        app.next.progress.0.set(10);
        app.refresh().unwrap();
        assert_eq!(app.position(), 0);
        assert_eq!(app.history.unique(), 30);
        assert_eq!(app.playback, 32);
        app.handle(Command::RandomJump).unwrap();
        assert_eq!(app.history.unique(), 0);
        assert_eq!(app.playback, 32);
        assert_eq!(app.jumps, 1);
    }

    #[test]
    fn random_jump_excludes_current_segment_and_preserves_paused_state() {
        let mut app = controller(vec![100]);
        app.move_to(0).unwrap();
        advance(&app, 99);
        app.handle(Command::RandomJump).unwrap();
        assert_eq!(app.position(), 99);
        assert_eq!(app.history.unique(), 99);
        assert!(app.backend.playing);
        app.handle(Command::TogglePause).unwrap();
        let previous = app.current.progress.clone();
        app.handle(Command::RandomJump).unwrap();
        previous.0.set(100);
        app.refresh().unwrap();
        assert_eq!(app.position(), 99);
        assert_eq!(app.jumps, 2);
        assert_eq!(app.playback, 99);
        assert!(!app.backend.playing);
    }

    #[test]
    fn failed_jump_preserves_coverage_and_original_position() {
        let mut app = controller(vec![100]);
        app.move_to(0).unwrap();
        advance(&app, 99);
        app.backend.fail.set(true);
        app.handle(Command::RandomJump).unwrap();
        assert_eq!(app.position(), 99);
        assert_eq!(app.history.unique(), 99);
        assert_eq!(app.jumps, 0);
        assert!(app.notice.is_some());
        assert!(app.backend.playing);
        advance(&app, 100);
        app.backend.fail.set(false);
        app.refresh().unwrap();
        app.backend.fail.set(true);
        app.handle(Command::RandomJump).unwrap();
        assert_eq!(app.history.unique(), 100);
        assert_eq!(app.jumps, 0);
    }
}
