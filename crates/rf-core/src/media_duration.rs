//! Minimal header-only duration reader for ISO BMFF (MP4/MOV/M4V/M4A/3GP) and Matroska/WebM (MKV/WebM/MKA).
//!
//! Those two containers account for the vast majority of large video clip folders (camera/phone/export MP4 & MOV,
//! OBS/web MKV & WebM). Reading their duration headers directly avoids queueing hundreds of sequential COM calls on
//! `rf-shell-sta` (and handles MKV/WebM even when Windows' optional Web Media Extensions property handler is slow or
//! absent). Every other format (MP3, WAV, FLAC, OGG, AVI, WMV, TS, …) and any ambiguous or non-standard file returns
//! `None` so callers fall back to Windows' `System.Media.Duration` (`rf_win::propcols::SystemSource`).
//!
//! Never scans multi-GB payloads: seeks straight past `mdat` boxes and stops immediately at Matroska `Cluster`.

#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

/// Windows 100-nanosecond ticks per second (`System.Media.Duration` unit).
const TICKS_PER_SEC: u128 = 10_000_000;

/// Exact duration in 100-nanosecond ticks from MP4/MOV or MKV/WebM headers, or `None` to fall back to the OS.
pub fn duration_100ns(path: &Path) -> Option<u64> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    duration_100ns_reader(&mut f, len)
}

/// Exact duration in 100-nanosecond ticks from any seekable reader of known byte length `file_len`.
pub fn duration_100ns_reader<R: Read + Seek>(r: &mut R, file_len: u64) -> Option<u64> {
    if file_len < 16 {
        return None;
    }
    r.seek(SeekFrom::Start(0)).ok()?;
    let mut head = [0u8; 16];
    r.read_exact(&mut head).ok()?;

    if head[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return parse_matroska(r, file_len);
    }
    if matches!(
        &head[4..8],
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot" | b"uuid"
    ) {
        return parse_isobmff(r, file_len);
    }
    None
}

#[inline]
fn ratio_to_ticks(num: u128, den: u128) -> Option<u64> {
    if num == 0 || den == 0 {
        return None;
    }
    let ticks = num / den;
    (ticks > 0).then(|| u64::try_from(ticks).ok()).flatten()
}

// -----------------------------------------------------------------------------
// ISO BMFF (MP4 / MOV / M4V / M4A / 3GP / 3G2): `moov` -> `mvhd` (or `mvex/mehd`)
// -----------------------------------------------------------------------------

fn read_iso_box<R: Read + Seek>(r: &mut R, pos: u64, limit: u64) -> Option<([u8; 4], u64, u64)> {
    if pos.checked_add(8)? > limit {
        return None;
    }
    r.seek(SeekFrom::Start(pos)).ok()?;
    let mut hdr = [0u8; 8];
    r.read_exact(&mut hdr).ok()?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];

    let (payload, end) = match size32 {
        0 => (pos.checked_add(8)?, limit),
        1 => {
            if pos.checked_add(16)? > limit {
                return None;
            }
            let mut ext = [0u8; 8];
            r.read_exact(&mut ext).ok()?;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return None;
            }
            let end = pos.checked_add(size64)?;
            (pos.checked_add(16)?, end)
        }
        2..=7 => return None,
        n => (pos.checked_add(8)?, pos.checked_add(u64::from(n))?),
    };
    (end <= limit && end > pos && payload <= end).then_some((kind, payload, end))
}

fn parse_isobmff<R: Read + Seek>(r: &mut R, file_len: u64) -> Option<u64> {
    let mut pos = 0u64;
    for _ in 0..128 {
        if pos >= file_len {
            break;
        }
        let (kind, payload, end) = read_iso_box(r, pos, file_len)?;
        if &kind == b"moov" {
            return parse_moov(r, payload, end);
        }
        pos = end;
    }
    None
}

fn parse_moov<R: Read + Seek>(r: &mut R, start: u64, end: u64) -> Option<u64> {
    let mut timescale: Option<u32> = None;
    let mut zero_mvhd = false;
    let mut mehd_dur: Option<u64> = None;

    let mut pos = start;
    for _ in 0..256 {
        if pos >= end {
            break;
        }
        let (kind, payload, box_end) = read_iso_box(r, pos, end)?;
        match &kind {
            b"mvhd" => {
                let len = box_end - payload;
                if len < 20 {
                    return None;
                }
                r.seek(SeekFrom::Start(payload)).ok()?;
                let mut v = [0u8; 1];
                r.read_exact(&mut v).ok()?;
                let (ts, dur) = match v[0] {
                    0 => {
                        let mut b = [0u8; 19];
                        r.read_exact(&mut b).ok()?;
                        let ts = u32::from_be_bytes([b[11], b[12], b[13], b[14]]);
                        let d = u32::from_be_bytes([b[15], b[16], b[17], b[18]]);
                        if d == u32::MAX {
                            return None;
                        }
                        (ts, u64::from(d))
                    }
                    1 => {
                        if len < 32 {
                            return None;
                        }
                        let mut b = [0u8; 31];
                        r.read_exact(&mut b).ok()?;
                        let ts = u32::from_be_bytes([b[19], b[20], b[21], b[22]]);
                        let d = u64::from_be_bytes([
                            b[23], b[24], b[25], b[26], b[27], b[28], b[29], b[30],
                        ]);
                        if d == u64::MAX {
                            return None;
                        }
                        (ts, d)
                    }
                    _ => return None,
                };
                if ts == 0 {
                    return None;
                }
                if dur > 0 {
                    return ratio_to_ticks(u128::from(dur) * TICKS_PER_SEC, u128::from(ts));
                }
                timescale = Some(ts);
                zero_mvhd = true;
            }
            b"mvex" if mehd_dur.is_none() => {
                mehd_dur = parse_mvex_mehd(r, payload, box_end);
            }
            _ => {}
        }
        if zero_mvhd && let (Some(ts), Some(dur)) = (timescale, mehd_dur) {
            return ratio_to_ticks(u128::from(dur) * TICKS_PER_SEC, u128::from(ts));
        }
        pos = box_end;
    }
    None
}

fn parse_mvex_mehd<R: Read + Seek>(r: &mut R, start: u64, end: u64) -> Option<u64> {
    let mut pos = start;
    for _ in 0..64 {
        if pos >= end {
            break;
        }
        let (kind, payload, box_end) = read_iso_box(r, pos, end)?;
        if &kind == b"mehd" {
            let len = box_end - payload;
            if len < 8 {
                return None;
            }
            r.seek(SeekFrom::Start(payload)).ok()?;
            let mut hdr = [0u8; 4];
            r.read_exact(&mut hdr).ok()?;
            return match hdr[0] {
                0 => {
                    let mut d = [0u8; 4];
                    r.read_exact(&mut d).ok()?;
                    let v = u32::from_be_bytes(d);
                    (v > 0 && v != u32::MAX).then_some(u64::from(v))
                }
                1 if len >= 12 => {
                    let mut d = [0u8; 8];
                    r.read_exact(&mut d).ok()?;
                    let v = u64::from_be_bytes(d);
                    (v > 0 && v != u64::MAX).then_some(v)
                }
                _ => None,
            };
        }
        pos = box_end;
    }
    None
}

// -----------------------------------------------------------------------------
// Matroska / WebM (MKV / WEBM / MKA): `Segment` -> `Info` before `Cluster`
// -----------------------------------------------------------------------------

const EBML_ID_HEADER: u32 = 0x1A45_DFA3;
const EBML_ID_SEGMENT: u32 = 0x1853_8067;
const EBML_ID_INFO: u32 = 0x1549_A966;
const EBML_ID_TIMESTAMP_SCALE: u32 = 0x2AD7_B1;
const EBML_ID_DURATION: u32 = 0x4489;
const EBML_ID_CLUSTER: u32 = 0x1F43_B675;

fn read_ebml_id<R: Read>(r: &mut R) -> Option<(u32, u64)> {
    let mut b0 = [0u8; 1];
    r.read_exact(&mut b0).ok()?;
    let lz = b0[0].leading_zeros() as usize;
    if b0[0] == 0 || lz > 3 {
        return None;
    }
    let mut id = u32::from(b0[0]);
    if lz > 0 {
        let mut rest = [0u8; 3];
        r.read_exact(&mut rest[..lz]).ok()?;
        for &b in &rest[..lz] {
            id = (id << 8) | u32::from(b);
        }
    }
    Some((id, (lz + 1) as u64))
}

fn read_ebml_size<R: Read>(r: &mut R) -> Option<(Option<u64>, u64)> {
    let mut b0 = [0u8; 1];
    r.read_exact(&mut b0).ok()?;
    if b0[0] == 0 {
        return None;
    }
    let lz = b0[0].leading_zeros() as usize;
    let len = lz + 1;
    let mut val = u64::from(b0[0] & (0x7Fu8 >> lz));
    if lz > 0 {
        let mut rest = [0u8; 7];
        r.read_exact(&mut rest[..lz]).ok()?;
        for &b in &rest[..lz] {
            val = (val << 8) | u64::from(b);
        }
    }
    let all_ones = (1u64 << (7 * len)) - 1;
    Some(((val != all_ones).then_some(val), len as u64))
}

fn read_ebml_uint<R: Read>(r: &mut R, size: u64) -> Option<u64> {
    if size > 8 {
        return None;
    }
    let mut buf = [0u8; 8];
    let n = size as usize;
    if n > 0 {
        r.read_exact(&mut buf[..n]).ok()?;
    }
    Some(
        buf[..n]
            .iter()
            .fold(0u64, |acc, &b| (acc << 8) | u64::from(b)),
    )
}

fn read_ebml_float<R: Read>(r: &mut R, size: u64) -> Option<f64> {
    match size {
        4 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b).ok()?;
            Some(f64::from(f32::from_be_bytes(b)))
        }
        8 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b).ok()?;
            Some(f64::from_be_bytes(b))
        }
        _ => None,
    }
}

fn parse_matroska<R: Read + Seek>(r: &mut R, file_len: u64) -> Option<u64> {
    r.seek(SeekFrom::Start(0)).ok()?;
    let (id, il) = read_ebml_id(r)?;
    if id != EBML_ID_HEADER {
        return None;
    }
    let (sz, sl) = read_ebml_size(r)?;
    let mut pos = il.checked_add(sl)?.checked_add(sz?)?;

    // Find Segment (normally immediately after the EBML header).
    let mut seg_start = None;
    let mut seg_end = file_len;
    for _ in 0..8 {
        if pos >= file_len {
            break;
        }
        r.seek(SeekFrom::Start(pos)).ok()?;
        let (id, il) = read_ebml_id(r)?;
        let (sz_opt, sl) = read_ebml_size(r)?;
        let data = pos.checked_add(il)?.checked_add(sl)?;
        if data > file_len {
            return None;
        }
        if id == EBML_ID_SEGMENT {
            seg_start = Some(data);
            if let Some(sz) = sz_opt {
                seg_end = data.saturating_add(sz).min(file_len);
            }
            break;
        }
        pos = data.checked_add(sz_opt?)?;
    }

    // Walk direct children of Segment until Info; stop immediately at Cluster so we never scan payloads.
    let mut pos = seg_start?;
    for _ in 0..64 {
        if pos >= seg_end {
            break;
        }
        r.seek(SeekFrom::Start(pos)).ok()?;
        let (id, il) = read_ebml_id(r)?;
        let (sz_opt, sl) = read_ebml_size(r)?;
        let data = pos.checked_add(il)?.checked_add(sl)?;
        if data > seg_end || id == EBML_ID_CLUSTER {
            break;
        }
        let sz = sz_opt?;
        let elem_end = data.checked_add(sz)?;
        if elem_end > seg_end || elem_end <= pos {
            break;
        }
        if id == EBML_ID_INFO {
            return if sz <= 256 * 1024 {
                r.seek(SeekFrom::Start(data)).ok()?;
                let mut buf = vec![0u8; sz as usize];
                r.read_exact(&mut buf).ok()?;
                parse_mkv_info(&mut Cursor::new(buf.as_slice()), 0, sz)
            } else {
                parse_mkv_info(r, data, elem_end)
            };
        }
        pos = elem_end;
    }
    None
}

fn parse_mkv_info<R: Read + Seek>(r: &mut R, start: u64, end: u64) -> Option<u64> {
    let mut scale: u64 = 1_000_000;
    let mut duration: Option<f64> = None;
    let mut pos = start;

    for _ in 0..256 {
        if pos >= end {
            break;
        }
        r.seek(SeekFrom::Start(pos)).ok()?;
        let (id, il) = read_ebml_id(r)?;
        let (sz_opt, sl) = read_ebml_size(r)?;
        let data = pos.checked_add(il)?.checked_add(sl)?;
        let elem_end = data.checked_add(sz_opt?)?;
        if elem_end > end || elem_end <= pos {
            break;
        }
        match id {
            EBML_ID_TIMESTAMP_SCALE => scale = read_ebml_uint(r, elem_end - data)?,
            EBML_ID_DURATION => duration = read_ebml_float(r, elem_end - data),
            _ => {}
        }
        pos = elem_end;
    }

    let dur = duration?;
    if !dur.is_finite() || dur <= 0.0 || scale == 0 {
        return None;
    }
    let ticks = (dur * (scale as f64) / 100.0).round();
    (ticks.is_finite() && ticks > 0.0 && ticks < u64::MAX as f64).then_some(ticks as u64)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{
        EBML_ID_CLUSTER, EBML_ID_DURATION, EBML_ID_HEADER, EBML_ID_INFO, EBML_ID_SEGMENT,
        EBML_ID_TIMESTAMP_SCALE, duration_100ns_reader,
    };

    fn parse(bytes: &[u8]) -> Option<u64> {
        let mut cur = Cursor::new(bytes);
        duration_100ns_reader(&mut cur, bytes.len() as u64)
    }

    fn iso_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn iso_box64(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + payload.len());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(&((16 + payload.len()) as u64).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut p = vec![0u8; 20];
        p[12..16].copy_from_slice(&timescale.to_be_bytes());
        p[16..20].copy_from_slice(&duration.to_be_bytes());
        iso_box(b"mvhd", &p)
    }

    fn mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
        let mut p = vec![0u8; 32];
        p[0] = 1;
        p[20..24].copy_from_slice(&timescale.to_be_bytes());
        p[24..32].copy_from_slice(&duration.to_be_bytes());
        iso_box(b"mvhd", &p)
    }

    fn ebml_elem(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let id_bytes = id.to_be_bytes();
        let start = id_bytes.iter().position(|&b| b != 0).unwrap_or(3);
        out.extend_from_slice(&id_bytes[start..]);
        let sz = payload.len() as u64;
        if sz < 0x7F {
            out.push((0x80 | sz) as u8);
        } else {
            out.push((0x40 | ((sz >> 8) & 0x3F)) as u8);
            out.push((sz & 0xFF) as u8);
        }
        out.extend_from_slice(payload);
        out
    }

    fn mkv_file(seg_children: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for c in seg_children {
            body.extend_from_slice(c);
        }
        let mut out = ebml_elem(EBML_ID_HEADER, &[0x42, 0x86, 0x81, 0x01]);
        out.extend_from_slice(&ebml_elem(EBML_ID_SEGMENT, &body));
        out
    }

    #[test]
    fn isobmff_v0_v1_trailing_moov_mehd_and_unknown_sentinels() {
        // v0: 90_000 / 1_000 = 90s
        let mut mp4 = iso_box(b"ftyp", b"isom\0\0\0\0");
        mp4.extend_from_slice(&iso_box(b"moov", &mvhd_v0(1_000, 90_000)));
        assert_eq!(parse(&mp4), Some(900_000_000));

        // v1 with 64-bit mdat before trailing moov: 5000s at 48 kHz
        let mut mov = iso_box(b"ftyp", b"qt  \0\0\0\0");
        mov.extend_from_slice(&iso_box64(b"mdat", &[0xAA; 64]));
        mov.extend_from_slice(&iso_box(b"moov", &mvhd_v1(48_000, 48_000 * 5_000)));
        assert_eq!(parse(&mov), Some(5_000 * 10_000_000));

        // Fragmented MP4: mvhd duration == 0 -> mvex/mehd v0 (12.5s at timescale 1000)
        let mut mehd_p = vec![0u8; 8];
        mehd_p[4..8].copy_from_slice(&12_500u32.to_be_bytes());
        let mut moov_p = mvhd_v0(1_000, 0);
        moov_p.extend_from_slice(&iso_box(b"mvex", &iso_box(b"mehd", &mehd_p)));
        let mut fmp4 = iso_box(b"ftyp", b"iso5\0\0\0\0");
        fmp4.extend_from_slice(&iso_box(b"moov", &moov_p));
        assert_eq!(parse(&fmp4), Some(125_000_000));

        // Unknown sentinel u32::MAX / u64::MAX -> None
        let mut unk = iso_box(b"ftyp", b"isom\0\0\0\0");
        unk.extend_from_slice(&iso_box(b"moov", &mvhd_v0(1_000, u32::MAX)));
        assert_eq!(parse(&unk), None);
        let mut unk64 = iso_box(b"ftyp", b"isom\0\0\0\0");
        unk64.extend_from_slice(&iso_box(b"moov", &mvhd_v1(1_000, u64::MAX)));
        assert_eq!(parse(&unk64), None);
    }

    #[test]
    fn matroska_f64_f32_custom_scale_and_cluster_bailout() {
        // f64 + custom TimestampScale (500_000 ns = 0.5 ms; duration 12_000.0 => 6.0s)
        let mut info = ebml_elem(EBML_ID_TIMESTAMP_SCALE, &500_000u32.to_be_bytes()[1..]);
        info.extend_from_slice(&ebml_elem(EBML_ID_DURATION, &12_000.0f64.to_be_bytes()));
        let mkv = mkv_file(&[ebml_elem(EBML_ID_INFO, &info)]);
        assert_eq!(parse(&mkv), Some(60_000_000));

        // f32 + default TimestampScale (1 ms; 3_500.0 => 3.5s)
        let webm = mkv_file(&[ebml_elem(
            EBML_ID_INFO,
            &ebml_elem(EBML_ID_DURATION, &3_500.0f32.to_be_bytes()),
        )]);
        assert_eq!(parse(&webm), Some(35_000_000));

        // Info placed after Cluster: bail immediately -> None (fallback to OS)
        let after_cluster = mkv_file(&[
            ebml_elem(EBML_ID_CLUSTER, &[0u8; 16]),
            ebml_elem(
                EBML_ID_INFO,
                &ebml_elem(EBML_ID_DURATION, &5_000.0f64.to_be_bytes()),
            ),
        ]);
        assert_eq!(parse(&after_cluster), None);
    }

    #[test]
    fn non_target_containers_and_corrupt_inputs_return_none() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[0u8; 64]), None);
        assert_eq!(parse(b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0"), None);
        assert_eq!(
            parse(b"fLaC\0\0\0\x220123456789012345678901234567890123"),
            None
        );
        // Zero-size box looping guard
        let mut loop_box = iso_box(b"ftyp", b"isom\0\0\0\0");
        loop_box.extend_from_slice(&[0, 0, 0, 0, b'f', b'r', b'e', b'e']);
        assert_eq!(parse(&loop_box), None);
        // Bad box size (< 8)
        let mut bad = iso_box(b"ftyp", b"isom\0\0\0\0");
        bad.extend_from_slice(&[0, 0, 0, 4, b'm', b'o', b'o', b'v']);
        assert_eq!(parse(&bad), None);
    }
}
