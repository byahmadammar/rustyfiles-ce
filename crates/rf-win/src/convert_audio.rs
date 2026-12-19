//! The converter's audio work on this system: an audio file is decoded by `rf_convert::audio` and written as WAV or FLAC by it, or as
//! MP3 or AAC (an `.m4a` file) by Windows' own encoders through Media Foundation's sink writer. The result is a new file next to
//! the original; it is made as the audio goes through, so a cancel removes the half-written file and nothing else.
//!
//! This runs in a helper process (`rf_app::convert_audio`): the decoders are third party code and the released build aborts on a
//! panic, and an encoder of Windows can hang or fail on a PC where it is not installed.

use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Once;

use anyhow::{Context, bail};
use rf_convert::audio::{
    AudioFormat, AudioOptions, AudioReader, PcmSink, create_new_in, output_bits, plain_output,
    transcode,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{GUID, Interface, PCWSTR};

/// What one output type of an encoder is: its sample rate, channels and bits a second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputType {
    pub rate: u32,
    pub channels: u16,
    pub bps: u32,
}

/// The type of `types` the result gets: the channels asked for (an encoder that has none of those gives `None`), the sample rate
/// asked for or the nearest one the encoder has (an exact fraction of the source's rate first: 88.2 kHz to 44.1 kHz, not 48 kHz),
/// and the bitrate nearest to `want_bps` at that rate.
pub fn pick_output(
    types: &[OutputType],
    want_rate: u32,
    want_channels: u16,
    want_bps: u32,
    rate_is_asked: bool,
) -> Option<usize> {
    let with_channels: Vec<usize> = (0..types.len())
        .filter(|&i| types[i].channels == want_channels)
        .collect();
    let mut rates: Vec<u32> = with_channels.iter().map(|&i| types[i].rate).collect();
    rates.sort_unstable();
    rates.dedup();
    let rate = if rates.contains(&want_rate) {
        want_rate
    } else {
        let exact_fraction = if rate_is_asked {
            None
        } else {
            rates.iter().rev().copied().find(|r| want_rate % r == 0)
        };
        exact_fraction.or_else(|| {
            rates
                .iter()
                .copied()
                .min_by_key(|r| (r.abs_diff(want_rate), u32::MAX - r))
        })?
    };
    with_channels
        .into_iter()
        .filter(|&i| types[i].rate == rate)
        .min_by_key(|&i| (types[i].bps.abs_diff(want_bps), types[i].bps))
}

static START: Once = Once::new();

/// Media Foundation and COM (multithreaded, on this thread) for the encoders.
fn startup() {
    if !crate::dll_guard::media_foundation_available() {
        return;
    }
    START.call_once(|| unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    });
    // an apartment of another kind that is already there is fine
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn subtype(format: AudioFormat) -> GUID {
    match format {
        AudioFormat::Mp3 => MFAudioFormat_MP3,
        _ => MFAudioFormat_AAC,
    }
}

/// The output types Windows' encoder of `format` has (sample rate, channels, bitrate), with the types themselves.
fn encoder_types(format: AudioFormat) -> anyhow::Result<(Vec<OutputType>, Vec<IMFMediaType>)> {
    let sub = subtype(format);
    // (the encoders of the system, of any kind: hardware ones included)
    let collection =
        unsafe { MFTranscodeGetAudioOutputAvailableTypes(&sub, MFT_ENUM_FLAG_ALL.0 as u32, None) }
            .map_err(|e| anyhow::anyhow!("this Windows has no {} encoder ({e})", format.label()))?;
    let n = unsafe { collection.GetElementCount() }?;
    let (mut infos, mut types) = (Vec::new(), Vec::new());
    for i in 0..n {
        let Ok(unknown) = (unsafe { collection.GetElement(i) }) else {
            continue;
        };
        let Ok(ty) = unknown.cast::<IMFMediaType>() else {
            continue;
        };
        let get = |key: &GUID| unsafe { ty.GetUINT32(key) }.ok();
        let (Some(rate), Some(channels), Some(bytes)) = (
            get(&MF_MT_AUDIO_SAMPLES_PER_SECOND),
            get(&MF_MT_AUDIO_NUM_CHANNELS),
            get(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND),
        ) else {
            continue;
        };
        infos.push(OutputType {
            rate,
            channels: channels as u16,
            bps: bytes.saturating_mul(8),
        });
        types.push(ty);
    }
    if infos.is_empty() {
        bail!("this Windows has no {} encoder", format.label());
    }
    Ok((infos, types))
}

/// A file written by Windows' MP3 or AAC encoder, fed 16-bit samples.
struct MfSink {
    writer: IMFSinkWriter,
    rate: u32,
    channels: usize,
    frames: u64,
}

impl MfSink {
    fn new(
        path: &Path,
        format: AudioFormat,
        target: &IMFMediaType,
        rate: u32,
        channels: u16,
    ) -> anyhow::Result<Self> {
        unsafe {
            let wide: Vec<u16> = path
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // (the file was made empty by us a moment ago: the byte stream may start it over)
            let stream = MFCreateFile(
                MF_ACCESSMODE_READWRITE,
                MF_OPENMODE_RESET_IF_EXIST,
                MF_FILEFLAGS_NONE,
                PCWSTR(wide.as_ptr()),
            )?;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.context("no attributes")?;
            let container = if format == AudioFormat::Mp3 {
                MFTranscodeContainerType_MP3
            } else {
                MFTranscodeContainerType_MPEG4
            };
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &container)?;
            let writer = MFCreateSinkWriterFromURL(PCWSTR::null(), &stream, &attrs)?;
            if format == AudioFormat::M4a {
                // raw AAC frames: the MPEG-4 file frames them itself
                target.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            }
            let index = writer.AddStream(target)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels as u32 * 2)?;
            input.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                rate * channels as u32 * 2,
            )?;
            input.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            writer.SetInputMediaType(index, &input, None).map_err(|e| {
                anyhow::anyhow!(
                    "the {} encoder does not take this sound ({e})",
                    format.label()
                )
            })?;
            writer.BeginWriting()?;
            Ok(Self {
                writer,
                rate,
                channels: channels as usize,
                frames: 0,
            })
        }
    }
}

impl PcmSink for MfSink {
    fn write(&mut self, interleaved: &[f32]) -> anyhow::Result<()> {
        if interleaved.is_empty() {
            return Ok(());
        }
        let bytes = interleaved.len() * 2;
        unsafe {
            let buffer = MFCreateMemoryBuffer(bytes as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            let dst = std::slice::from_raw_parts_mut(data as *mut i16, interleaved.len());
            for (d, &x) in dst.iter_mut().zip(interleaved) {
                *d = (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            let frames = (interleaved.len() / self.channels) as u64;
            sample.SetSampleTime((self.frames * 10_000_000 / self.rate as u64) as i64)?;
            sample.SetSampleDuration((frames * 10_000_000 / self.rate as u64) as i64)?;
            self.writer
                .WriteSample(0, &sample)
                .map_err(|e| anyhow::anyhow!("the encoder failed ({e})"))?;
            self.frames += frames;
        }
        Ok(())
    }

    fn finish(self: Box<Self>) -> anyhow::Result<()> {
        unsafe { self.writer.Finalize() }
            .map_err(|e| anyhow::anyhow!("the file could not be finished ({e})"))
    }
}

/// Converts `source` to `format` next to it. `on_dest` is told the new file's name as soon as it exists (a caller that has to kill
/// the process removes it). `progress(0..=1)`; `cancel()` is asked between blocks. Gives the new file, or `None` when it was
/// cancelled (nothing is left). A file that fails is removed too: no half-written file stays.
pub fn convert_file(
    source: &Path,
    format: AudioFormat,
    options: &AudioOptions,
    on_dest: &dyn Fn(&Path),
    progress: &mut dyn FnMut(f32),
    cancel: &dyn Fn() -> bool,
) -> anyhow::Result<Option<PathBuf>> {
    startup();
    let reader = AudioReader::open(source)?;
    let (src_rate, src_ch, src_bits) =
        (reader.sample_rate, reader.channels, reader.bits_per_sample);
    let dir = source
        .parent()
        .with_context(|| format!("{} has no folder", source.display()))?;
    let lossy = format.lossy();
    // what the result is like: the encoder decides for MP3 and AAC, nothing does for WAV and FLAC
    let (rate, channels, target) = if lossy {
        let (infos, types) = encoder_types(format)?;
        let want_ch = options.channels.unwrap_or(src_ch.min(2));
        let want_rate = options.sample_rate.unwrap_or(src_rate);
        let i = pick_output(
            &infos,
            want_rate,
            want_ch,
            options.bitrate_kbps.saturating_mul(1000),
            options.sample_rate.is_some(),
        )
        .with_context(|| {
            format!(
                "the {} encoder has no {want_ch}-channel sound",
                format.label()
            )
        })?;
        (infos[i].rate, infos[i].channels, Some(types[i].clone()))
    } else {
        let (r, c) = plain_output(src_rate, src_ch, format, options);
        (r, c, None)
    };
    let (file, dest) = create_new_in(dir, &rf_convert::target_name(source, format.ext()))?;
    on_dest(&dest);
    let made = (|| -> anyhow::Result<bool> {
        let sink: Box<dyn PcmSink> = match format {
            AudioFormat::Wav => Box::new(rf_convert::audio::WavSink::new(
                BufWriter::new(file),
                rate,
                channels,
                output_bits(options, src_bits),
            )?),
            AudioFormat::Flac => Box::new(rf_convert::audio::FlacSink::new(
                BufWriter::new(file),
                rate,
                channels,
                output_bits(options, src_bits),
            )?),
            AudioFormat::Mp3 | AudioFormat::M4a => {
                drop(file);
                Box::new(MfSink::new(
                    &dest,
                    format,
                    target.as_ref().context("no encoder type")?,
                    rate,
                    channels,
                )?)
            }
        };
        transcode(reader, rate, channels, sink, progress, cancel)
    })();
    match made {
        Ok(true) => {
            if options.keep_tags {
                // (a source with odd tags is still converted: the sound is what was asked for)
                if let Err(e) = rf_convert::audio::copy_tags(source, &dest, format) {
                    log::warn!("convert audio: {}: {e:#}", source.display());
                }
            }
            Ok(Some(dest))
        }
        Ok(false) => {
            let _ = std::fs::remove_file(&dest);
            Ok(None)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&dest);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(rate: u32, channels: u16, kbps: u32) -> OutputType {
        OutputType {
            rate,
            channels,
            bps: kbps * 1000,
        }
    }

    #[test]
    fn the_nearest_output_type_is_picked() {
        let types = [
            t(44_100, 2, 128),
            t(44_100, 2, 192),
            t(48_000, 2, 192),
            t(48_000, 1, 96),
            t(44_100, 1, 64),
        ];
        // the rate and channels as asked, the bitrate nearest
        assert_eq!(pick_output(&types, 44_100, 2, 200_000, false), Some(1));
        assert_eq!(pick_output(&types, 48_000, 2, 128_000, true), Some(2));
        assert_eq!(pick_output(&types, 44_100, 1, 128_000, false), Some(4));
        // a rate the encoder lacks: an exact fraction first (88.2 kHz to 44.1 kHz), else the nearest
        assert_eq!(pick_output(&types, 88_200, 2, 192_000, false), Some(1));
        assert_eq!(pick_output(&types, 96_000, 2, 192_000, false), Some(2));
        assert_eq!(
            pick_output(&types, 32_000, 2, 128_000, false),
            Some(0),
            "nearest: 44.1 kHz"
        );
        // asked for 40 kHz: the nearest, never an exact fraction of it
        assert_eq!(pick_output(&types, 40_000, 2, 128_000, true), Some(0));
        assert_eq!(
            pick_output(&types, 44_100, 6, 128_000, false),
            None,
            "no six-channel type"
        );
    }

    /// The encoders of this Windows, when it has them (a PC without Media Foundation's encoders says so instead of failing).
    #[test]
    fn windows_encoders_write_mp3_and_aac() {
        use rf_convert::audio::{AudioReader, WavSink};
        let dir = std::env::temp_dir().join(format!("rf-convert-audio-win-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("tone.wav");
        let mut s = WavSink::new(std::fs::File::create(&wav).unwrap(), 44_100, 2, 16).unwrap();
        let tone: Vec<f32> = (0..44_100 * 2)
            .flat_map(|i| {
                let x =
                    (2.0 * std::f32::consts::PI * 440.0 * (i / 2) as f32 / 44_100.0).sin() * 0.4;
                [x, x]
            })
            .collect();
        s.write(&tone).unwrap();
        Box::new(s).finish().unwrap();
        for format in [
            AudioFormat::Mp3,
            AudioFormat::M4a,
            AudioFormat::Flac,
            AudioFormat::Wav,
        ] {
            let mut last = 0.0;
            let made = convert_file(
                &wav,
                format,
                &AudioOptions::default(),
                &|_| {},
                &mut |p| last = p,
                &|| false,
            );
            let made = match made {
                Ok(Some(p)) => p,
                Err(e) if format.lossy() && e.to_string().contains("no ") => {
                    eprintln!("{} skipped: {e:#}", format.label());
                    continue;
                }
                other => panic!("{}: {other:?}", format.label()),
            };
            assert_eq!(last, 1.0);
            assert!(
                made.extension().unwrap() == format.ext(),
                "{}",
                made.display()
            );
            let r =
                AudioReader::open(&made).unwrap_or_else(|e| panic!("{}: {e:#}", made.display()));
            assert_eq!(
                (r.sample_rate, r.channels),
                (44_100, 2),
                "{}",
                format.label()
            );
        }
        // a cancel leaves nothing
        let before = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(
            convert_file(
                &wav,
                AudioFormat::Flac,
                &AudioOptions::default(),
                &|_| {},
                &mut |_| {},
                &|| true
            )
            .unwrap(),
            None
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
