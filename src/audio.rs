use std::{
    error::Error,
    fs::{self, File},
    io::{self, Read, Seek},
    path::{Path, PathBuf},
};

use symphonia::{
    core::{
        audio::SampleBuffer,
        codecs::{CODEC_TYPE_MP3, Decoder, DecoderOptions},
        errors::Error as DecodeError,
        formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
        io::{MediaSourceStream, MediaSourceStreamOptions},
        meta::MetadataOptions,
        probe::Hint,
    },
    default::{get_codecs, get_probe},
};

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub fn file_error(path: &Path, error: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{}: {error}", path.display()))
}

#[derive(Clone, Debug)]
pub struct AudioFile {
    pub path: PathBuf,
    pub rate: u32,
    pub frames: u64,
    delay: u64,
}

pub fn discover(directory: &Path) -> Result<(Vec<AudioFile>, Vec<String>)> {
    let entries = fs::read_dir(directory).map_err(|error| file_error(directory, error))?;
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => {
                warnings.push(file_error(directory, error).to_string());
                continue;
            }
        };
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
        {
            continue;
        }
        let result = path.metadata().map_err(Into::into).and_then(|metadata| {
            if metadata.is_file() {
                inspect(&path).map(Some)
            } else {
                Ok(None)
            }
        });
        match result {
            Ok(Some(file)) => files.push(file),
            Ok(None) => {}
            Err(error) => warnings.push(file_error(&path, error).to_string()),
        }
    }
    Ok((files, warnings))
}

fn open(path: &Path) -> Result<Box<dyn FormatReader>> {
    let mut hint = Hint::new();
    hint.with_extension("mp3");
    let mut file = File::open(path)?;
    let mut header = [0; 8];
    match file.read_exact(&mut header) {
        Ok(()) if &header[4..] == b"ftyp" => {
            return Err(
                "MP4/M4A container with an .mp3 extension; convert the audio to MP3".into(),
            );
        }
        Ok(()) => file.rewind()?,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            return Err("file is too short to contain MP3 audio".into());
        }
        Err(error) => return Err(error.into()),
    }
    let stream = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    // Trim against the measured length below. The demuxer's fallback estimate
    // can be wrong for VBR files without a Xing header.
    let format = get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )?
        .format;
    Ok(format)
}

fn inspect(path: &Path) -> Result<AudioFile> {
    let mut format = open(path)?;
    let params = &format
        .default_track()
        .ok_or("missing audio track")?
        .codec_params;
    if params.codec != CODEC_TYPE_MP3 {
        return Err("expected MPEG Layer III audio".into());
    }
    let rate = params
        .sample_rate
        .filter(|&rate| rate > 0)
        .ok_or("missing sample rate")?;
    let mut decoder = get_codecs().make(params, &DecoderOptions::default())?;
    let delay = u64::from(params.delay.unwrap_or(0));
    let padding = u64::from(params.padding.unwrap_or(0));
    let first = format.next_packet()?;
    if decoder.decode(&first)?.frames() == 0 {
        return Err("first packet has no audio samples".into());
    }
    let mut end = first.dur();
    loop {
        match format.next_packet() {
            Ok(packet) => {
                end = packet
                    .ts()
                    .checked_add(packet.dur())
                    .ok_or("MP3 too long")?
            }
            Err(DecodeError::IoError(error)) if error.kind() == io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let frames = end.saturating_sub(delay + padding);
    if frames == 0 {
        return Err("empty MP3".into());
    }
    Ok(AudioFile {
        path: path.into(),
        rate,
        frames,
        delay,
    })
}

pub struct Mp3 {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    buffer: SampleBuffer<f32>,
    cursor: usize,
    limit: usize,
    target: u64,
    end: u64,
    pub channels: rodio::ChannelCount,
    pub rate: rodio::SampleRate,
}

impl Mp3 {
    pub fn from_frame(file: &AudioFile, frame: u64) -> Result<Self> {
        Self::open_at(file, frame).map_err(|error| file_error(&file.path, error).into())
    }

    fn open_at(file: &AudioFile, frame: u64) -> Result<Self> {
        if frame >= file.frames {
            return Err("seek destination is outside the file".into());
        }
        let mut format = open(&file.path)?;
        let track = format.default_track().ok_or("missing audio track")?;
        let params = &track.codec_params;
        let rate = rodio::SampleRate::new(file.rate).ok_or("invalid sample rate")?;
        if params.sample_rate != Some(file.rate) {
            return Err("sample rate changed since indexing".into());
        }
        let channel_mask = params.channels.ok_or("missing channels")?;
        let channels =
            rodio::ChannelCount::new(channel_mask.count() as u16).ok_or("invalid channel count")?;
        let decoder = get_codecs().make(params, &DecoderOptions::default())?;
        let target = frame + file.delay;
        // Allow several packets to prime the synthesis filter and bit reservoir.
        if target > 8192 {
            format.seek(
                SeekMode::Accurate,
                SeekTo::TimeStamp {
                    ts: target - 8192,
                    track_id: track.id,
                },
            )?;
        }
        let mut stream = Self {
            format,
            decoder,
            buffer: SampleBuffer::new(
                0,
                symphonia::core::audio::SignalSpec::new(file.rate, channel_mask),
            ),
            cursor: 0,
            limit: 0,
            target,
            end: file.frames + file.delay,
            channels,
            rate,
        };
        stream.refill()?;
        Ok(stream)
    }

    fn refill(&mut self) -> Result<()> {
        loop {
            let packet = self.format.next_packet()?;
            let start = packet.ts();
            let decoded = self.decoder.decode(&packet)?;
            let end = start + decoded.frames() as u64;
            if end <= self.target {
                continue;
            }
            if start > self.target
                || decoded.spec().rate != self.rate.get()
                || decoded.spec().channels.count() != usize::from(self.channels.get())
            {
                return Err("MP3 packet discontinuity or format change".into());
            }
            if self.buffer.capacity() < decoded.capacity() * usize::from(self.channels.get()) {
                self.buffer = SampleBuffer::new(decoded.capacity() as u64, *decoded.spec());
            }
            self.buffer.copy_interleaved_ref(decoded);
            let channels = usize::from(self.channels.get());
            self.cursor = (self.target - start) as usize * channels;
            self.limit = (self.end.min(end) - start) as usize * channels;
            self.target = end;
            return Ok(());
        }
    }

    pub fn next_sample(&mut self) -> Result<Option<f32>> {
        if self.cursor == self.limit {
            if self.target >= self.end {
                return Ok(None);
            }
            self.refill()?;
        }
        let sample = self.buffer.samples()[self.cursor];
        self.cursor += 1;
        Ok(Some(sample))
    }
}
