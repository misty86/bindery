//! CUE sheet parsing: which tracks live where inside an album image.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct CueTrack {
    pub number: u32,
    pub title: Option<String>,
    pub performer: Option<String>,
    /// Index into `Cue::files`.
    pub file: usize,
    /// INDEX 01 position in CD frames (1/75 s).
    pub start_frames: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Cue {
    pub performer: Option<String>,
    pub title: Option<String>,
    pub date: Option<String>,
    pub genre: Option<String>,
    pub disc: Option<String>,
    /// FILE entries as written in the sheet.
    pub files: Vec<String>,
    pub tracks: Vec<CueTrack>,
}

/// UTF-8 (with or without BOM), else Windows-1251, the usual encoding of
/// cue sheets ripped on Russian-locale Windows.
fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::WINDOWS_1251.decode(bytes).0.into_owned(),
    }
}

/// `"quoted value"` or bare rest of line.
fn value(rest: &str) -> String {
    let rest = rest.trim();
    if let Some(inner) = rest.strip_prefix('"') {
        match inner.rfind('"') {
            Some(end) => inner[..end].to_string(),
            None => inner.to_string(),
        }
    } else {
        rest.to_string()
    }
}

/// FILE "name.flac" WAVE  ->  name.flac (the type word is dropped).
fn file_value(rest: &str) -> String {
    let rest = rest.trim();
    if rest.starts_with('"') {
        return value(rest);
    }
    match rest.rsplit_once(char::is_whitespace) {
        Some((name, _ty)) => name.trim().to_string(),
        None => rest.to_string(),
    }
}

fn parse_msf(s: &str) -> Option<u64> {
    let mut it = s.trim().split(':').map(|p| p.trim().parse::<u64>());
    let (m, sec, f) = (it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?);
    Some((m * 60 + sec) * 75 + f)
}

pub fn parse(text: &str) -> Cue {
    let mut cue = Cue::default();
    let mut cur: Option<CueTrack> = None;
    for line in text.lines() {
        let line = line.trim();
        let (cmd, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        match cmd.to_ascii_uppercase().as_str() {
            "FILE" => cue.files.push(file_value(rest)),
            "TRACK" => {
                if let Some(t) = cur.take() {
                    cue.tracks.push(t);
                }
                let number = rest.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0);
                cur = Some(CueTrack { number, file: cue.files.len().saturating_sub(1), ..Default::default() });
            }
            "INDEX" => {
                let mut parts = rest.split_whitespace();
                if let (Some("01"), Some(pos)) = (parts.next(), parts.next()) {
                    if let (Some(t), Some(f)) = (cur.as_mut(), parse_msf(pos)) {
                        t.start_frames = f;
                    }
                }
            }
            "TITLE" => match cur.as_mut() {
                Some(t) => t.title = Some(value(rest)),
                None => cue.title = Some(value(rest)),
            },
            "PERFORMER" => match cur.as_mut() {
                Some(t) => t.performer = Some(value(rest)),
                None => cue.performer = Some(value(rest)),
            },
            "REM" if cur.is_none() => {
                let (key, v) = rest.trim().split_once(char::is_whitespace).unwrap_or((rest, ""));
                match key.to_ascii_uppercase().as_str() {
                    "DATE" => cue.date = Some(value(v)),
                    "GENRE" => cue.genre = Some(value(v)),
                    "DISCNUMBER" => cue.disc = Some(value(v)),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if let Some(t) = cur.take() {
        cue.tracks.push(t);
    }
    cue.tracks.retain(|t| !cue.files.is_empty() && t.file < cue.files.len());
    cue
}

pub fn read(path: &Path) -> Option<Cue> {
    fs::read(path).ok().map(|b| parse(&decode_text(&b)))
}

pub const IMAGE_EXTS: &[&str] = &["flac", "ape", "wv", "wav", "m4a", "m4b", "mp3", "aif", "aiff", "tta", "ogg"];

/// The actual file a FILE entry points to. Rippers often write `album.wav`
/// even though the image was later compressed to `album.flac`.
/// Returned paths use the on-disk spelling, so they compare equal to scan results.
pub fn resolve_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let files: Vec<PathBuf> = fs::read_dir(dir).ok()?.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_file()).collect();
    let lower = |p: &Path| p.file_name().map(|s| s.to_string_lossy().to_lowercase());
    let wanted = Path::new(name).file_name()?.to_string_lossy().to_lowercase();
    if let Some(p) = files.iter().find(|p| lower(p).as_deref() == Some(wanted.as_str())) {
        return Some(p.clone());
    }
    let stem = Path::new(name).file_stem()?.to_string_lossy().to_lowercase();
    files.into_iter().find(|p| {
        p.file_stem().map(|s| s.to_string_lossy().to_lowercase()) == Some(stem.clone())
            && p.extension()
                .map(|e| IMAGE_EXTS.contains(&e.to_string_lossy().to_lowercase().as_str()))
                .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHEET: &str = "REM GENRE Rock\r\nREM DATE 1979\r\nPERFORMER \"AC/DC\"\r\nTITLE \"Highway To Hell\"\r\n\
FILE \"Highway To Hell.wav\" WAVE\r\n  TRACK 01 AUDIO\r\n    TITLE \"Highway To Hell\"\r\n    INDEX 01 00:00:00\r\n\
  TRACK 02 AUDIO\r\n    TITLE \"Girls Got Rhythm\"\r\n    INDEX 00 03:26:50\r\n    INDEX 01 03:28:10\r\n";

    #[test]
    fn parses_sheet() {
        let cue = parse(SHEET);
        assert_eq!(cue.performer.as_deref(), Some("AC/DC"));
        assert_eq!(cue.title.as_deref(), Some("Highway To Hell"));
        assert_eq!(cue.date.as_deref(), Some("1979"));
        assert_eq!(cue.files, vec!["Highway To Hell.wav"]);
        assert_eq!(cue.tracks.len(), 2);
        assert_eq!(cue.tracks[1].title.as_deref(), Some("Girls Got Rhythm"));
        assert_eq!(cue.tracks[1].start_frames, (3 * 60 + 28) * 75 + 10);
    }

    #[test]
    fn decodes_cp1251() {
        let (bytes, _, _) = encoding_rs::WINDOWS_1251.encode("TITLE \"Кино\"");
        assert_eq!(parse(&decode_text(&bytes)).title.as_deref(), Some("Кино"));
    }
}
