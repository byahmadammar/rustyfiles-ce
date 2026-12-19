//! Our MP3 encoder (`rf_convert::mp3`) heard back as rustyfiles plays it: its files decoded by the player's engine.

use std::path::{Path, PathBuf};

use rf_convert::mp3::Mp3Encoder;
use rf_player::open;

/// A file of this test's own.
fn file(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rf-player-mp3-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// `channels` written as an MP3 file at `path`.
fn write_mp3(path: &Path, rate: u32, kbps: u32, channels: &[&[f32]]) {
    let mut e = Mp3Encoder::new(rate, channels.len(), kbps).unwrap();
    let mut bytes = e.encode(channels);
    bytes.extend(e.finish());
    e.info(&mut bytes);
    std::fs::write(path, bytes).unwrap();
}

/// Every sample of `path` as the player's engine decodes it, one list a channel.
fn decoded(path: &Path) -> (u32, Vec<Vec<f32>>) {
    let m = open(path).unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
    let s = &m.info().audio_streams[0];
    let (rate, ch) = (s.sample_rate, s.channels as usize);
    let n = (m.duration() * f64::from(rate)).round() as usize;
    let inter = m.audio(0, n, rate).unwrap();
    (
        rate,
        (0..ch)
            .map(|c| (0..n).map(|i| inter[i * ch + c]).collect())
            .collect(),
    )
}

/// The signal-to-noise ratio of `got` against `want` over `from..to`, in dB.
fn snr(want: &[f32], got: &[f32], from: usize, to: usize) -> f64 {
    let signal: f64 = want[from..to].iter().map(|&v| f64::from(v).powi(2)).sum();
    let noise: f64 = (from..to)
        .map(|i| (f64::from(got[i]) - f64::from(want[i])).powi(2))
        .sum();
    10.0 * (signal / noise.max(1e-12)).log10()
}

#[test]
fn a_tone_comes_back_whole_at_its_level_and_in_its_place() {
    let rate = 44_100;
    let tone = |hz: f32| -> Vec<f32> {
        (0..rate as usize)
            .map(|i| (i as f32 * hz * std::f32::consts::TAU / rate as f32).sin() * 0.4)
            .collect()
    };
    let (left, right) = (tone(440.0), tone(660.0));
    let path = file("tone.mp3");
    write_mp3(&path, rate, 256, &[&left, &right]);
    let (got_rate, back) = decoded(&path);
    assert_eq!((got_rate, back.len()), (rate, 2));
    // the Info frame's LAME extension has the decoder cut the delay and the padding: exactly the samples given, in their place
    assert_eq!(back[0].len(), left.len(), "the length");
    for (c, want) in [&left, &right].into_iter().enumerate() {
        let db = snr(want, &back[c], 10_000, 14_000);
        assert!(db > 40.0, "channel {c}: {db:.1} dB");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn an_attack_is_not_heard_ahead_of_itself() {
    // A sharp attack after silence (castanets, a drum): a long block spreads the noise of the attack over the 26 ms of the block,
    // ahead of the attack, where the silence hides nothing (pre-echo). Short blocks keep it to a few milliseconds.
    let (rate, at) = (44_100, 22_050);
    let mut seed = 0x2545_f491u32;
    let burst: Vec<f32> = (0..rate as usize)
        .map(|i| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            if (at..at + 4410).contains(&i) {
                (seed as f32 / u32::MAX as f32 - 0.5) * 0.5
            } else {
                0.0
            }
        })
        .collect();
    let path = file("burst.mp3");
    write_mp3(&path, rate, 128, &[&burst, &burst]);
    let (_, back) = decoded(&path);
    let power = |s: &[f32], from: usize, to: usize| {
        s[from..to]
            .iter()
            .map(|&v| f64::from(v).powi(2))
            .sum::<f64>()
            / (to - from) as f64
    };
    let loud = power(&burst, at, at + 4410);
    // what is heard over the 16 ms that end 7 ms before the attack (nearer, the synthesis filterbank spreads any noise of the
    // attack's subbands over 6 ms ahead of it, in every MP3, and an attack masks a little of what comes just before it). Long
    // blocks only, this is 34 dB under the attack; with short blocks, 63 dB.
    let ahead = power(&back[0], at - 1000, at - 300);
    let db = 10.0 * (ahead.max(1e-12) / loud).log10();
    assert!(
        db < -50.0,
        "the noise ahead of the attack is {db:.1} dB under it"
    );
    let _ = std::fs::remove_file(&path);
}
