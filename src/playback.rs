use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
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

use wsola::TimeStretch;

use crate::{
    audio::{AudioFile, Mp3, Result, file_error},
    domain::{SECOND, Tick},
};

pub fn ticks(frames: u64, rate: u32) -> Tick {
    // Ceiling preserves the half-open end and makes frame timestamps round-trip.
    ((u128::from(frames) * u128::from(SECOND)).div_ceil(u128::from(rate)))
        .min(u128::from(Tick::MAX)) as Tick
}

pub const NORMAL_SPEED: u8 = 10;
pub const MIN_SPEED: u8 = NORMAL_SPEED;
pub const MAX_SPEED: u8 = 30;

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
    fn set_speed(&mut self, tenths: u8);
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
    failed: Arc<AtomicBool>,
    // MP3 audio has either one or two channels.
    frame: [f32; 2],
    cursor: usize,
}

impl Iterator for TrackSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let channels = usize::from(self.channels().get());
        if self.cursor == channels {
            if self.failed.load(Ordering::Relaxed)
                || self.consumed.frames.load(Ordering::Acquire)
                    == self.track.file.frames - self.track.frame
            {
                return None;
            }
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
                            .unwrap_or_else(|error| error.into_inner()) = Some(error.to_string());
                        // Prevent the queued track from playing after a decoder failure.
                        self.failed.store(true, Ordering::Relaxed);
                        return None;
                    }
                }
            }
            self.consumed.frames.fetch_add(1, Ordering::Release);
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
    failed: Arc<AtomicBool>,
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
            failed: self.failed.clone(),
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

/// Changes the tempo of the device-format queue while keeping its sample rate.
struct TempoSamples<I> {
    input: I,
    speed: Arc<AtomicU8>,
    stretch: TimeStretch,
    input_chunk: Vec<f32>,
    output_chunk: Vec<f32>,
    chunk_samples: usize,
    cursor: usize,
    active: bool,
    finished: bool,
}

impl<I: Iterator<Item = f32>> TempoSamples<I> {
    fn new(input: I, speed: Arc<AtomicU8>, stretch: TimeStretch) -> Self {
        let channels = usize::from(stretch.channels().get());
        let chunk_samples = (stretch.sample_rate().get() as usize / 100).max(1) * channels;
        Self {
            input,
            speed,
            stretch,
            input_chunk: Vec::with_capacity(chunk_samples),
            output_chunk: Vec::with_capacity(chunk_samples),
            chunk_samples,
            cursor: 0,
            active: false,
            finished: false,
        }
    }

    fn refill(&mut self) {
        self.output_chunk.clear();
        self.cursor = 0;
        while self.output_chunk.is_empty() && !self.finished {
            let speed = self.speed.load(Ordering::Relaxed);
            self.stretch
                .set_tempo(f32::from(speed) / f32::from(NORMAL_SPEED));
            self.output_chunk
                .extend(self.stretch.pull(self.chunk_samples));
            if !self.output_chunk.is_empty() {
                break;
            }
            self.input_chunk.clear();
            self.input_chunk
                .extend(self.input.by_ref().take(self.chunk_samples));
            if self.input_chunk.is_empty() {
                self.output_chunk.extend(self.stretch.flush());
                self.finished = true;
            } else {
                self.stretch.push(&self.input_chunk);
            }
        }
    }

    fn next_sample(&mut self, frame_start: bool) -> Option<f32> {
        // Use the original PCM until a speed change is needed. After that,
        // keep the stretcher running even at 1× so no buffered audio is lost.
        if !self.active {
            self.active = frame_start && self.speed.load(Ordering::Relaxed) != NORMAL_SPEED;
            if !self.active {
                return self.input.next();
            }
        }
        if self.cursor == self.output_chunk.len() {
            self.refill();
        }
        let sample = *self.output_chunk.get(self.cursor)?;
        self.cursor += 1;
        Some(sample)
    }
}

struct TempoSource<I> {
    samples: TempoSamples<I>,
    gate: Arc<Mutex<Gate>>,
    channel: u16,
    silent: bool,
}

impl<I: Iterator<Item = f32>> Iterator for TempoSource<I> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let sample = if self.channel == 0 {
            let gate = self.gate.lock().unwrap_or_else(|error| error.into_inner());
            self.silent = *gate == Gate::Paused;
            match *gate {
                Gate::Retired => return None,
                Gate::Paused => 0.0,
                Gate::Playing => self.samples.next_sample(true)?,
            }
        } else if self.silent {
            0.0
        } else {
            self.samples.next_sample(false)?
        };
        self.channel += 1;
        if self.channel == self.channels().get() {
            self.channel = 0;
        }
        Some(sample)
    }
}

impl<I: Iterator<Item = f32>> Source for TempoSource<I> {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.samples.stretch.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.samples.stretch.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

pub struct Engine {
    files: Vec<AudioFile>,
    mixer: Mixer,
    channels: ChannelCount,
    rate: SampleRate,
    deck: Option<Deck>,
    stretch: TimeStretch,
    speed: Arc<AtomicU8>,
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
            stretch: TimeStretch::new(
                device.config().sample_rate(),
                device.config().channel_count(),
            )?,
            deck: None,
            speed: Arc::new(AtomicU8::new(NORMAL_SPEED)),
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
            stretch: TimeStretch::new(rate, channels).unwrap(),
            deck: None,
            speed: Arc::new(AtomicU8::new(NORMAL_SPEED)),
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
            failed: Arc::new(AtomicBool::new(false)),
            channels: self.channels,
            rate: self.rate,
        };
        let progress = (deck.enqueue(current), deck.enqueue(next));
        self.mixer.add(TempoSource {
            samples: TempoSamples::new(output, self.speed.clone(), self.stretch.clone()),
            gate: deck.gate.clone(),
            channel: 0,
            silent: false,
        });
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

    fn set_speed(&mut self, tenths: u8) {
        self.speed
            .store(tenths.clamp(MIN_SPEED, MAX_SPEED), Ordering::Relaxed);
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
    fn tempo_changes_duration_without_changing_frequency() {
        let rate = nz!(24_000);
        let channels = nz!(2);
        let frequency = 220.0;
        for tenths in [MIN_SPEED, 11, 20, MAX_SPEED] {
            let input = (0..rate.get()).flat_map(|frame| {
                let sine =
                    (std::f32::consts::TAU * frequency * frame as f32 / rate.get() as f32).sin();
                [sine, -sine]
            });
            let samples = TempoSamples::new(
                input,
                Arc::new(AtomicU8::new(tenths)),
                TimeStretch::new(rate, channels).unwrap(),
            );
            let output: Vec<_> = TempoSource {
                samples,
                gate: Arc::new(Mutex::new(Gate::Playing)),
                channel: 0,
                silent: false,
            }
            .collect();
            let duration = output.len() as f32 / (2 * rate.get()) as f32;
            assert!(
                (duration - 10.0 / f32::from(tenths)).abs() < 0.06,
                "{tenths}: {duration}"
            );
            assert!(
                output
                    .chunks_exact(2)
                    .all(|frame| (frame[0] + frame[1]).abs() < 1e-6)
            );
            let mono: Vec<_> = output
                .iter()
                .skip(2400)
                .step_by(2)
                .take(9600)
                .copied()
                .collect();
            let crossings: Vec<_> = mono
                .windows(2)
                .enumerate()
                .filter_map(|(index, pair)| (pair[0] <= 0.0 && pair[1] > 0.0).then_some(index))
                .collect();
            let span = crossings.last().unwrap() - crossings[0];
            let measured = (crossings.len() - 1) as f32 * rate.get() as f32 / span as f32;
            assert!(
                (measured - frequency).abs() < 2.0,
                "{tenths}: {measured} Hz"
            );
        }
    }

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
        for (speed, expected_ms) in [(MAX_SPEED, 900), (11, 330)] {
            engine.set_speed(speed);
            // Give the stretcher time to consume output from the previous tempo.
            output.by_ref().take(9600).for_each(drop);
            let before = sought.position();
            output.by_ref().take(28_800).for_each(drop);
            let advanced_ms = (sought.position() - before) / (SECOND / 1000);
            assert!(
                advanced_ms.abs_diff(expected_ms) <= 15,
                "{speed}: {advanced_ms} ms"
            );

            engine.set_playing(false);
            let paused = sought.position();
            assert!(output.by_ref().take(9600).all(|sample| sample == 0.0));
            assert_eq!(sought.position(), paused);
            engine.set_playing(true);
        }
        sought.check().unwrap();
    }
}
