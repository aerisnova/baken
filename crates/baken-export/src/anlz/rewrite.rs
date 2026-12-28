//! Turn a local analysis file into the one that goes on the stick.

use super::cues::{self, Kind};
use super::pssi;
use super::section::AnlzFile;
use crate::collection::Cue;
use anyhow::{Context, Result};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Dat,
    Ext,
    TwoEx,
}

impl FileKind {
    pub const ALL: [FileKind; 3] = [FileKind::Dat, FileKind::Ext, FileKind::TwoEx];
    pub fn extension(self) -> &'static str {
        match self {
            FileKind::Dat => "DAT",
            FileKind::Ext => "EXT",
            FileKind::TwoEx => "2EX",
        }
    }
}

/// Path, cues and `PSSI` mask as rekordbox applies them at export time.
pub fn prepare(file: &mut AnlzFile, kind: FileKind, usb_path: &str, cues_xml: &[Cue], bpm: f64) {
    file.set_path(usb_path);
    match kind {
        FileKind::Dat => cues::splice(file, Kind::Dat, cues_xml, bpm),
        FileKind::Ext => {
            cues::splice(file, Kind::Ext, cues_xml, bpm);
            if let Some(s) = file.find_mut(b"PSSI") {
                if pssi::is_plain(&s.bytes) {
                    pssi::toggle_mask(&mut s.bytes);
                }
            }
        }
        FileKind::TwoEx => {}
    }
}

/// Move an analysis `seconds` later, for a `--cdjsafe` MP3 that plays that
/// much later than the source the analysis is of (issue #374): every beat of
/// `PQTZ`, and the scrolling waveforms (`PWV3`, `PWV5`, `PWV7`, 150 columns a
/// second) by whole columns of rekordbox's silence in front. The cues move
/// with the track they are made from, and `PSSI` counts in beats. `PQT2`
/// repeats beat times in a form not decoded, so it goes back to the empty
/// one rekordbox also writes. The previews span the whole track, where 51 ms
/// is a fraction of a column.
pub fn delay(file: &mut AnlzFile, kind: FileKind, seconds: f64) {
    if seconds <= 0.0 {
        return;
    }
    let columns = (seconds * 150.0).round() as usize;
    match kind {
        FileKind::Dat => {
            let ms = (seconds * 1000.0).round() as u32;
            if let Some(s) = file.find_mut(b"PQTZ") {
                let beats = s.bytes.get_mut(24..).unwrap_or_default();
                for beat in beats.as_chunks_mut::<8>().0 {
                    let time = u32::from_be_bytes([beat[4], beat[5], beat[6], beat[7]]);
                    beat[4..8].copy_from_slice(&time.saturating_add(ms).to_be_bytes());
                }
            }
        }
        FileKind::Ext => {
            if let Some(s) = file.find_mut(b"PQT2") {
                *s = super::generate::pqt2_empty();
            }
            pad_front(file, b"PWV3", &[0xE0], columns);
            pad_front(file, b"PWV5", &[0xFF, 0x80], columns);
        }
        FileKind::TwoEx => pad_front(file, b"PWV7", &[0, 0, 0], columns),
    }
}

/// Put `columns` silent entries before those of the waveform section `tag`,
/// whose 24-byte header gives the entry size at 12 and the count at 16.
fn pad_front(file: &mut AnlzFile, tag: &[u8; 4], silent: &[u8], columns: usize) {
    let Some(s) = file.find_mut(tag) else {
        return;
    };
    let word = |at: usize| {
        s.bytes
            .get(at..at + 4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
    };
    let (Some(size), Some(count)) = (word(12), word(16)) else {
        return;
    };
    if size as usize != silent.len() || columns == 0 {
        return;
    }
    let mut payload = Vec::with_capacity(s.bytes.len() - 12 + columns * silent.len());
    payload.extend_from_slice(&size.to_be_bytes());
    payload.extend_from_slice(&(count + columns as u32).to_be_bytes());
    payload.extend_from_slice(&s.bytes[20..24]);
    payload.extend(silent.repeat(columns));
    payload.extend_from_slice(&s.bytes[24..]);
    *s = super::section::section(tag, 0x18, &payload);
}

/// `PVBR` for a CBR MP3: 400 zero entries and a trailer of audio frames x 1152.
pub fn set_cbr_pvbr(file: &mut AnlzFile, audio_frames: u32) {
    if let Some(s) = file.find_mut(b"PVBR") {
        if s.bytes.len() == 1620 {
            s.bytes[16..1616].fill(0);
            s.bytes[1616..1620].copy_from_slice(&audio_frames.wrapping_mul(1152).to_be_bytes());
        }
    }
}

/// The MPEG audio frames of an MP3.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Mp3Audio {
    pub frames: u32,
    /// Bytes of those frames, tags excluded.
    pub bytes: u64,
    pub sample_rate: u32,
    /// The Xing/Info header counts exactly these frames and the last one ends
    /// inside the file. A copy cut short (an interrupted export) has fewer;
    /// a file without such a header is never complete.
    pub complete: bool,
}

impl Mp3Audio {
    /// Average bitrate of the audio frames in kbps: the nominal rate for CBR,
    /// which is what rekordbox writes, however large the tags are.
    pub fn kbps(&self) -> Option<u32> {
        if self.frames == 0 || self.sample_rate == 0 {
            return None;
        }
        let secs = self.frames as f64 * 1152.0 / self.sample_rate as f64;
        Some((self.bytes as f64 * 8.0 / secs / 1000.0).round() as u32)
    }
}

/// How far past a damaged spot the next frame is looked for.
const RESYNC: usize = 64 * 1024;

/// A file read through a window that moves with the reads. A DJ mix as an MP3
/// is 200 MB and several workers scan one each, so the file is never held
/// whole; it is not mapped either, since a drive unplugged during an export
/// would then end the process instead of failing the track.
struct Scan {
    file: std::fs::File,
    len: usize,
    start: usize,
    window: Vec<u8>,
}

impl Scan {
    const WINDOW: usize = 256 * 1024;
    /// Kept in front of a read, because the search for the next frame looks
    /// one frame ahead and comes back.
    const BEHIND: usize = 4096;

    fn open(path: &Path) -> std::io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len() as usize;
        Ok(Self {
            file,
            len,
            start: 0,
            window: Vec::new(),
        })
    }

    /// `n` bytes at `at`, or `None` when the file ends before them.
    fn get(&mut self, at: usize, n: usize) -> std::io::Result<Option<&[u8]>> {
        use std::io::{Read, Seek, SeekFrom};
        let Some(end) = at.checked_add(n).filter(|&end| end <= self.len) else {
            return Ok(None);
        };
        if at < self.start || end > self.start + self.window.len() {
            self.start = at.saturating_sub(Self::BEHIND);
            let size = Self::WINDOW
                .max(end - self.start)
                .min(self.len - self.start);
            self.window.resize(size, 0);
            self.file.seek(SeekFrom::Start(self.start as u64))?;
            if let Err(e) = self.file.read_exact(&mut self.window) {
                self.window.clear();
                return Err(e);
            }
        }
        Ok(Some(&self.window[at - self.start..end - self.start]))
    }
}

/// Length and sample rate of the MPEG-1 Layer III frame at `at`, if one
/// starts there.
fn frame_at(data: &mut Scan, at: usize) -> std::io::Result<Option<(usize, u32)>> {
    const BITRATES: [u32; 16] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
    ];
    const RATES: [u32; 4] = [44100, 48000, 32000, 0];
    let Some(h) = data.get(at, 4)? else {
        return Ok(None);
    };
    let sync = h[0] == 0xff && (h[1] & 0xe0) == 0xe0;
    let mpeg1_layer3 = (h[1] & 0x18) == 0x18 && (h[1] & 0x06) == 0x02;
    let bitrate = BITRATES[(h[2] >> 4) as usize];
    let rate = RATES[((h[2] >> 2) & 3) as usize];
    Ok(
        (sync && mpeg1_layer3 && bitrate != 0 && rate != 0).then(|| {
            let len = 144 * bitrate * 1000 / rate + ((h[2] >> 1) & 1) as u32;
            (len as usize, rate)
        }),
    )
}

/// Walk the MPEG audio frames of an MP3, skipping the ID3v2 tag and a
/// Xing/Info header frame the way rekordbox does for its `PVBR` trailer.
/// Only MPEG-1 Layer III is walked: an MPEG-2 file (22.05 or 24 kHz) counts
/// no frames, since no rekordbox analysis of one has been seen to say what
/// its trailer holds.
pub fn mp3_audio(path: &Path) -> Result<Mp3Audio> {
    scan_mp3(path).with_context(|| format!("reading {}", path.display()))
}

fn scan_mp3(path: &Path) -> std::io::Result<Mp3Audio> {
    let mut data = Scan::open(path)?;
    let end = data.len;
    let mut pos = 0usize;
    let tag = data.get(0, 10)?.filter(|h| h.starts_with(b"ID3"));
    if let Some(data) = tag.filter(|_| end > 10) {
        let size = ((data[6] as usize & 0x7f) << 21)
            | ((data[7] as usize & 0x7f) << 14)
            | ((data[8] as usize & 0x7f) << 7)
            | (data[9] as usize & 0x7f);
        pos = 10 + size;
    }
    let mut audio = Mp3Audio::default();
    let mut first = true;
    let mut header_frames = None;
    while pos + 4 <= end {
        let Some((len, rate)) = frame_at(&mut data, pos)? else {
            if audio.frames == 0 {
                pos += 1; // junk before the first frame
                continue;
            }
            // Junk between frames (a damaged or spliced file): go on at the
            // next frame of the same rate that is itself followed by a frame
            // or ends the file, so that a sync pattern inside a trailing tag
            // is not counted. Without this the count stopped here and the
            // `PVBR` trailer came out short (issue #333).
            let mut next = None;
            for at in pos + 1..end.min(pos + RESYNC) {
                if let Some((len, rate)) = frame_at(&mut data, at)? {
                    if rate == audio.sample_rate
                        && (at + len == end || frame_at(&mut data, at + len)?.is_some())
                    {
                        next = Some(at);
                        break;
                    }
                }
            }
            match next {
                Some(at) => {
                    pos = at;
                    continue;
                }
                None => break,
            }
        };
        if first {
            first = false;
            let body = data.get(pos, len.min(end - pos))?.unwrap_or_default();
            if let Some(at) = body.windows(4).position(|w| w == b"Xing" || w == b"Info") {
                header_frames = xing_frames(&body[at..]);
                pos += len;
                continue;
            }
        }
        audio.frames += 1;
        audio.bytes += len as u64;
        audio.sample_rate = rate;
        pos += len;
    }
    // ffmpeg's count leaves the Info frame out, like the walk above
    audio.complete = pos <= end && audio.frames > 0 && header_frames == Some(audio.frames);
    Ok(audio)
}

/// The frame count of a Xing/Info header (`tag` starts at its name), when its
/// flags say it carries one.
fn xing_frames(tag: &[u8]) -> Option<u32> {
    let flags = u32::from_be_bytes(tag.get(4..8)?.try_into().ok()?);
    if flags & 1 == 0 {
        return None;
    }
    Some(u32::from_be_bytes(tag.get(8..12)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anlz::section::section;

    /// The window gives the bytes of the file wherever a read falls, forward,
    /// back and over its edges, and nothing past the end.
    #[test]
    fn a_scan_reads_what_the_file_holds() {
        let data: Vec<u8> = (0..Scan::WINDOW * 2 + 777)
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        let path = std::env::temp_dir().join(format!("baken-scan-{}", std::process::id()));
        std::fs::write(&path, &data).unwrap();
        let mut scan = Scan::open(&path).unwrap();
        let edges = [0, Scan::BEHIND, Scan::WINDOW, 2 * Scan::WINDOW, data.len()];
        for edge in edges.into_iter().chain(edges.into_iter().rev()) {
            for at in edge.saturating_sub(5)..edge + 5 {
                for n in [0, 1, 4, 1441, Scan::WINDOW + 9] {
                    let held = data.get(at..at + n);
                    assert_eq!(scan.get(at, n).unwrap(), held, "{n} bytes at {at}");
                }
            }
        }
        assert!(scan.window.len() <= Scan::WINDOW + Scan::BEHIND + 9);
        std::fs::remove_file(&path).unwrap();
    }

    /// Issue #374: 51 ms later is 51 ms on every beat and 8 columns of
    /// silence before the scrolling waveforms.
    #[test]
    fn delay_moves_the_grid_and_the_scrolling_waveforms() {
        let detail = |tag: &[u8; 4], size: u32, data: &[u8]| {
            let mut p = size.to_be_bytes().to_vec();
            p.extend((data.len() as u32 / size).to_be_bytes());
            p.extend(0x0096_0000u32.to_be_bytes());
            p.extend_from_slice(data);
            section(tag, 0x18, &p)
        };
        let mut pqtz = vec![0u8; 12];
        pqtz[8..12].copy_from_slice(&2u32.to_be_bytes());
        for (n, time) in [(1u16, 25u32), (2, 525)] {
            pqtz.extend(n.to_be_bytes());
            pqtz.extend(12000u16.to_be_bytes());
            pqtz.extend(time.to_be_bytes());
        }
        let file = |sections| AnlzFile {
            header_tail: [0; 16],
            sections,
        };
        let shift = 2257.0 / 44100.0;

        let mut dat = file(vec![section(b"PQTZ", 0x18, &pqtz)]);
        delay(&mut dat, FileKind::Dat, shift);
        let beats = &dat.find(b"PQTZ").unwrap().bytes[24..];
        assert_eq!(&beats[4..8], &76u32.to_be_bytes());
        assert_eq!(&beats[12..16], &576u32.to_be_bytes());
        assert_eq!(&beats[..4], &[0, 1, 0x2e, 0xe0], "number and tempo stay");

        let mut ext = file(vec![
            detail(b"PWV3", 1, &[0x21, 0x22]),
            section(b"PQT2", 0x38, &[7; 60]),
            detail(b"PWV5", 2, &[1, 2, 3, 4]),
        ]);
        delay(&mut ext, FileKind::Ext, shift);
        let pwv3 = &ext.find(b"PWV3").unwrap().bytes;
        assert_eq!(&pwv3[16..20], &10u32.to_be_bytes());
        assert_eq!(&pwv3[24..], &[[0xE0; 8].as_slice(), &[0x21, 0x22]].concat());
        assert_eq!(
            pwv3.len(),
            u32::from_be_bytes(pwv3[8..12].try_into().unwrap()) as usize
        );
        let pwv5 = &ext.find(b"PWV5").unwrap().bytes;
        assert_eq!(&pwv5[16..20], &10u32.to_be_bytes());
        assert_eq!(&pwv5[24..28], &[0xFF, 0x80, 0xFF, 0x80]);
        assert_eq!(&pwv5[40..], &[1, 2, 3, 4]);
        assert_eq!(
            ext.find(b"PQT2"),
            Some(&crate::anlz::generate::pqt2_empty())
        );

        let mut two = file(vec![detail(b"PWV7", 3, &[9, 9, 9])]);
        delay(&mut two, FileKind::TwoEx, shift);
        let pwv7 = &two.find(b"PWV7").unwrap().bytes;
        assert_eq!(&pwv7[16..20], &9u32.to_be_bytes());
        assert_eq!(&pwv7[24 + 24..], &[9, 9, 9]);

        let mut same = file(vec![detail(b"PWV3", 1, &[0x21])]);
        let before = same.clone();
        delay(&mut same, FileKind::Ext, 0.0);
        assert_eq!(same, before);
    }

    #[test]
    fn mp3_audio_excludes_tags_and_the_info_frame() {
        let frame = |padding: bool| {
            let mut f = vec![0u8; 1044 + padding as usize];
            f[..4].copy_from_slice(&[0xff, 0xfb, 0xe0 | ((padding as u8) << 1), 0]);
            f
        };
        let tag_size = 200_000usize; // an embedded cover
        let mut data = b"ID3\x03\x00\x00".to_vec();
        data.extend((0..4).rev().map(|i| ((tag_size >> (7 * i)) & 0x7f) as u8));
        data.resize(10 + tag_size, 0);
        let mut info = frame(false);
        info[36..40].copy_from_slice(b"Info");
        info[40..44].copy_from_slice(&1u32.to_be_bytes()); // frame count present
        info[44..48].copy_from_slice(&1000u32.to_be_bytes());
        data.extend(info);
        for i in 0..1000 {
            data.extend(frame(i % 9 != 0));
        }
        let path = std::env::temp_dir().join(format!("baken-mp3-audio-{}.mp3", std::process::id()));
        let walk = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            mp3_audio(&path).unwrap()
        };
        let audio = walk(&data);
        assert_eq!(audio.frames, 1000);
        assert_eq!(audio.sample_rate, 44100);
        assert_eq!(audio.kbps(), Some(320));
        assert!(audio.complete);
        assert_eq!(Mp3Audio::default().kbps(), None);

        // cut short, also inside the last frame
        let cut = walk(&data[..data.len() / 3]);
        assert!(cut.frames < 1000 && !cut.complete);
        let cut = walk(&data[..data.len() - 10]);
        assert!(cut.frames == 1000 && !cut.complete);
        // a header that does not count these frames, and none at all
        let at = 10 + tag_size + 44;
        let mut other = data.clone();
        other[at..at + 4].copy_from_slice(&999u32.to_be_bytes());
        assert!(!walk(&other).complete);
        other[at - 4..at].fill(0);
        assert!(!walk(&other).complete);

        // junk between two frames is stepped over (issue #333), and a tag
        // after the last frame is not taken for more audio
        let middle = 10
            + tag_size
            + 1044
            + (0..500)
                .map(|i| 1044 + (i % 9 != 0) as usize)
                .sum::<usize>();
        let mut spliced = data.clone();
        spliced.splice(middle..middle, [0x55u8; 37]);
        assert_eq!(walk(&spliced).frames, 1000);
        let mut tagged = data.clone();
        tagged.extend_from_slice(b"TAG");
        tagged.extend_from_slice(&[0xff, 0xfb, 0xe0, 0]);
        tagged.resize(tagged.len() + 121, b' ');
        let tagged = walk(&tagged);
        assert!(tagged.frames == 1000 && tagged.complete);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cbr_trailer() {
        let mut f = AnlzFile {
            header_tail: [0; 16],
            sections: vec![super::super::section::section(b"PVBR", 0x10, &[7u8; 1608])],
        };
        set_cbr_pvbr(&mut f, 19698);
        let s = f.find(b"PVBR").unwrap();
        assert!(s.bytes[16..1616].iter().all(|&b| b == 0));
        assert_eq!(&s.bytes[1616..], &22692096u32.to_be_bytes());
    }
}
