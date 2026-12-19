//! Audio files into other audio formats: the part of the converter that is the same on every system.
//!
//! What it does: [`AudioReader`] decodes MP3, AAC/M4A (AAC and ALAC), FLAC, WAV, AIFF, Ogg Vorbis and Ogg Opus (symphonia, and the
//! pure Rust Opus decoder of the filmcraft crates) into 32-bit float PCM; [`transcode`] brings it to the wanted channels and sample
//! rate and hands it to a [`PcmSink`]; [`WavSink`] and [`FlacSink`] are the sinks that are pure Rust. MP3 and AAC are written by
//! Windows' own encoders (Media Foundation, `rf_win::convert_audio`), which is a sink of its own. [`copy_tags`] carries the title,
//! artist, album and the cover over to the result.
//!
//! Why no OGG Vorbis or Opus target: there is no encoder for them in pure Rust (the usable ones are C libraries) and Windows has no
//! encoder for them, so they are left out rather than done badly.
//!
//! A decoder of a third party reads untrusted files, and the released build aborts on a panic: `rf_app::convert_audio` runs all of
//! this in a helper process, so a bad file ends that process only.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail, ensure};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS, Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// An audio format the converter writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioFormat {
    Mp3,
    /// AAC in an MPEG-4 file (`.m4a`).
    M4a,
    Flac,
    Wav,
}

impl AudioFormat {
    /// Every target, in the order the interface shows them.
    pub const ALL: [AudioFormat; 4] = [Self::Mp3, Self::Flac, Self::M4a, Self::Wav];

    /// The extension a file of this format gets, without the dot.
    pub fn ext(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::M4a => "m4a",
            Self::Flac => "flac",
            Self::Wav => "wav",
        }
    }

    /// The name in the interface.
    pub fn label(self) -> &'static str {
        match self {
            Self::Mp3 => "MP3",
            Self::M4a => "AAC (M4A)",
            Self::Flac => "FLAC",
            Self::Wav => "WAV",
        }
    }

    /// The format a file with this extension (lower case, no dot) IS, when it is one of the targets.
    pub fn of_ext(ext: &str) -> Option<Self> {
        Some(match ext {
            "mp3" => Self::Mp3,
            "m4a" | "aac" => Self::M4a,
            "flac" => Self::Flac,
            "wav" | "wave" => Self::Wav,
            _ => return None,
        })
    }

    /// Whether the format throws detail away to be small (the bitrate matters for these only).
    pub fn lossy(self) -> bool {
        matches!(self, Self::Mp3 | Self::M4a)
    }

    /// Whether the format has a bit depth to choose (16 or 24).
    pub fn has_bit_depth(self) -> bool {
        matches!(self, Self::Flac | Self::Wav)
    }

    fn tag_type(self) -> lofty::tag::TagType {
        use lofty::tag::TagType;
        match self {
            Self::Mp3 => TagType::Id3v2,
            Self::M4a => TagType::Mp4Ilst,
            Self::Flac => TagType::VorbisComments,
            Self::Wav => TagType::RiffInfo,
        }
    }
}

/// The extensions (lower case, no dot) of audio files the converter reads, beside the targets' own.
const OTHER_AUDIO: &[&str] = &["aif", "aiff", "aifc", "ogg", "oga", "opus"];

/// Whether a file with this extension (lower case, no dot) is audio the converter takes.
pub fn is_audio(ext: &str) -> bool {
    AudioFormat::of_ext(ext).is_some() || OTHER_AUDIO.contains(&ext)
}

/// The targets to offer for a selection of files with these extensions (lower case, no dot). Nothing when the selection is empty
/// or one of the files is no audio file; a format that every file already is, is left out.
pub fn audio_targets<'a>(exts: impl IntoIterator<Item = &'a str>) -> Vec<AudioFormat> {
    let mut all_are: Option<Option<AudioFormat>> = None;
    for ext in exts {
        if !is_audio(ext) {
            return Vec::new();
        }
        let this = AudioFormat::of_ext(ext);
        all_are = Some(match all_are {
            None => this,
            Some(so_far) if so_far == this => so_far,
            Some(_) => None,
        });
    }
    let Some(all_are) = all_are else {
        return Vec::new();
    };
    AudioFormat::ALL
        .into_iter()
        .filter(|f| Some(*f) != all_are)
        .collect()
}

/// How audio is written.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioOptions {
    /// Kilobits a second, for the formats that are [`AudioFormat::lossy`]. The nearest the encoder has is used.
    pub bitrate_kbps: u32,
    /// The sample rate of the result; `None`: the source's (the nearest one the encoder has, for MP3 and AAC).
    pub sample_rate: Option<u32>,
    /// 1 or 2; `None`: the source's, a surround mix brought down to two.
    pub channels: Option<u16>,
    /// 16 or 24, for FLAC and WAV; `None`: 24 for a source that has more than 16, else 16.
    pub bits: Option<u8>,
    /// Whether title, artist, album and cover are carried over.
    pub keep_tags: bool,
}

impl Default for AudioOptions {
    fn default() -> Self {
        Self {
            bitrate_kbps: 192,
            sample_rate: None,
            channels: None,
            bits: None,
            keep_tags: true,
        }
    }
}

/// How far a file has been read, for the progress of a file whose length in samples is not known up front.
struct Counting {
    file: File,
    pos: Arc<AtomicU64>,
}

impl Read for Counting {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        self.pos.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl Seek for Counting {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = self.file.seek(to)?;
        self.pos.store(p, Ordering::Relaxed);
        Ok(p)
    }
}

impl MediaSource for Counting {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        self.file.metadata().ok().map(|m| m.len())
    }
}

enum Engine {
    Symphonia {
        decoder: Box<dyn Decoder>,
        buf: Option<SampleBuffer<f32>>,
    },
    Opus {
        decoder: filmcraft_opus::Decoder,
    },
}

/// An audio file being decoded to interleaved 32-bit float samples.
pub struct AudioReader {
    format: Box<dyn FormatReader>,
    engine: Engine,
    track_id: u32,
    pos: Arc<AtomicU64>,
    len: u64,
    /// The decoded samples [`Self::next_block`] returns.
    block: Vec<f32>,
    /// The first block, decoded while opening (the channels and the rate of some codecs are known only from it).
    first: Option<Vec<f32>>,
    pub sample_rate: u32,
    pub channels: u16,
    /// The bits a sample has in the file, when the codec says (PCM, FLAC, ALAC): a 24-bit source is not made 16-bit by default.
    pub bits_per_sample: Option<u32>,
}

impl AudioReader {
    /// Opens `path` and decodes up to its first sound. An error says what is wrong with the file.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let file =
            File::open(path).with_context(|| format!("{} cannot be opened", path.display()))?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let pos = Arc::new(AtomicU64::new(0));
        let mss = MediaSourceStream::new(
            Box::new(Counting {
                file,
                pos: pos.clone(),
            }),
            Default::default(),
        );
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &MetadataOptions::default(),
            )
            .map_err(|_| anyhow::anyhow!("this is not an audio file the converter reads"))?;
        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .context("the file has no sound")?;
        let track_id = track.id;
        let params = track.codec_params.clone();
        let bits_per_sample = params.bits_per_sample.or(params.bits_per_coded_sample);
        let engine = if params.codec == CODEC_TYPE_OPUS {
            let head = params
                .extra_data
                .as_deref()
                .context("the Opus file has no header")?;
            let mut decoder =
                filmcraft_opus::Decoder::new(head).map_err(|e| anyhow::anyhow!("Opus: {e}"))?;
            decoder.set_trim_pre_skip(true);
            Engine::Opus { decoder }
        } else {
            let decoder = symphonia::default::get_codecs()
                .make(&params, &DecoderOptions::default())
                .map_err(|_| {
                    anyhow::anyhow!("the sound's coding is not one the converter reads")
                })?;
            Engine::Symphonia { decoder, buf: None }
        };
        let mut reader = Self {
            format,
            engine,
            track_id,
            pos,
            len,
            block: Vec::new(),
            first: None,
            sample_rate: 0,
            channels: 0,
            bits_per_sample,
        };
        // the first sound: its size says the channels and the rate
        let first = reader.decode_next()?.context("the file has no sound")?;
        ensure!(
            reader.channels > 0 && reader.sample_rate > 0,
            "the file's sound has no channels or no sample rate"
        );
        reader.first = Some(first);
        Ok(reader)
    }

    /// How much of the file has been read, 0 to 1.
    pub fn fraction(&self) -> f32 {
        if self.len == 0 {
            0.0
        } else {
            (self.pos.load(Ordering::Relaxed) as f64 / self.len as f64).min(1.0) as f32
        }
    }

    /// The next run of decoded samples, interleaved; `None` at the end of the file. A damaged part is skipped, not an error.
    pub fn next_block(&mut self) -> anyhow::Result<Option<&[f32]>> {
        if let Some(first) = self.first.take() {
            self.block = first;
            return Ok(Some(&self.block));
        }
        match self.decode_next()? {
            Some(b) => {
                self.block = b;
                Ok(Some(&self.block))
            }
            None => Ok(None),
        }
    }

    fn decode_next(&mut self) -> anyhow::Result<Option<Vec<f32>>> {
        let mut bad = 0u32;
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                // the end of the file, or the end of a stream that then starts anew (a chained Ogg): done
                Err(SymError::IoError(_)) | Err(SymError::ResetRequired) => return Ok(None),
                Err(e) => bail!("the file could not be read: {e}"),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match &mut self.engine {
                Engine::Symphonia { decoder, buf } => match decoder.decode(&packet) {
                    Ok(decoded) => {
                        let spec = *decoded.spec();
                        if decoded.frames() == 0 {
                            continue;
                        }
                        if self.channels == 0 {
                            self.channels = spec.channels.count() as u16;
                            self.sample_rate = spec.rate;
                        }
                        // (a change of channels or rate in the middle of a file would make a mess of the result: say so)
                        ensure!(
                            spec.channels.count() as u16 == self.channels
                                && spec.rate == self.sample_rate,
                            "the sound changes its channels or sample rate in the middle"
                        );
                        if buf.as_ref().is_none_or(|b| {
                            b.capacity() < decoded.capacity() * spec.channels.count()
                        }) {
                            *buf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
                        }
                        let b = buf.as_mut().expect("just made");
                        b.copy_interleaved_ref(decoded);
                        return Ok(Some(b.samples().to_vec()));
                    }
                    // a packet that does not decode is skipped; a file that is nothing but those is no audio
                    Err(SymError::DecodeError(_)) => {
                        bad += 1;
                        ensure!(bad < 500 || self.channels != 0, "the sound is damaged");
                    }
                    Err(SymError::IoError(_)) | Err(SymError::ResetRequired) => return Ok(None),
                    Err(e) => bail!("the sound could not be decoded: {e}"),
                },
                Engine::Opus { decoder } => match decoder.decode(Some(packet.buf())) {
                    Ok(planar) => {
                        let frames = planar.first().map_or(0, Vec::len);
                        if frames == 0 {
                            continue;
                        }
                        if self.channels == 0 {
                            self.channels = planar.len() as u16;
                            self.sample_rate = decoder.sample_rate();
                        }
                        let mut out = Vec::with_capacity(frames * planar.len());
                        for i in 0..frames {
                            for ch in &planar {
                                out.push(ch[i]);
                            }
                        }
                        return Ok(Some(out));
                    }
                    Err(_) => {
                        bad += 1;
                        ensure!(bad < 500 || self.channels != 0, "the sound is damaged");
                    }
                },
            }
        }
    }
}

/// Takes interleaved samples to `dst` channels: two from more by a downmix (centre and surrounds into the front pair, the bass
/// channel dropped), one from two by the mean, two from one by a copy. Other changes are not made (`ensure`d by the caller).
pub fn mix_channels(input: &[f32], src: usize, dst: usize, out: &mut Vec<f32>) {
    out.clear();
    if src == dst {
        out.extend_from_slice(input);
        return;
    }
    const K: f32 = std::f32::consts::FRAC_1_SQRT_2;
    for frame in input.chunks_exact(src) {
        // the front pair (WAV / Vorbis order: L R C LFE Ls Rs, and Lb Rb after for 7.1)
        let (l, r) = match src {
            1 => (frame[0], frame[0]),
            2 => (frame[0], frame[1]),
            3 => (
                (frame[0] + K * frame[2]) / (1.0 + K),
                (frame[1] + K * frame[2]) / (1.0 + K),
            ),
            4 => (
                (frame[0] + K * frame[2]) / (1.0 + K),
                (frame[1] + K * frame[3]) / (1.0 + K),
            ),
            5 => (
                (frame[0] + K * frame[2] + K * frame[3]) / (1.0 + 2.0 * K),
                (frame[1] + K * frame[2] + K * frame[4]) / (1.0 + 2.0 * K),
            ),
            _ => {
                let (ls, rs) = (
                    frame.get(4).copied().unwrap_or(0.0),
                    frame.get(5).copied().unwrap_or(0.0),
                );
                let (lb, rb) = (
                    frame.get(6).copied().unwrap_or(0.0),
                    frame.get(7).copied().unwrap_or(0.0),
                );
                let norm = 1.0 + 2.0 * K + if src > 6 { K } else { 0.0 };
                (
                    (frame[0] + K * frame[2] + K * ls + K * lb) / norm,
                    (frame[1] + K * frame[2] + K * rs + K * rb) / norm,
                )
            }
        };
        if dst == 1 {
            out.push((l + r) * 0.5);
        } else {
            out.push(l);
            out.push(r);
        }
    }
}

/// Changes the sample rate of interleaved audio as it streams by: a windowed sinc (Blackman-Harris) of 12 zero crossings a side,
/// its cutoff below the lower rate's Nyquist when the rate goes down, in 512 positions between two input samples.
pub struct Resampler {
    channels: usize,
    /// Input samples a step of one output sample covers.
    step: f64,
    half: usize,
    phases: Vec<Vec<f32>>,
    /// The input kept: `half` silent frames, then what arrived and has not been used up (interleaved).
    buf: Vec<f32>,
    /// Where the next output sample is, in frames of `buf`.
    pos: f64,
    /// Frames of input given in all, and of output made.
    input_frames: u64,
}

const PHASES: usize = 512;
const ZERO_CROSSINGS: f64 = 12.0;

impl Resampler {
    pub fn new(src_rate: u32, dst_rate: u32, channels: usize) -> Self {
        let step = src_rate as f64 / dst_rate as f64;
        let cutoff = (1.0 / step).min(1.0);
        // the kernel is as wide as its zero crossings, which are further apart (in input samples) when the cutoff is lower
        let half = (ZERO_CROSSINGS / cutoff).ceil() as usize;
        let phases = (0..=PHASES)
            .map(|p| {
                let frac = p as f64 / PHASES as f64;
                let mut taps: Vec<f64> = (0..2 * half)
                    .map(|k| {
                        // the tap's input sample is `k - half + 1` frames from the integer part of the position
                        let x = (k as f64 - half as f64 + 1.0) - frac;
                        let sinc = if x.abs() < 1e-12 {
                            1.0
                        } else {
                            (std::f64::consts::PI * x * cutoff).sin()
                                / (std::f64::consts::PI * x * cutoff)
                        };
                        let w = (x / half as f64 + 1.0) * 0.5; // 0 to 1 across the kernel
                        let window = if (0.0..=1.0).contains(&w) {
                            let t = 2.0 * std::f64::consts::PI * w;
                            0.35875 - 0.48829 * t.cos() + 0.14128 * (2.0 * t).cos()
                                - 0.01168 * (3.0 * t).cos()
                        } else {
                            0.0
                        };
                        sinc * window
                    })
                    .collect();
                // (every phase passes a steady level unchanged)
                let sum: f64 = taps.iter().sum();
                if sum.abs() > 1e-9 {
                    taps.iter_mut().for_each(|t| *t /= sum);
                }
                taps.into_iter().map(|t| t as f32).collect()
            })
            .collect();
        // (the kernel reaches `half` frames before the first sample: silence there)
        Self {
            channels,
            step,
            half,
            phases,
            buf: vec![0.0; half * channels],
            pos: half as f64,
            input_frames: 0,
        }
    }

    /// Feeds `input` (interleaved) and appends the output samples that are ready to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.buf.extend_from_slice(input);
        self.input_frames += (input.len() / self.channels) as u64;
        self.run(out, false);
    }

    /// The end of the input: the rest of the output, up to the last input sample's time.
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        let pad = vec![0.0; self.half * self.channels];
        self.buf.extend_from_slice(&pad);
        self.run(out, true);
    }

    fn run(&mut self, out: &mut Vec<f32>, last: bool) {
        let frames = self.buf.len() / self.channels;
        let ch = self.channels;
        loop {
            let idx = self.pos.floor() as usize;
            // the kernel needs frames idx-half+1 ..= idx+half
            if idx + self.half >= frames {
                break;
            }
            // the end: output stops where the input did (its frames start at `half` in `buf` and the first output at `half` too)
            if last && self.pos - self.half as f64 >= self.input_frames as f64 {
                break;
            }
            let phase = (((self.pos - idx as f64) * PHASES as f64).round() as usize).min(PHASES);
            let taps = &self.phases[phase];
            let base = (idx + 1 - self.half) * ch;
            for c in 0..ch {
                let mut acc = 0.0f32;
                for (k, w) in taps.iter().enumerate() {
                    acc += w * self.buf[base + k * ch + c];
                }
                out.push(acc);
            }
            self.pos += self.step;
        }
        // forget the frames no later output reaches
        let keep_from = (self.pos.floor() as usize + 1).saturating_sub(self.half);
        if keep_from > 0 && !last {
            self.buf.drain(..keep_from * ch);
            self.pos -= keep_from as f64;
        }
    }
}

/// Where converted audio goes: a file writer, or Windows' encoder. The samples are interleaved 32-bit floats at the rate and with
/// the channels the sink was made for.
pub trait PcmSink {
    fn write(&mut self, interleaved: &[f32]) -> anyhow::Result<()>;
    /// The end of the audio: the sink finishes its file.
    fn finish(self: Box<Self>) -> anyhow::Result<()>;
}

/// Reads `reader` to its end through the channel change and the rate change into `sink`. `progress(0..=1)` is called as it goes;
/// `cancel()` is asked between blocks. Gives false when it was cancelled (the sink is dropped without finishing).
pub fn transcode(
    mut reader: AudioReader,
    dst_rate: u32,
    dst_channels: u16,
    mut sink: Box<dyn PcmSink>,
    progress: &mut dyn FnMut(f32),
    cancel: &dyn Fn() -> bool,
) -> anyhow::Result<bool> {
    let (src_ch, dst_ch) = (reader.channels as usize, dst_channels as usize);
    ensure!(
        src_ch == dst_ch || (dst_ch == 1 || dst_ch == 2),
        "{src_ch} channels cannot be made {dst_ch}"
    );
    let mut resampler = (reader.sample_rate != dst_rate)
        .then(|| Resampler::new(reader.sample_rate, dst_rate, dst_ch));
    let (mut mixed, mut resampled) = (Vec::new(), Vec::new());
    while let Some(block) = reader.next_block()? {
        if cancel() {
            return Ok(false);
        }
        mix_channels(block, src_ch, dst_ch, &mut mixed);
        match &mut resampler {
            Some(r) => {
                resampled.clear();
                r.push(&mixed, &mut resampled);
                sink.write(&resampled)?;
            }
            None => sink.write(&mixed)?,
        }
        progress(reader.fraction());
    }
    if let Some(r) = &mut resampler {
        resampled.clear();
        r.finish(&mut resampled);
        sink.write(&resampled)?;
    }
    if cancel() {
        return Ok(false);
    }
    sink.finish()?;
    progress(1.0);
    Ok(true)
}

/// The rate and the channels the result gets, when the encoder has no say (WAV, FLAC).
pub fn plain_output(
    src_rate: u32,
    src_channels: u16,
    format: AudioFormat,
    options: &AudioOptions,
) -> (u32, u16) {
    let channels = options.channels.unwrap_or(match format {
        // FLAC keeps up to eight channels; the rest of the formats here are stereo at most
        AudioFormat::Flac => src_channels.min(8),
        _ => src_channels.min(2),
    });
    (options.sample_rate.unwrap_or(src_rate), channels)
}

/// The bit depth of a FLAC or WAV result: what was asked, else 24 for a source that has more than 16, else 16.
pub fn output_bits(options: &AudioOptions, source_bits: Option<u32>) -> u8 {
    options.bits.filter(|b| matches!(b, 16 | 24)).unwrap_or(
        if source_bits.is_some_and(|b| b > 16) {
            24
        } else {
            16
        },
    )
}

/// One sample as an integer of `bits` bits.
fn quantize(x: f32, bits: u8) -> i32 {
    let max = ((1i64 << (bits - 1)) - 1) as f32;
    let scale = (1i64 << (bits - 1)) as f32;
    (x * scale).round().clamp(-scale, max) as i32
}

/// A WAV file: 16 or 24 bits, the header written first and its sizes filled in at the end.
pub struct WavSink<W: Write + Seek> {
    w: W,
    bits: u8,
    data_bytes: u64,
}

impl<W: Write + Seek> WavSink<W> {
    pub fn new(mut w: W, rate: u32, channels: u16, bits: u8) -> anyhow::Result<Self> {
        ensure!(
            matches!(bits, 16 | 24) && (1..=2).contains(&channels),
            "a WAV of {channels} channels and {bits} bits is not made"
        );
        let block_align = channels * (bits as u16 / 8);
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF\0\0\0\0WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&channels.to_le_bytes());
        h.extend_from_slice(&rate.to_le_bytes());
        h.extend_from_slice(&(rate * block_align as u32).to_le_bytes());
        h.extend_from_slice(&block_align.to_le_bytes());
        h.extend_from_slice(&(bits as u16).to_le_bytes());
        h.extend_from_slice(b"data\0\0\0\0");
        w.write_all(&h)?;
        Ok(Self {
            w,
            bits,
            data_bytes: 0,
        })
    }
}

impl<W: Write + Seek> PcmSink for WavSink<W> {
    fn write(&mut self, interleaved: &[f32]) -> anyhow::Result<()> {
        let mut bytes = Vec::with_capacity(interleaved.len() * (self.bits as usize / 8));
        for &x in interleaved {
            let v = quantize(x, self.bits);
            bytes.extend_from_slice(&v.to_le_bytes()[..self.bits as usize / 8]);
        }
        self.data_bytes += bytes.len() as u64;
        // (the sizes are 32 bits: a WAV of more than 4 GB is not one)
        ensure!(
            self.data_bytes < u32::MAX as u64 - 64,
            "the result is too long for a WAV file (4 GB)"
        );
        self.w.write_all(&bytes)?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> anyhow::Result<()> {
        // an odd data size gets a pad byte in RIFF
        let pad = self.data_bytes % 2;
        if pad == 1 {
            self.w.write_all(&[0])?;
        }
        let data = self.data_bytes as u32;
        self.w.seek(SeekFrom::Start(4))?;
        self.w.write_all(&(36 + data + pad as u32).to_le_bytes())?;
        self.w.seek(SeekFrom::Start(40))?;
        self.w.write_all(&data.to_le_bytes())?;
        self.w.flush()?;
        Ok(())
    }
}

/// How many sample frames a FLAC frame has.
const FLAC_BLOCK: usize = 4096;

/// A FLAC file: frames written as they are made (the file is never held whole), the stream info at the front filled in at the end.
pub struct FlacSink<W: Write + Seek> {
    w: W,
    config: flacenc::config::Encoder,
    info: flacenc::component::StreamInfo,
    ctx: flacenc::source::Context,
    channels: usize,
    bits: u8,
    pending: Vec<i32>,
    frame_no: usize,
    total: u64,
    block: u16,
    rate: u32,
}

impl<W: Write + Seek> FlacSink<W> {
    pub fn new(mut w: W, rate: u32, channels: u16, bits: u8) -> anyhow::Result<Self> {
        use flacenc::error::Verify;
        ensure!(
            matches!(bits, 16 | 24) && (1..=8).contains(&channels) && (1..=655_350).contains(&rate),
            "a FLAC of {rate} Hz, {channels} channels and {bits} bits is not made"
        );
        let info =
            flacenc::component::StreamInfo::new(rate as usize, channels as usize, bits as usize)
                .map_err(|e| anyhow::anyhow!("FLAC: {e:?}"))?;
        info.verify().map_err(|e| anyhow::anyhow!("FLAC: {e:?}"))?;
        // "fLaC", then one metadata block (the last): the stream info, with its numbers still to come
        w.write_all(b"fLaC")?;
        w.write_all(&[0x80, 0, 0, 34])?;
        w.write_all(&[0u8; 34])?;
        Ok(Self {
            w,
            config: flacenc::config::Encoder::default(),
            info,
            ctx: flacenc::source::Context::new(bits as usize, channels as usize),
            channels: channels as usize,
            bits,
            pending: Vec::new(),
            frame_no: 0,
            total: 0,
            block: FLAC_BLOCK as u16,
            rate,
        })
    }

    fn encode(&mut self, frames: usize) -> anyhow::Result<()> {
        use flacenc::component::BitRepr;
        use flacenc::error::Verify;
        use flacenc::source::{Fill, FrameBuf};
        let samples: Vec<i32> = self.pending.drain(..frames * self.channels).collect();
        let mut fb =
            FrameBuf::with_size(self.channels, frames.max(flacenc::constant::MIN_BLOCK_SIZE))
                .map_err(|e| anyhow::anyhow!("FLAC: {e:?}"))?;
        fb.fill_interleaved(&samples)
            .map_err(|e| anyhow::anyhow!("FLAC: {e:?}"))?;
        self.ctx
            .fill_interleaved(&samples)
            .map_err(|e| anyhow::anyhow!("FLAC: {e:?}"))?;
        let config = self
            .config
            .clone()
            .into_verified()
            .map_err(|e| anyhow::anyhow!("FLAC: {e:?}"))?;
        let frame = flacenc::encode_fixed_size_frame(&config, &fb, self.frame_no, &self.info)
            .map_err(|e| anyhow::anyhow!("FLAC: {e:?}"))?;
        let mut sink = flacenc::bitsink::ByteSink::new();
        frame
            .write(&mut sink)
            .map_err(|e| anyhow::anyhow!("FLAC: {e:?}"))?;
        self.w.write_all(sink.as_slice())?;
        self.frame_no += 1;
        self.total += frames as u64;
        Ok(())
    }
}

impl<W: Write + Seek> PcmSink for FlacSink<W> {
    fn write(&mut self, interleaved: &[f32]) -> anyhow::Result<()> {
        self.pending
            .extend(interleaved.iter().map(|&x| quantize(x, self.bits)));
        while self.pending.len() >= FLAC_BLOCK * self.channels {
            self.encode(FLAC_BLOCK)?;
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> anyhow::Result<()> {
        let rest = self.pending.len() / self.channels;
        if rest > 0 {
            self.encode(rest)?;
        }
        // the stream info: block sizes, frame sizes unknown (0), rate, channels, bits, length, and MD5
        let mut si = Vec::with_capacity(34);
        si.extend_from_slice(&self.block.to_be_bytes());
        si.extend_from_slice(&self.block.to_be_bytes());
        si.extend_from_slice(&[0u8; 6]);
        let packed: u64 = ((self.rate as u64) << 44)
            | (((self.channels - 1) as u64) << 41)
            | (((self.bits - 1) as u64) << 36)
            | (self.total & 0xF_FFFF_FFFF);
        si.extend_from_slice(&packed.to_be_bytes());
        si.extend_from_slice(&self.ctx.md5_digest());
        self.w.seek(SeekFrom::Start(8))?;
        self.w.write_all(&si)?;
        self.w.flush()?;
        Ok(())
    }
}

/// Makes a NEW empty file in `dir` named `name`, or `name (2)`, `name (3)`... when that is taken (as `write_new` does, for a result
/// that is written as it is made: audio can be an hour long). Never replaces a file. The caller removes it when the work fails.
pub fn create_new_in(dir: &Path, name: &str) -> std::io::Result<(File, std::path::PathBuf)> {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 1u32.. {
        let path = if n == 1 {
            dir.join(name)
        } else {
            dir.join(format!("{stem} ({n}){ext}"))
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!("the loop over names only ends by returning")
}

/// Copies the tags of `source` (title, artist, album, year, track and the cover where the formats have them) into `dest`, in the
/// kind of tag `format` has. Nothing happens for a source with no tags.
pub fn copy_tags(source: &Path, dest: &Path, format: AudioFormat) -> anyhow::Result<()> {
    use lofty::file::TaggedFileExt;
    use lofty::tag::TagExt;
    let tagged = lofty::read_from_path(source).map_err(|e| anyhow::anyhow!("tags: {e}"))?;
    let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) else {
        return Ok(());
    };
    let mut tag = tag.clone();
    tag.re_map(format.tag_type());
    if tag.is_empty() {
        return Ok(());
    }
    tag.save_to_path(dest, lofty::config::WriteOptions::default())
        .map_err(|e| anyhow::anyhow!("tags: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn ext_list<'a>(v: &'a [&'a str]) -> Vec<AudioFormat> {
        audio_targets(v.iter().copied())
    }

    #[test]
    fn targets_leave_out_what_every_file_already_is() {
        assert_eq!(
            ext_list(&["wav"]),
            [AudioFormat::Mp3, AudioFormat::Flac, AudioFormat::M4a]
        );
        assert_eq!(
            ext_list(&["flac", "flac"]),
            [AudioFormat::Mp3, AudioFormat::M4a, AudioFormat::Wav]
        );
        assert_eq!(
            ext_list(&["ogg"]),
            AudioFormat::ALL,
            "Vorbis is read but not written"
        );
        assert_eq!(
            ext_list(&["opus", "mp3"]),
            AudioFormat::ALL,
            "a mixed selection offers every target"
        );
        assert_eq!(
            ext_list(&["aac"]),
            [AudioFormat::Mp3, AudioFormat::Flac, AudioFormat::Wav],
            "AAC is the M4A target's coding"
        );
        assert!(ext_list(&["wav", "png"]).is_empty(), "not all audio");
        assert!(ext_list(&[]).is_empty());
        assert!(is_audio("opus") && is_audio("aiff") && !is_audio("mp4") && !is_audio("txt"));
    }

    fn sine(rate: u32, secs: f32, freq: f32, channels: usize) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        let mut v = Vec::with_capacity(n * channels);
        for i in 0..n {
            let x = (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 0.5;
            for c in 0..channels {
                v.push(if c == 0 { x } else { -x });
            }
        }
        v
    }

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len().max(1) as f32).sqrt()
    }

    #[test]
    fn the_resampler_keeps_a_tone_and_the_length() {
        for &(from, to) in &[
            (44_100u32, 48_000u32),
            (48_000, 44_100),
            (96_000, 44_100),
            (22_050, 44_100),
        ] {
            let input = sine(from, 1.0, 1000.0, 2);
            let mut r = Resampler::new(from, to, 2);
            let mut out = Vec::new();
            for chunk in input.chunks(2 * 1000) {
                r.push(chunk, &mut out);
            }
            r.finish(&mut out);
            let frames = out.len() / 2;
            assert!(
                (frames as i64 - to as i64).abs() <= 2,
                "{from} to {to}: {frames} frames for a second"
            );
            // the middle of the result is the same tone: same level
            let mid = &out[(to as usize / 4) * 2..(to as usize * 3 / 4) * 2];
            assert!(
                (rms(mid) - 0.5 / 2f32.sqrt()).abs() < 0.01,
                "{from} to {to}: level {}",
                rms(mid)
            );
            // and the right frequency: count the rising zero crossings of the left channel in the middle
            let crossings = mid
                .chunks_exact(2)
                .map(|f| f[0])
                .collect::<Vec<_>>()
                .windows(2)
                .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
                .count();
            let secs = (mid.len() / 2) as f32 / to as f32;
            assert!(
                (crossings as f32 / secs - 1000.0).abs() < 10.0,
                "{from} to {to}: {} Hz",
                crossings as f32 / secs
            );
        }
    }

    #[test]
    fn channels_are_mixed_down_and_up() {
        let mut out = Vec::new();
        mix_channels(&[0.2, 0.6], 2, 1, &mut out);
        assert_eq!(out, [0.4]);
        mix_channels(&[0.3], 1, 2, &mut out);
        assert_eq!(out, [0.3, 0.3]);
        // 5.1: L R C LFE Ls Rs. A steady signal on every channel but the bass stays within range, the bass is dropped
        mix_channels(&[0.1, 0.1, 0.0, 0.9, 0.0, 0.0], 6, 2, &mut out);
        assert!(
            out[0] > 0.0 && out[0] < 0.1 && (out[0] - out[1]).abs() < 1e-6,
            "{out:?}"
        );
        mix_channels(&[0.5; 12], 6, 6, &mut out);
        assert_eq!(out.len(), 12);
    }

    #[test]
    fn a_wav_has_a_header_that_says_what_follows() {
        let mut cur = Cursor::new(Vec::new());
        {
            let mut s = WavSink::new(&mut cur, 48_000, 1, 24).unwrap();
            s.write(&[0.5, -0.5, 1.0]).unwrap();
            Box::new(s).finish().unwrap();
        }
        let b = cur.into_inner();
        assert_eq!(&b[0..4], b"RIFF");
        // (nine data bytes: a pad byte follows, and the RIFF size counts it)
        assert_eq!(b.len(), 44 + 9 + 1);
        assert_eq!(
            u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize,
            b.len() - 8
        );
        assert_eq!(u32::from_le_bytes(b[24..28].try_into().unwrap()), 48_000);
        assert_eq!(u16::from_le_bytes(b[34..36].try_into().unwrap()), 24);
        let data = u32::from_le_bytes(b[40..44].try_into().unwrap()) as usize;
        assert_eq!(data, 9);
        // 0.5 is 0x400000, -0.5 is 0xC00000, full scale clips to 0x7FFFFF
        assert_eq!(&b[44..47], &[0x00, 0x00, 0x40]);
        assert_eq!(&b[47..50], &[0x00, 0x00, 0xC0]);
        assert_eq!(&b[50..53], &[0xFF, 0xFF, 0x7F]);
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("rf-convert-audio-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn decode_all(path: &Path) -> (Vec<f32>, u32, u16) {
        let mut r = AudioReader::open(path).unwrap();
        let mut all = Vec::new();
        while let Some(b) = r.next_block().unwrap() {
            all.extend_from_slice(b);
        }
        (all, r.sample_rate, r.channels)
    }

    fn write_wav(path: &Path, rate: u32, ch: u16, bits: u8, samples: &[f32]) {
        let mut s = WavSink::new(std::fs::File::create(path).unwrap(), rate, ch, bits).unwrap();
        s.write(samples).unwrap();
        Box::new(s).finish().unwrap();
    }

    /// WAV to FLAC to WAV gives back every sample: the FLAC we write is lossless and a standard decoder (symphonia's) reads it.
    #[test]
    fn flac_is_lossless_and_readable() {
        let dir = tmp("flac");
        let input = sine(44_100, 1.5, 440.0, 2);
        let wav = dir.join("a.wav");
        write_wav(&wav, 44_100, 2, 16, &input);
        let flac = dir.join("a.flac");
        let reader = AudioReader::open(&wav).unwrap();
        assert_eq!((reader.sample_rate, reader.channels), (44_100, 2));
        let sink =
            Box::new(FlacSink::new(std::fs::File::create(&flac).unwrap(), 44_100, 2, 16).unwrap());
        let mut last = 0.0;
        assert!(transcode(reader, 44_100, 2, sink, &mut |p| last = p, &|| false).unwrap());
        assert_eq!(last, 1.0);
        let (a, ra, ca) = decode_all(&wav);
        let (b, rb, cb) = decode_all(&flac);
        assert_eq!((ra, ca), (rb, cb));
        assert_eq!(a.len(), b.len(), "the same number of samples");
        assert!(
            a == b,
            "a 16-bit file through FLAC is bit for bit what it was"
        );
        assert!(
            std::fs::metadata(&flac).unwrap().len() < std::fs::metadata(&wav).unwrap().len(),
            "FLAC is smaller"
        );
        // 24 bits, mono, a length that is no multiple of the block
        let mono = sine(48_000, 0.37, 1000.0, 1);
        let wav24 = dir.join("m.wav");
        write_wav(&wav24, 48_000, 1, 24, &mono);
        let flac24 = dir.join("m.flac");
        let sink = Box::new(
            FlacSink::new(std::fs::File::create(&flac24).unwrap(), 48_000, 1, 24).unwrap(),
        );
        assert!(
            transcode(
                AudioReader::open(&wav24).unwrap(),
                48_000,
                1,
                sink,
                &mut |_| {},
                &|| false
            )
            .unwrap()
        );
        assert!(decode_all(&wav24).0 == decode_all(&flac24).0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_rate_and_channel_count_reach_the_result() {
        let dir = tmp("rate");
        let wav = dir.join("a.wav");
        write_wav(&wav, 48_000, 2, 16, &sine(48_000, 1.0, 500.0, 2));
        let out = dir.join("b.wav");
        let sink =
            Box::new(WavSink::new(std::fs::File::create(&out).unwrap(), 22_050, 1, 16).unwrap());
        assert!(
            transcode(
                AudioReader::open(&wav).unwrap(),
                22_050,
                1,
                sink,
                &mut |_| {},
                &|| false
            )
            .unwrap()
        );
        let (b, rate, ch) = decode_all(&out);
        assert_eq!((rate, ch), (22_050, 1));
        assert!((b.len() as i64 - 22_050).abs() <= 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancel_stops_the_work() {
        let dir = tmp("cancel");
        let wav = dir.join("a.wav");
        write_wav(&wav, 44_100, 2, 16, &sine(44_100, 1.0, 500.0, 2));
        let sink = Box::new(WavSink::new(Cursor::new(Vec::new()), 44_100, 2, 16).unwrap());
        assert!(
            !transcode(
                AudioReader::open(&wav).unwrap(),
                44_100,
                2,
                sink,
                &mut |_| {},
                &|| true
            )
            .unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_is_no_audio_is_said_and_never_a_panic() {
        let dir = tmp("junk");
        for (name, bytes) in [
            ("a.mp3", b"this is not music at all".to_vec()),
            ("b.flac", vec![0u8; 500]),
            ("c.wav", b"RIFF".to_vec()),
            ("d.ogg", vec![7u8; 10_000]),
            ("e.m4a", Vec::new()),
        ] {
            let p = dir.join(name);
            std::fs::write(&p, bytes).unwrap();
            assert!(AudioReader::open(&p).is_err(), "{name}");
        }
        assert!(AudioReader::open(&dir.join("missing.wav")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tags_go_across_formats() {
        use lofty::file::TaggedFileExt;
        use lofty::tag::{Accessor, Tag, TagExt, TagType};
        let dir = tmp("tags");
        let wav = dir.join("a.wav");
        write_wav(&wav, 44_100, 2, 16, &sine(44_100, 0.5, 440.0, 2));
        let mut t = Tag::new(TagType::RiffInfo);
        t.set_title("Song".into());
        t.set_artist("Artist".into());
        t.save_to_path(&wav, lofty::config::WriteOptions::default())
            .unwrap();
        let flac = dir.join("a.flac");
        let sink =
            Box::new(FlacSink::new(std::fs::File::create(&flac).unwrap(), 44_100, 2, 16).unwrap());
        transcode(
            AudioReader::open(&wav).unwrap(),
            44_100,
            2,
            sink,
            &mut |_| {},
            &|| false,
        )
        .unwrap();
        copy_tags(&wav, &flac, AudioFormat::Flac).unwrap();
        let read = lofty::read_from_path(&flac).unwrap();
        let tag = read.primary_tag().expect("a tag");
        assert_eq!(
            (tag.title().as_deref(), tag.artist().as_deref()),
            (Some("Song"), Some("Artist"))
        );
        // the sound is still all there after the tag was written
        assert!(decode_all(&flac).0.len() > 40_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Astra 10: Exercises isolated FLAC boundary conditions, parameter validation errors,
    /// corrupt/truncated decode boundaries, and multi-channel 24-bit signals driving all
    /// enabled `flacenc 0.5.1` coding paths (`Constant`, `Verbatim`, `Fixed`, and `Lpc`
    /// `heapless::Vec<*, MAX_LPC_ORDER>` / UTF-8-like frame headers).
    #[test]
    fn flac_boundary_and_error_cases_exercise_flacenc_lpc_and_reject_invalid_params() {
        let dir = tmp("flac-astra10");

        // 1. Invalid channel counts, bit depths, and out-of-spec sample rates are cleanly rejected:
        for (rate, ch, bits) in [
            (44_100, 0, 16),
            (44_100, 9, 16),
            (44_100, 2, 8),
            (44_100, 2, 12),
            (44_100, 2, 32),
            (0, 2, 16),
            (1_000_000, 2, 16), // > FLAC max sample rate 655,350 Hz
        ] {
            assert!(
                FlacSink::new(Cursor::new(Vec::new()), rate, ch, bits).is_err(),
                "expected Err for invalid FLAC params ({rate}, {ch}, {bits})"
            );
        }

        // 2. Boundary: 0 samples written -> valid 42-byte fLaC + STREAMINFO header, no panic:
        {
            let mut cur = Cursor::new(Vec::new());
            let sink = Box::new(FlacSink::new(&mut cur, 48_000, 2, 24).unwrap());
            sink.finish().unwrap();
            let bytes = cur.into_inner();
            assert_eq!(&bytes[..4], b"fLaC");
            assert_eq!(bytes.len(), 42);
        }

        // 3. Boundary: 1-sample frame, exact `FLAC_BLOCK` (4096), and `FLAC_BLOCK + 1` (4097) frames:
        for &frames in &[1usize, FLAC_BLOCK, FLAC_BLOCK + 1] {
            let mut samples = Vec::with_capacity(frames * 2);
            for i in 0..frames {
                let t = i as f32 / 48_000.0;
                // Chirp + harmonic + full-scale clamp boundary [-1.0, +1.0]
                let l = ((2.0 * std::f32::consts::PI * (220.0 + 1800.0 * t) * t).sin() * 0.85
                    + (2.0 * std::f32::consts::PI * 3300.0 * t).cos() * 0.25)
                    .clamp(-1.0, 1.0);
                let r = if i == 0 {
                    -1.0
                } else if i + 1 == frames {
                    1.0
                } else {
                    -l * 0.5
                };
                samples.push(l);
                samples.push(r);
            }
            let flac_path = dir.join(format!("boundary_{frames}.flac"));
            {
                let mut sink = Box::new(
                    FlacSink::new(File::create(&flac_path).unwrap(), 48_000, 2, 24).unwrap(),
                );
                sink.write(&samples).unwrap();
                sink.finish().unwrap();
            }
            let (decoded, rate, ch) = decode_all(&flac_path);
            assert_eq!((rate, ch), (48_000, 2));
            assert_eq!(
                decoded.len(),
                frames * 2,
                "frame count mismatch for {frames}"
            );
        }

        // 4a. Maximum 8-channel (7.1) 24-bit multi-block encoding exercising Constant (DC),
        //     Fixed, and high-order QLPC subframes with dither across 9,000 frames (72,000 samples):
        let frames_8ch = FLAC_BLOCK * 2 + 808; // 9,000 frames -> 3 FLAC frames
        let mut multi = Vec::with_capacity(frames_8ch * 8);
        let mut lfsr: u32 = 0xACE1_2468;
        for i in 0..frames_8ch {
            let t = i as f32 / 44_100.0;
            lfsr ^= lfsr << 13;
            lfsr ^= lfsr >> 17;
            lfsr ^= lfsr << 5;
            let dither = ((lfsr & 0xFFFF) as f32 / 32768.0 - 1.0) * 0.005;
            let lpc_wave = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.45
                + (2.0 * std::f32::consts::PI * 1320.0 * t).sin() * 0.25
                + (2.0 * std::f32::consts::PI * 2970.0 * t).cos() * 0.15;
            let chirp = (2.0 * std::f32::consts::PI * (300.0 + 1200.0 * t) * t).sin() * 0.5;
            multi.push(0.0); // ch0: Constant zero subframe
            multi.push(0.25); // ch1: Constant non-zero DC subframe
            multi.push(lpc_wave); // ch2: Multi-tone harmonic (QLPC subframe)
            multi.push(-lpc_wave * 0.8); // ch3: Inverted harmonic (QLPC subframe)
            multi.push((lpc_wave * 0.5 + dither).clamp(-0.99, 0.99)); // ch4: Dithered harmonic (high-order QLPC)
            multi.push(chirp); // ch5: Swept frequency chirp (Fixed / QLPC)
            multi.push(((2.0 * std::f32::consts::PI * 880.0 * t).sin() * 0.6).clamp(-0.99, 0.99)); // ch6: 880 Hz tone
            multi.push((chirp * 0.7 - dither).clamp(-0.99, 0.99)); // ch7: Chirp + dither (QLPC)
        }
        let flac_8ch = dir.join("multi_8ch_24bit.flac");
        {
            let mut sink =
                Box::new(FlacSink::new(File::create(&flac_8ch).unwrap(), 44_100, 8, 24).unwrap());
            for chunk in multi.chunks(1111 * 8) {
                sink.write(chunk).unwrap();
            }
            sink.finish().unwrap();
        }
        let (dec8, r8, c8) = decode_all(&flac_8ch);
        assert_eq!((r8, c8), (44_100, 8));
        assert_eq!(dec8.len(), multi.len());
        let max_err = multi
            .iter()
            .zip(dec8.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_err < 1e-5,
            "24-bit 8ch FLAC lossless quantization error too high: {max_err}"
        );

        // 4b. High-entropy uncompressible 8-channel 24-bit white-noise block exercising `Verbatim` subframes:
        let verbatim_frames = 64usize;
        let mut noise_8ch = Vec::with_capacity(verbatim_frames * 8);
        for _ in 0..(verbatim_frames * 8) {
            lfsr ^= lfsr << 13;
            lfsr ^= lfsr >> 17;
            lfsr ^= lfsr << 5;
            noise_8ch.push(((lfsr & 0xFFFF) as f32 / 32768.0 - 1.0) * 0.75);
        }
        let flac_verb = dir.join("verbatim_8ch_24bit.flac");
        {
            let mut sink =
                Box::new(FlacSink::new(File::create(&flac_verb).unwrap(), 48_000, 8, 24).unwrap());
            sink.write(&noise_8ch).unwrap();
            sink.finish().unwrap();
        }
        let (dec_verb, rv, cv) = decode_all(&flac_verb);
        assert_eq!((rv, cv), (48_000, 8));
        assert_eq!(dec_verb.len(), noise_8ch.len());

        // 5. Truncated / corrupted FLAC files fail cleanly without panicking:
        let valid_bytes = std::fs::read(&flac_8ch).unwrap();
        for (name, slice) in [
            ("magic_only.flac", &b"fLaC"[..]),
            ("truncated_streaminfo.flac", &valid_bytes[..20]),
            ("header_no_frames.flac", &valid_bytes[..42]),
        ] {
            let bad = dir.join(name);
            std::fs::write(&bad, slice).unwrap();
            assert!(
                AudioReader::open(&bad).is_err(),
                "{name} must return Err, not panic"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
