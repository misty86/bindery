//! The `bindery:` protocol the webview loads from:
//!   /audio/<path>   a source file, with Range support (the player)
//!   /cover/<path>   an image file, or the picture embedded in an audio file
//! Only files the user added (or picked as covers) are served.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use tauri::http::{header, Request, Response, StatusCode};
use tauri::{AppHandle, Manager};

use crate::{probe, AppState};

/// Largest piece of a file sent per range request.
const CHUNK: u64 = 4 << 20;

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mime(path: &Path) -> &'static str {
    match path.extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref() {
        Some("mp3") => "audio/mpeg",
        Some("m4a" | "m4b" | "mp4" | "aac") => "audio/mp4",
        Some("flac") => "audio/flac",
        Some("wav") => "audio/wav",
        Some("ogg" | "oga") => "audio/ogg",
        Some("aif" | "aiff") => "audio/aiff",
        _ => "application/octet-stream",
    }
}

fn image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else if bytes.starts_with(b"RIFF") {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

fn reply(status: StatusCode, ctype: &str, body: Vec<u8>) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .unwrap()
}

fn not_found(msg: &str) -> Response<Vec<u8>> {
    reply(StatusCode::NOT_FOUND, "text/plain; charset=utf-8", msg.as_bytes().to_vec())
}

/// A byte range of a file: 206 when asked for a range, else 200 with all of it.
fn ranged(path: &Path, ctype: &str, range: Option<&str>) -> Response<Vec<u8>> {
    let Ok(mut f) = File::open(path) else { return not_found("нет файла") };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let parsed = range.and_then(|r| r.strip_prefix("bytes=")).and_then(|r| {
        let (a, b) = r.split_once('-')?;
        let start: u64 = if a.is_empty() { len.saturating_sub(b.parse().ok()?) } else { a.parse().ok()? };
        let end: u64 = if a.is_empty() || b.is_empty() { len.saturating_sub(1) } else { b.parse::<u64>().ok()?.min(len - 1) };
        Some((start, end))
    });
    let (start, end) = match parsed {
        Some(r) => r,
        // No range: answer with the first chunk as a range, so the player can seek.
        None => (0, len.saturating_sub(1)),
    };
    if len == 0 || start > end || start >= len {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .body(Vec::new())
            .unwrap();
    }
    let end = end.min(start + CHUNK - 1);
    let mut body = vec![0u8; (end - start + 1) as usize];
    if f.seek(SeekFrom::Start(start)).is_err() || f.read_exact(&mut body).is_err() {
        return not_found("ошибка чтения");
    }
    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
        .body(body)
        .unwrap()
}

pub fn handle(app: &AppHandle, req: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let state = app.state::<AppState>();
    let Some((op, rest)) = req.uri().path().trim_start_matches('/').split_once('/') else {
        return not_found("bad url");
    };
    let path = PathBuf::from(pct_decode(rest));
    if !state.allowed(&path) || !path.is_file() {
        return not_found("нет файла");
    }
    match op {
        "audio" => {
            let range = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok());
            ranged(&path, mime(&path), range)
        }
        "cover" => {
            let bytes = if probe::is_image(&path) { std::fs::read(&path).ok() } else { probe::embedded_cover(&path) };
            match bytes {
                Some(b) => {
                    let m = image_mime(&b);
                    reply(StatusCode::OK, m, b)
                }
                None => not_found("нет обложки"),
            }
        }
        _ => not_found("bad url"),
    }
}
