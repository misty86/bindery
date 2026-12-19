//! Convert a folder from the command line (for testing and benchmarks):
//!   cargo run --release --example cli -- <folder or files...> <out.m4b> [lc|he|he2] [kbps]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use bindery_lib::aac::Profile;
use bindery_lib::convert::{self, Book, ChapterSpec, Control, Meta, Quality, Split};
use bindery_lib::probe;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut inputs = Vec::new();
    let mut out = None;
    let mut profile = Profile::Lc;
    let mut kbps = 64;
    let mut split = Split { mode: "none".into(), hours: 0.0 };
    for a in &args {
        match a.as_str() {
            "lc" => profile = Profile::Lc,
            "he" => profile = Profile::He,
            "he2" => profile = Profile::He2,
            s if s.starts_with("split=") => split = Split { mode: "hours".into(), hours: s[6..].parse().unwrap() },
            s if s.parse::<u32>().is_ok() => kbps = s.parse().unwrap(),
            s if s.ends_with(".m4b") && !PathBuf::from(s).exists() => out = Some(s.to_string()),
            s => inputs.push(PathBuf::from(s)),
        }
    }
    let t = Instant::now();
    let files: Vec<Arc<_>> = probe::expand(&inputs).iter().map(|p| Arc::new(probe::probe(p).unwrap())).collect();
    let dur: f64 = files.iter().map(|f| f.duration).sum();
    println!("probe: {} files, {:.0} s of audio, {:?}", files.len(), dur, t.elapsed());
    let mut chapters = Vec::new();
    for (i, f) in files.iter().enumerate() {
        if f.chapters.is_empty() {
            chapters.push(ChapterSpec { file: i, offset: 0.0, title: f.title.clone() });
        }
        for c in &f.chapters {
            chapters.push(ChapterSpec { file: i, offset: c.start, title: c.title.clone() });
        }
    }
    let f0 = &files[0];
    let book = Book {
        files: files.iter().map(|f| f.path.clone()).collect(),
        chapters,
        meta: Meta { title: f0.album.clone(), author: f0.artist.clone(), ..Default::default() },
        cover: files.iter().find(|f| f.has_cover).map(|f| f.path.clone()),
        quality: Quality { profile, vbr: None, bitrate: kbps, rate: 0, channels: 0 },
        split,
        output: out.expect("output .m4b path"),
    };
    let ctl = Control::default();
    let t = Instant::now();
    let written = convert::run(&book, files, &ctl).unwrap();
    let secs = t.elapsed().as_secs_f64();
    println!("encode: {:.1} s, x{:.0} realtime, {} threads", secs, dur / secs, rayon::current_num_threads());
    for w in written {
        println!("  {} ({} MB)", w.display(), std::fs::metadata(&w).unwrap().len() / 1_000_000);
    }
}
