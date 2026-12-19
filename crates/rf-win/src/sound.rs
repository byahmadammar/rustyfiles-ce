//! Windows' own sounds, played by name from the user's sound scheme (Control Panel > Sound > Sounds): what the user hears for the
//! same event in every other program, and nothing when the scheme has no sound for it.

/// The notification sound (the scheme's "Notification" event), asynchronously.
pub fn notify() {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};
    let name = crate::wide::wide("Notification.Default");
    unsafe {
        let _ = PlaySoundW(
            windows::core::PCWSTR(name.as_ptr()),
            None,
            SND_ALIAS | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

/// The error sound (the scheme's "Critical Stop"), asynchronously.
pub fn error() {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};
    let name = crate::wide::wide("SystemHand");
    unsafe {
        let _ = PlaySoundW(
            windows::core::PCWSTR(name.as_ptr()),
            None,
            SND_ALIAS | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

/// Windows' "Default Beep" sound (`.Default` in the user's sound scheme), routed through the System Sounds session (`SND_SYSTEM`),
/// asynchronously. This is the preview chime Windows' own volume slider plays; it stays silent when Default Beep is mapped to none
/// or when `RUSTYFILES_MUTE` is set.
pub fn default_beep() {
    if std::env::var_os("RUSTYFILES_MUTE").is_some() {
        return;
    }
    use windows::Win32::Media::Audio::{
        PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT, SND_SYSTEM,
    };
    let name = crate::wide::wide(".Default");
    unsafe {
        let _ = PlaySoundW(
            windows::core::PCWSTR(name.as_ptr()),
            None,
            SND_ALIAS | SND_ASYNC | SND_NODEFAULT | SND_SYSTEM,
        );
    }
}

/// The snip sound (Settings › Screen snip), asynchronously. The sound is made here, not a file: two short soft notes (1320 Hz, then
/// 1760 Hz 70 ms later), 16 bit mono at 22 050 Hz, about a fifth of a second. Silent with `RUSTYFILES_MUTE`.
pub fn shutter() {
    if std::env::var_os("RUSTYFILES_MUTE").is_some() {
        return;
    }
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    static WAV: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let wav = WAV.get_or_init(shutter_wav);
    // SAFETY: SND_MEMORY reads the bytes of the static for as long as the sound plays; the static is never freed.
    unsafe {
        let _ = PlaySoundW(
            windows::core::PCWSTR(wav.as_ptr().cast()),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

/// The WAV file of [`shutter`]: a RIFF header and the samples. Pure.
pub(crate) fn shutter_wav() -> Vec<u8> {
    const RATE: u32 = 22_050;
    let len = (RATE as f32 * 0.22) as usize;
    let mut samples = Vec::with_capacity(len);
    for i in 0..len {
        let t = i as f32 / RATE as f32;
        let tau = std::f32::consts::TAU;
        let mut v = if t < 0.09 {
            (tau * 1320.0 * t).sin() * (-t / 0.03).exp()
        } else {
            0.0
        };
        let t2 = t - 0.07;
        if t2 >= 0.0 {
            v += (tau * 1760.0 * t2).sin() * (-t2 / 0.05).exp();
        }
        // (a 2.5 ms fade-in: no click at the start)
        v *= (t * 400.0).min(1.0);
        samples.push((v * 0.45 * i16::MAX as f32) as i16);
    }
    let data = samples.len() as u32 * 2;
    let mut w = Vec::with_capacity(44 + data as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes()); // PCM
    w.extend_from_slice(&1u16.to_le_bytes()); // mono
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_shutter_is_a_short_valid_wav() {
        let w = super::shutter_wav();
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(&w[8..16], b"WAVEfmt ");
        let data = u32::from_le_bytes(w[40..44].try_into().unwrap()) as usize;
        assert_eq!(w.len(), 44 + data, "the header's sizes match the samples");
        let secs = data as f32 / 2.0 / 22_050.0;
        assert!(
            (0.1..0.3).contains(&secs),
            "about a fifth of a second: {secs}"
        );
        let loudest = w[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(
            loudest > 1000 && loudest < i16::MAX as u16,
            "audible and not clipped: {loudest}"
        );
    }
}
