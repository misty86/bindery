//! What an input file is: exact length, tags, cover, chapters inside it
//! (from an M4B, or a .cue sheet next to an album image).

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

use lofty::picture::PictureType;
use lofty::prelude::*;
use serde::Serialize;

use crate::{cue, decode, mp4};

#[derive(Serialize, Clone, Debug)]
pub struct Marker {
    /// Seconds from the start of the file.
    pub start: f64,
    pub title: String,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Probe {
    pub path: String,
    pub name: String,
    pub rate: u32,
    pub channels: u32,
    pub frames: u64,
    pub duration: f64,
    /// kbit/s, as the container reports it.
    pub bitrate: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub composer: String,
    pub genre: String,
    pub year: String,
    pub comment: String,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub has_cover: bool,
    /// Chapters inside this file (M4B chapters, or a cue sheet for an album image).
    pub chapters: Vec<Marker>,
}

/// ID3 tags written by Russian-locale software are often cp1251 bytes
/// labelled Latin-1: "Ãëàâà" instead of "Глава". Re-decode those.
pub fn fix_cp1251(s: &str) -> String {
    let latin = s.chars().all(|c| (c as u32) < 0x100);
    let suspicious = s.chars().filter(|&c| (0xC0..=0xFF).contains(&(c as u32))).count();
    if !latin || suspicious == 0 || suspicious * 2 < s.chars().filter(|c| c.is_alphabetic()).count() {
        return s.to_string();
    }
    let bytes: Vec<u8> = s.chars().map(|c| c as u32 as u8).collect();
    encoding_rs::WINDOWS_1251.decode(&bytes).0.into_owned()
}

fn clean(s: Option<&str>) -> String {
    s.map(|v| fix_cp1251(v.trim_matches(char::from(0)).trim())).unwrap_or_default()
}

fn ext(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

pub fn probe(path: &Path) -> Result<Probe, String> {
    let shape = decode::shape(path)?;
    let mut p = Probe {
        path: path.to_string_lossy().into_owned(),
        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        rate: shape.rate,
        channels: shape.channels,
        frames: shape.frames,
        duration: shape.frames as f64 / shape.rate.max(1) as f64,
        ..Default::default()
    };
    if let Ok(tf) = lofty::read_from_path(path) {
        p.bitrate = tf.properties().audio_bitrate().unwrap_or(0);
        if let Some(tag) = tf.primary_tag().or_else(|| tf.first_tag()) {
            p.title = clean(tag.get_string(ItemKey::TrackTitle));
            p.artist = clean(tag.get_string(ItemKey::TrackArtist));
            p.album = clean(tag.get_string(ItemKey::AlbumTitle));
            p.album_artist = clean(tag.get_string(ItemKey::AlbumArtist));
            p.composer = clean(tag.get_string(ItemKey::Composer));
            p.genre = clean(tag.get_string(ItemKey::Genre));
            p.year = clean(tag.get_string(ItemKey::RecordingDate).or_else(|| tag.get_string(ItemKey::Year)));
            p.year = p.year.chars().take(4).collect();
            p.comment = clean(tag.get_string(ItemKey::Comment));
            p.track = tag.get_string(ItemKey::TrackNumber).and_then(|t| t.split('/').next()?.trim().parse().ok());
            p.disc = tag.get_string(ItemKey::DiscNumber).and_then(|t| t.split('/').next()?.trim().parse().ok());
        }
        p.has_cover = tf.tags().iter().any(|t| !t.pictures().is_empty());
    }
    if matches!(ext(path).as_str(), "m4b" | "m4a" | "mp4") {
        p.chapters = mp4::read_chapters(path).into_iter().map(|(start, title)| Marker { start, title }).collect();
    }
    if p.chapters.len() < 2 {
        if let Some(ch) = cue_chapters(path) {
            p.chapters = ch;
        }
    }
    // Drop a lone chapter at 0: it says nothing a file doesn't.
    if p.chapters.len() == 1 && p.chapters[0].start < 0.5 {
        p.chapters.clear();
    }
    Ok(p)
}

/// Chapters from a cue sheet in the same folder that describes this file.
fn cue_chapters(path: &Path) -> Option<Vec<Marker>> {
    let dir = path.parent()?;
    for e in fs::read_dir(dir).ok()?.flatten() {
        let cp = e.path();
        if ext(&cp) != "cue" {
            continue;
        }
        let Some(sheet) = cue::read(&cp) else { continue };
        for (i, name) in sheet.files.iter().enumerate() {
            if cue::resolve_file(dir, name).as_deref() != Some(path) {
                continue;
            }
            let ch: Vec<Marker> = sheet
                .tracks
                .iter()
                .filter(|t| t.file == i)
                .map(|t| Marker {
                    start: t.start_frames as f64 / 75.0,
                    title: t.title.clone().unwrap_or_else(|| format!("Глава {}", t.number)),
                })
                .collect();
            if ch.len() >= 2 {
                return Some(ch);
            }
        }
    }
    None
}

/// The embedded picture of an audio file (front cover preferred).
pub fn embedded_cover(path: &Path) -> Option<Vec<u8>> {
    let tf = lofty::read_from_path(path).ok()?;
    let pics: Vec<_> = tf.tags().iter().flat_map(|t| t.pictures()).collect();
    let pic = pics.iter().find(|p| p.pic_type() == PictureType::CoverFront).or(pics.first())?;
    Some(pic.data().to_vec())
}

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png"];

pub fn is_image(path: &Path) -> bool {
    IMAGE_EXTS.contains(&ext(path).as_str())
}

/// A cover image lying in a folder: cover/folder/front first, then the largest.
pub fn folder_cover(dir: &Path) -> Option<PathBuf> {
    let mut imgs: Vec<PathBuf> =
        fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_file() && is_image(p)).collect();
    let rank = |p: &PathBuf| {
        let stem = p.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        ["cover", "folder", "front", "обложка"].iter().position(|w| stem.contains(w)).unwrap_or(9)
    };
    imgs.sort_by_key(|p| (rank(p), std::cmp::Reverse(fs::metadata(p).map(|m| m.len()).unwrap_or(0))));
    imgs.into_iter().next()
}

/// "Глава 2" < "Глава 10": digit runs compare as numbers.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = a.peek().copied().filter(|c| c.is_ascii_digit()) {
                    na.push(c);
                    a.next();
                }
                let mut nb = String::new();
                while let Some(c) = b.peek().copied().filter(|c| c.is_ascii_digit()) {
                    nb.push(c);
                    b.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then(ta.cmp(tb)).then(na.len().cmp(&nb.len()));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                a.next();
                b.next();
            }
        }
    }
}

/// Audio files among dropped paths: folders are walked recursively, a .cue
/// brings in the files it names. Each folder's files in natural order.
pub fn expand(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let push = |p: PathBuf, out: &mut Vec<PathBuf>| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for p in paths {
        if p.is_dir() {
            let mut found: Vec<PathBuf> = walk(p);
            found.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
            for f in found {
                push(f, &mut out);
            }
        } else if ext(p) == "cue" {
            if let (Some(sheet), Some(dir)) = (cue::read(p), p.parent()) {
                for name in &sheet.files {
                    if let Some(f) = cue::resolve_file(dir, name) {
                        push(f, &mut out);
                    }
                }
            }
        } else if decode::is_audio(p) {
            push(p.clone(), &mut out);
        }
    }
    out
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else if decode::is_audio(&p) {
            out.push(p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec!["10.mp3", "2.mp3", "1.mp3", "Глава 11", "Глава 9"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["1.mp3", "2.mp3", "10.mp3", "Глава 9", "Глава 11"]);
    }

    #[test]
    fn cp1251_mojibake() {
        let (bytes, _, _) = encoding_rs::WINDOWS_1251.encode("Глава первая");
        let mojibake: String = bytes.iter().map(|&b| b as char).collect();
        assert_eq!(fix_cp1251(&mojibake), "Глава первая");
        assert_eq!(fix_cp1251("Café"), "Café");
        assert_eq!(fix_cp1251("Chapter 1"), "Chapter 1");
    }
}
