use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    time::Duration,
};

use rodio::{
    ChannelCount, DeviceSinkBuilder, MixerDeviceSink, SampleRate, Source,
    mixer::Mixer,
    queue::{self, SourcesQueueInput},
    source::UniformSourceIterator,
};

use crate::{
    audio::{AudioFile, Mp3, Result, file_error},
    domain::{SECOND, Tick},
};

pub fn ticks(frames: u64, rate: u32) -> Tick {
    // Ceiling preserves the half-open end and makes frame timestamps round-trip.
    ((u128::from(frames) * u128::from(SECOND)).div_ceil(u128::from(rate)))
        .min(u128::from(Tick::MAX)) as Tick
}

pub trait Backend {
    type Prepared;
    type Progress: Progress;

    fn duration(&self, index: usize) -> Tick;
    fn prepare(&self, index: usize, offset: Tick) -> Result<Self::Prepared>;
    fn replace(
        &mut self,
        current: Self::Prepared,
        next: Self::Prepared,
        playing: bool,
    ) -> (Self::Progress, Self::Progress);
    fn append(&mut self, next: Self::Prepared) -> Self::Progress;
    fn set_playing(&mut self, playing: bool);
    fn check(&self) -> Result<()>;
}

pub trait Progress {
    fn position(&self) -> Tick;
    fn check(&self) -> Result<()>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    Playing,
    Paused,
    Retired,
}

pub struct Prepared {
    file: AudioFile,
    decoder: Mp3,
    frame: u64,
    offset: Tick,
}

#[derive(Default)]
struct Consumed {
    frames: AtomicU64,
    error: Mutex<Option<String>>,
}

pub struct TrackProgress {
    consumed: Arc<Consumed>,
    rate: u32,
    start: u64,
    offset: Tick,
}

impl Progress for TrackProgress {
    fn position(&self) -> Tick {
        let frames = self.consumed.frames.load(Ordering::Acquire);
        ticks(self.start + frames, self.rate).max(self.offset)
    }

    fn check(&self) -> Result<()> {
        match &*self
            .consumed
            .error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            Some(error) => Err(io::Error::other(error.clone()).into()),
            None => Ok(()),
        }
    }
}

struct TrackSource {
    track: Prepared,
    consumed: Arc<Consumed>,
    gate: Arc<Mutex<Gate>>,
    // MP3 audio has either one or two channels. Pause at PCM frame boundaries.
    frame: [f32; 2],
    cursor: usize,
}

impl Iterator for TrackSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let channels = usize::from(self.channels().get());
        if self.cursor == channels {
            let mut gate = self.gate.lock().unwrap_or_else(|error| error.into_inner());
            if *gate == Gate::Retired
                || self.consumed.frames.load(Ordering::Acquire)
                    == self.track.file.frames - self.track.frame
            {
                return None;
            }
            if *gate == Gate::Paused {
                self.frame = [0.0; 2];
            } else {
                for sample in &mut self.frame[..channels] {
                    match self.track.decoder.next_sample() {
                        Ok(Some(value)) => *sample = value,
                        result => {
                            let reason = match result {
                                Err(error) => error.to_string(),
                                _ => "unexpected end of audio".into(),
                            };
                            let error = file_error(&self.track.file.path, reason);
                            *self
                                .consumed
                                .error
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) =
                                Some(error.to_string());
                            // Prevent an already queued source from starting after a failure.
                            *gate = Gate::Retired;
                            return None;
                        }
                    }
                }
                self.consumed.frames.fetch_add(1, Ordering::Release);
            }
            self.cursor = 0;
        }
        let value = self.frame[self.cursor];
        self.cursor += 1;
        Some(value)
    }
}

impl Source for TrackSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.track.decoder.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.track.decoder.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        Some(Duration::from_nanos(ticks(
            self.track.file.frames - self.track.frame,
            self.track.file.rate,
        )))
    }
}

// Rodio's resampler pulls input during initialization. Defer that work
// until the queue reaches this track so preloading cannot advance its clock.
struct QueuedTrack {
    raw: Option<TrackSource>,
    converted: Option<UniformSourceIterator<TrackSource>>,
    channels: ChannelCount,
    rate: SampleRate,
}

impl Iterator for QueuedTrack {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if let Some(source) = self.raw.take() {
            self.converted = Some(UniformSourceIterator::new(source, self.channels, self.rate));
        }
        self.converted.as_mut()?.next()
    }
}

impl Source for QueuedTrack {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

struct Deck {
    queue: Arc<SourcesQueueInput>,
    gate: Arc<Mutex<Gate>>,
    channels: ChannelCount,
    rate: SampleRate,
}

impl Deck {
    fn enqueue(&self, track: Prepared) -> TrackProgress {
        let consumed = Arc::new(Consumed::default());
        let progress = TrackProgress {
            consumed: consumed.clone(),
            rate: track.file.rate,
            start: track.frame,
            offset: track.offset,
        };
        let cursor = usize::from(track.decoder.channels.get());
        let source = TrackSource {
            track,
            consumed,
            gate: self.gate.clone(),
            frame: [0.0; 2],
            cursor,
        };
        self.queue.append(QueuedTrack {
            raw: Some(source),
            converted: None,
            channels: self.channels,
            rate: self.rate,
        });
        progress
    }
}

impl Drop for Deck {
    fn drop(&mut self) {
        *self.gate.lock().unwrap_or_else(|error| error.into_inner()) = Gate::Retired;
        self.queue.set_keep_alive_if_empty(false);
        self.queue.clear();
    }
}

pub struct Engine {
    files: Vec<AudioFile>,
    mixer: Mixer,
    channels: ChannelCount,
    rate: SampleRate,
    deck: Option<Deck>,
    errors: Receiver<String>,
    _device: Option<MixerDeviceSink>,
}

impl Engine {
    pub fn open(files: Vec<AudioFile>) -> Result<Self> {
        let (send, receive) = mpsc::channel();
        let mut device = DeviceSinkBuilder::from_default_device()?
            .with_error_callback(move |error| {
                let _ = send.send(error.to_string());
            })
            .open_sink_or_fallback()?;
        device.log_on_drop(false);
        Ok(Self {
            files,
            mixer: device.mixer().clone(),
            channels: device.config().channel_count(),
            rate: device.config().sample_rate(),
            deck: None,
            errors: receive,
            _device: Some(device),
        })
    }

    #[cfg(test)]
    fn with_mixer(
        files: Vec<AudioFile>,
        mixer: Mixer,
        channels: ChannelCount,
        rate: SampleRate,
    ) -> Self {
        Self {
            files,
            mixer,
            channels,
            rate,
            deck: None,
            errors: mpsc::channel().1,
            _device: None,
        }
    }
}

impl Backend for Engine {
    type Prepared = Prepared;
    type Progress = TrackProgress;

    fn duration(&self, index: usize) -> Tick {
        let file = &self.files[index];
        ticks(file.frames, file.rate)
    }

    fn prepare(&self, index: usize, offset: Tick) -> Result<Prepared> {
        let file = &self.files[index];
        let frame = (u128::from(offset) * u128::from(file.rate) / u128::from(SECOND)) as u64;
        let decoder = Mp3::from_frame(file, frame)?;
        Ok(Prepared {
            file: file.clone(),
            decoder,
            frame,
            offset,
        })
    }

    fn replace(
        &mut self,
        current: Prepared,
        next: Prepared,
        playing: bool,
    ) -> (TrackProgress, TrackProgress) {
        self.deck = None;
        let (queue, output) = queue::queue(true);
        let gate = if playing { Gate::Playing } else { Gate::Paused };
        let deck = Deck {
            queue,
            gate: Arc::new(Mutex::new(gate)),
            channels: self.channels,
            rate: self.rate,
        };
        let progress = (deck.enqueue(current), deck.enqueue(next));
        self.mixer.add(output);
        self.deck = Some(deck);
        progress
    }

    fn append(&mut self, next: Prepared) -> TrackProgress {
        self.deck
            .as_ref()
            .expect("replace creates the playback queue")
            .enqueue(next)
    }

    fn set_playing(&mut self, playing: bool) {
        if let Some(deck) = &self.deck {
            let mut gate = deck.gate.lock().unwrap_or_else(|error| error.into_inner());
            if *gate != Gate::Retired {
                *gate = if playing { Gate::Playing } else { Gate::Paused };
            }
        }
    }

    fn check(&self) -> Result<()> {
        if let Ok(error) = self.errors.try_recv() {
            return Err(io::Error::other(error).into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{env, path::Path};

    use rodio::{math::nz, mixer::mixer};

    use super::*;
    use crate::audio::discover;

    #[test]
    #[ignore = "requires generated MP3 fixtures; see README"]
    fn real_mixer_pause_seek_completion_and_transition() {
        let directory = env::var_os("SOUNDRIFT_TEST_MP3_DIR").expect("fixture directory");
        let (files, _) = discover(Path::new(&directory)).unwrap();
        let files: Vec<_> = ["cbr", "vbr"]
            .into_iter()
            .map(|name| {
                files
                    .iter()
                    .find(|file| file.path.file_stem().unwrap() == name)
                    .unwrap()
                    .clone()
            })
            .collect();

        let (input, mut output) = mixer(nz!(2), nz!(48_000));
        let mut engine = Engine::with_mixer(files, input, nz!(2), nz!(48_000));
        let duration = engine.duration(0);
        let offset = duration - SECOND / 4;
        let current = engine.prepare(0, offset).unwrap();
        let next = engine.prepare(1, 0).unwrap();
        let (current, next) = engine.replace(current, next, false);
        assert!(output.by_ref().take(9600).all(|sample| sample == 0.0));
        assert_eq!(current.position(), offset);
        engine.set_playing(true);
        assert!(
            output
                .by_ref()
                .take(9600)
                .filter(|sample| sample.abs() > 0.001)
                .count()
                > 2000
        );
        let advanced = current.position();
        assert_eq!(next.position(), 0);
        assert!((offset + 95 * SECOND / 1000..offset + 105 * SECOND / 1000).contains(&advanced));
        engine.set_playing(false);
        output.by_ref().take(9600).for_each(drop);
        assert_eq!(current.position(), advanced);
        engine.set_playing(true);
        assert_eq!(output.by_ref().take(28_800).count(), 28_800);
        assert_eq!(current.position(), duration);
        assert!((140 * SECOND / 1000..160 * SECOND / 1000).contains(&next.position()));
        current.check().unwrap();
        next.check().unwrap();

        let seek = engine.prepare(1, 3 * SECOND).unwrap();
        let wrap = engine.prepare(0, 0).unwrap();
        let (sought, _) = engine.replace(seek, wrap, false);
        let old = next.position();
        output.by_ref().take(9600).for_each(drop);
        assert_eq!(sought.position(), 3 * SECOND);
        assert_eq!(next.position(), old);
        engine.set_playing(true);
        output.by_ref().take(9600).for_each(drop);
        assert!(sought.position() > 3 * SECOND);
        sought.check().unwrap();
    }
}
