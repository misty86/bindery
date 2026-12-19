//! A book → one or more M4B files.
//!
//! The whole book is one timeline at the output rate. Each output file
//! (part) is cut into segments on AAC frame boundaries, and every segment is
//! encoded on its own thread. A segment's encoder starts a few frames early
//! (warm-up) and those frames are dropped, so the frames that are kept were
//! encoded with the real audio before them and the joins are seamless, no
//! matter where segments fall, even in the middle of a single long file.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::aac::{self, Encoder, Profile, Settings};
use crate::decode::Reader;
use crate::mp4;
use crate::probe::{self, Probe};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Quality {
    pub profile: Profile,
    /// VBR mode 1..=5, or None for CBR at `bitrate`.
    pub vbr: Option<u8>,
    /// kbit/s.
    pub bitrate: u32,
    /// 0: as the source.
    pub rate: u32,
    /// 0: as the source.
    pub channels: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Split {
    /// "none", "hours" or "chapters".
    pub mode: String,
    pub hours: f64,
}

#[derive(Deserialize, Clone, Debug)]
pub struct ChapterSpec {
    pub file: usize,
    /// Seconds into that file.
    pub offset: f64,
    pub title: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Meta {
    pub title: String,
    pub author: String,
    pub narrator: String,
    pub series: String,
    pub number: String,
    pub genre: String,
    pub year: String,
    pub comment: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Book {
    pub files: Vec<String>,
    pub chapters: Vec<ChapterSpec>,
    pub meta: Meta,
    /// An image file, or an audio file whose embedded picture to use.
    pub cover: Option<String>,
    pub quality: Quality,
    pub split: Split,
    /// Full path of the .m4b (parts get " - Часть NN" added).
    pub output: String,
}

pub const CANCELLED: &str = "Отменено";

/// Pause / cancel / progress shared between the queue and the workers.
#[derive(Default)]
pub struct Control {
    paused: Mutex<bool>,
    cv: Condvar,
    cancel: AtomicBool,
    /// Input samples fed to encoders so far, and how many there will be.
    pub done: AtomicU64,
    pub total: AtomicU64,
}

impl Control {
    pub fn set_paused(&self, p: bool) {
        *self.paused.lock().unwrap() = p;
        self.cv.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        *self.paused.lock().unwrap()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }

    fn checkpoint(&self) -> Result<(), String> {
        let mut p = self.paused.lock().unwrap();
        while *p && !self.cancel.load(Ordering::Relaxed) {
            p = self.cv.wait(p).unwrap();
        }
        if self.cancel.load(Ordering::Relaxed) {
            Err(CANCELLED.into())
        } else {
            Ok(())
        }
    }
}

/// Output rate and channel count for these sources and settings.
pub fn target(files: &[Arc<Probe>], q: &Quality) -> (u32, u32) {
    let src_rate = files.iter().map(|f| f.rate).max().unwrap_or(44100);
    let rate = aac::fit_rate(if q.rate > 0 { q.rate } else { src_rate });
    let src_ch = files.iter().map(|f| f.channels).max().unwrap_or(2).clamp(1, 2);
    let mut ch = if q.channels > 0 { q.channels.clamp(1, 2) } else { src_ch };
    if q.profile == Profile::He2 {
        ch = 2; // parametric stereo needs a stereo input
    }
    (rate, ch)
}

pub fn settings(files: &[Arc<Probe>], q: &Quality) -> Settings {
    let (rate, channels) = target(files, q);
    Settings { profile: q.profile, bitrate: q.bitrate * 1000, vbr: q.vbr, rate, channels }
}

/// Book-global positions (output samples) of each file's start, and lengths.
fn layout(files: &[Arc<Probe>], rate: u32) -> (Vec<u64>, Vec<u64>) {
    let lens: Vec<u64> = files.iter().map(|f| (f.frames as u128 * rate as u128 / f.rate.max(1) as u128) as u64).collect();
    let mut starts = Vec::with_capacity(lens.len());
    let mut acc = 0;
    for l in &lens {
        starts.push(acc);
        acc += l;
    }
    (starts, lens)
}

/// Chapters as (book-global sample, title), ascending, the first at 0.
fn chapter_points(book: &Book, starts: &[u64], lens: &[u64], rate: u32) -> Vec<(u64, String)> {
    let mut pts: Vec<(u64, String)> = book
        .chapters
        .iter()
        .filter(|c| c.file < starts.len())
        .map(|c| {
            let off = ((c.offset.max(0.0) * rate as f64) as u64).min(lens[c.file].saturating_sub(1));
            (starts[c.file] + off, c.title.trim().to_string())
        })
        .collect();
    pts.sort_by_key(|p| p.0);
    pts.dedup_by_key(|p| p.0);
    if pts.first().map(|p| p.0) != Some(0) {
        let title = if book.meta.title.trim().is_empty() { "Начало".to_string() } else { book.meta.title.trim().to_string() };
        pts.insert(0, (0, title));
    }
    pts
}

/// Where parts begin (book-global samples, ascending, the first 0).
fn part_starts(split: &Split, chapters: &[(u64, String)], total: u64, rate: u32) -> Vec<u64> {
    match split.mode.as_str() {
        "chapters" => chapters.iter().map(|c| c.0).filter(|&p| p < total).collect(),
        "hours" if split.hours > 0.0 => {
            let limit = (split.hours * 3600.0 * rate as f64) as u64;
            if total <= limit {
                return vec![0];
            }
            let k = total.div_ceil(limit);
            let mut cuts = vec![0u64];
            for j in 1..k {
                let prev = *cuts.last().unwrap();
                let ideal = j * total / k;
                // The chapter start nearest to an even split that keeps the part under the limit.
                let best = chapters
                    .iter()
                    .map(|c| c.0)
                    .filter(|&c| c > prev && c - prev <= limit && c < total)
                    .min_by_key(|&c| c.abs_diff(ideal))
                    .filter(|&c| c.abs_diff(ideal) < total / k / 2);
                cuts.push(best.unwrap_or(ideal.min(prev + limit)));
            }
            cuts
        }
        _ => vec![0],
    }
}

/// Reads a book-global sample range across files, each file forced to its
/// planned length (silence if a file decodes shorter than measured).
struct PlanReader<'a> {
    files: &'a [Arc<Probe>],
    starts: &'a [u64],
    lens: &'a [u64],
    rate: u32,
    ch: usize,
    pos: u64,
    end: u64,
    cur: Option<(usize, Reader)>,
}

impl PlanReader<'_> {
    fn read(&mut self, out: &mut [Vec<f32>], want: usize) -> Result<usize, String> {
        let mut filled = 0;
        while filled < want && self.pos < self.end {
            let i = match self.starts.partition_point(|&s| s <= self.pos).checked_sub(1) {
                Some(i) => i,
                None => break,
            };
            let file_end = self.starts[i] + self.lens[i];
            if self.pos >= file_end {
                // A zero-length file, or past the very end.
                if i + 1 >= self.starts.len() {
                    break;
                }
                continue;
            }
            if self.cur.as_ref().map(|c| c.0) != Some(i) {
                let local = self.pos - self.starts[i];
                let r = Reader::open(Path::new(&self.files[i].path), local, self.rate, self.ch)?;
                self.cur = Some((i, r));
            }
            let n = (want - filled).min((file_end.min(self.end) - self.pos) as usize);
            let got = self.cur.as_mut().unwrap().1.read(out, n);
            if got < n {
                for o in out.iter_mut() {
                    o.resize(o.len() + (n - got), 0.0);
                }
            }
            filled += n;
            self.pos += n as u64;
        }
        Ok(filled)
    }
}

struct Segment {
    part: usize,
    /// Kept frames of the part's frame sequence: [k0, k1).
    k0: u64,
    k1: u64,
    /// Part-local sample range fed to the encoder, and frames to drop first.
    feed: (u64, u64),
    warm: u64,
    tmp: PathBuf,
}

struct Part {
    start: u64,
    len: u64,
    frames: u64,
}

/// Frames of warm-up before a segment's first kept frame.
fn warmup(delay: usize, frame_len: usize) -> u64 {
    (delay.div_ceil(frame_len) + 3) as u64
}

fn encode_segment(seg: &Segment, parts: &[Part], ctx: &Ctx, ctl: &Control) -> Result<Vec<u32>, String> {
    let part = &parts[seg.part];
    let mut enc = Encoder::new(&ctx.settings)?;
    let f = enc.frame_len;
    let ch = ctx.settings.channels as usize;
    let mut reader = PlanReader {
        files: &ctx.files,
        starts: &ctx.starts,
        lens: &ctx.lens,
        rate: ctx.settings.rate,
        ch,
        pos: part.start + seg.feed.0,
        end: part.start + seg.feed.1,
        cur: None,
    };
    let out = File::create(&seg.tmp).map_err(|e| format!("временный файл: {e}"))?;
    let mut out = BufWriter::with_capacity(1 << 20, out);
    let need = seg.k1 - seg.k0;
    let mut sizes: Vec<u32> = Vec::with_capacity(need as usize);
    let mut produced = 0u64;
    let mut fed = 0u64;
    let mut planar = vec![Vec::with_capacity(f); ch];
    let mut pcm = vec![0i16; f * ch];

    let mut take = |frame: &[u8], sizes: &mut Vec<u32>, out: &mut BufWriter<File>| -> Result<(), String> {
        if produced >= seg.warm && (sizes.len() as u64) < need {
            out.write_all(frame).map_err(|e| format!("временный файл: {e}"))?;
            sizes.push(frame.len() as u32);
        }
        produced += 1;
        Ok(())
    };

    loop {
        ctl.checkpoint()?;
        for p in planar.iter_mut() {
            p.clear();
        }
        let got = reader.read(&mut planar, f)?;
        if got == 0 {
            break;
        }
        for (i, s) in pcm.iter_mut().enumerate() {
            let v = planar[i % ch].get(i / ch).copied().unwrap_or(0.0);
            *s = (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        }
        if let Some(frame) = enc.encode(Some(&pcm))? {
            take(frame, &mut sizes, &mut out)?;
        }
        ctl.done.fetch_add(got as u64, Ordering::Relaxed);
        fed += got as u64;
        if sizes.len() as u64 >= need {
            break;
        }
    }
    // Flush the encoder's delay line.
    for _ in 0..64 {
        if sizes.len() as u64 >= need {
            break;
        }
        match enc.encode(None)? {
            Some(frame) => take(frame, &mut sizes, &mut out)?,
            None => break,
        }
    }
    out.flush().map_err(|e| format!("временный файл: {e}"))?;
    if (sizes.len() as u64) < need {
        return Err(format!("кодер выдал {} фреймов вместо {need}", sizes.len()));
    }
    // Warm-up input past the last kept frame was never read: count it as done.
    ctl.done.fetch_add((seg.feed.1 - seg.feed.0).saturating_sub(fed), Ordering::Relaxed);
    Ok(sizes)
}

struct Ctx {
    files: Vec<Arc<Probe>>,
    starts: Vec<u64>,
    lens: Vec<u64>,
    settings: Settings,
}

fn read_cover(book: &Book) -> Option<Vec<u8>> {
    let p = PathBuf::from(book.cover.as_ref()?);
    if probe::is_image(&p) {
        fs::read(&p).ok()
    } else {
        probe::embedded_cover(&p)
    }
}

/// `path`, or `path (2)`, `path (3)`... whichever doesn't exist yet.
fn unique(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "m4b".into());
    for i in 2.. {
        let p = path.with_file_name(format!("{stem} ({i}).{ext}"));
        if !p.exists() {
            return p;
        }
    }
    unreachable!()
}

/// Encoding runs on its own pool: the global one stays free for probing
/// files, so adding the next book doesn't wait for this one to finish.
fn pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new().thread_name(|i| format!("encode-{i}")).build().expect("thread pool")
    })
}

/// Convert a book. Returns the files written.
pub fn run(book: &Book, files: Vec<Arc<Probe>>, ctl: &Control) -> Result<Vec<PathBuf>, String> {
    if files.is_empty() {
        return Err("В книге нет файлов".into());
    }
    let settings = settings(&files, &book.quality);
    let probe_enc = Encoder::new(&settings)?;
    let (f, delay, asc) = (probe_enc.frame_len as u64, probe_enc.delay, probe_enc.asc.clone());
    drop(probe_enc);
    let rate = settings.rate;

    let (starts, lens) = layout(&files, rate);
    let total: u64 = lens.iter().sum();
    if total == 0 {
        return Err("В файлах нет звука".into());
    }
    let chapters = chapter_points(book, &starts, &lens, rate);
    let cuts = part_starts(&book.split, &chapters, total, rate);
    let parts: Vec<Part> = cuts
        .iter()
        .enumerate()
        .map(|(i, &s)| {
            let end = cuts.get(i + 1).copied().unwrap_or(total);
            let len = end - s;
            Part { start: s, len, frames: (len + delay as u64).div_ceil(f) }
        })
        .collect();

    // Segments: enough to keep every core busy, none shorter than a minute.
    let threads = pool().current_num_threads() as u64;
    let all_frames: u64 = parts.iter().map(|p| p.frames).sum();
    let seg_frames = (all_frames / (threads * 3)).max(60 * rate as u64 / f).max(1);
    let warm = warmup(delay, f as usize);
    let tmp_dir = std::env::temp_dir().join("bindery");
    fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tag = format!("{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    let mut segs = Vec::new();
    for (pi, p) in parts.iter().enumerate() {
        let mut k0 = 0;
        while k0 < p.frames {
            let mut k1 = (k0 + seg_frames).min(p.frames);
            if p.frames - k1 < seg_frames / 3 {
                k1 = p.frames; // no tiny tail segment
            }
            let w = warm.min(k0);
            let feed0 = (k0 - w) * f;
            let feed1 = if k1 == p.frames { p.len } else { ((k1 + warm) * f).min(p.len) };
            segs.push(Segment {
                part: pi,
                k0,
                k1,
                feed: (feed0, feed1),
                warm: w,
                tmp: tmp_dir.join(format!("{tag}-{}.aac", segs.len())),
            });
            k0 = k1;
        }
    }
    ctl.total.store(segs.iter().map(|s| s.feed.1 - s.feed.0).sum(), Ordering::Relaxed);
    ctl.done.store(0, Ordering::Relaxed);

    let ctx = Ctx { files, starts, lens, settings };
    let cleanup = |segs: &[Segment]| {
        for s in segs {
            let _ = fs::remove_file(&s.tmp);
        }
    };
    let results: Vec<Result<Vec<u32>, String>> = pool().install(|| {
        segs.par_iter()
            .map(|s| {
                let r = encode_segment(s, &parts, &ctx, ctl);
                if r.is_err() {
                    ctl.cancel.store(true, Ordering::Relaxed); // stop the others
                    ctl.cv.notify_all();
                }
                r
            })
            .collect()
    });
    let mut sizes = Vec::with_capacity(results.len());
    let mut first_err = None;
    for r in results {
        match r {
            Ok(s) => sizes.push(s),
            Err(e) => {
                if first_err.is_none() || first_err.as_deref() == Some(CANCELLED) {
                    first_err = Some(e);
                }
            }
        }
    }
    if let Some(e) = first_err {
        cleanup(&segs);
        return Err(e);
    }

    // Mux each part.
    let cover = read_cover(book);
    let out_path = PathBuf::from(&book.output);
    if let Some(dir) = out_path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let stem = out_path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Книга".into());
    let n_parts = parts.len();
    let mut written = Vec::new();
    for (pi, part) in parts.iter().enumerate() {
        let idx: Vec<usize> = (0..segs.len()).filter(|&i| segs[i].part == pi).collect();
        let frame_sizes: Vec<u32> = idx.iter().flat_map(|&i| sizes[i].iter().copied()).collect();
        let bytes: u64 = frame_sizes.iter().map(|&s| s as u64).sum();
        let secs = part.len as f64 / rate as f64;
        let track = mp4::AudioTrack {
            rate,
            channels: ctx.settings.channels,
            frame_len: f as u32,
            delay: delay as u32,
            samples: part.len,
            asc: asc.clone(),
            sizes: frame_sizes,
            bitrate: (bytes as f64 * 8.0 / secs.max(0.001)) as u32,
        };
        // Chapters of this part; one that began earlier continues at 0.
        let mut ch: Vec<mp4::Chapter> = chapters
            .iter()
            .filter(|c| c.0 >= part.start && c.0 < part.start + part.len)
            .map(|c| mp4::Chapter { start_ms: (c.0 - part.start) * 1000 / rate as u64, title: c.1.clone() })
            .collect();
        if ch.first().map(|c| c.start_ms) != Some(0) {
            let prev = chapters.iter().rev().find(|c| c.0 < part.start).map(|c| c.1.clone()).unwrap_or_default();
            ch.insert(0, mp4::Chapter { start_ms: 0, title: format!("{prev} (продолжение)").trim().to_string() });
        }
        let m = &book.meta;
        let title = if n_parts > 1 { format!("{} — Часть {}", m.title.trim(), pi + 1) } else { m.title.trim().to_string() };
        let tags = mp4::Tags {
            title,
            album: m.title.clone(),
            author: m.author.clone(),
            narrator: m.narrator.clone(),
            genre: m.genre.clone(),
            year: m.year.clone(),
            comment: m.comment.clone(),
            series: m.series.clone(),
            series_index: m.number.trim().parse().ok(),
            track: (n_parts > 1).then_some(((pi + 1) as u16, n_parts as u16)),
            cover: cover.clone(),
        };
        let name = if n_parts > 1 { format!("{stem} - Часть {:02}.m4b", pi + 1) } else { format!("{stem}.m4b") };
        let dest = unique(out_path.with_file_name(name));
        let tmp_out = dest.with_extension("m4b.part");
        let res = mp4::write(&tmp_out, &track, &ch, &tags, |w| {
            for &i in &idx {
                let mut src = File::open(&segs[i].tmp)?;
                io::copy(&mut src, w)?;
            }
            Ok(())
        })
        .and_then(|_| fs::rename(&tmp_out, &dest).map_err(|e| format!("{}: {e}", dest.display())));
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp_out);
            cleanup(&segs);
            return Err(e);
        }
        written.push(dest);
    }
    cleanup(&segs);
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hour_parts_prefer_chapters() {
        let rate = 1000;
        let h = 3600 * rate as u64;
        let ch: Vec<(u64, String)> = [0, h / 2, h * 9 / 10, h * 3 / 2, h * 2].iter().map(|&p| (p, String::new())).collect();
        let cuts = part_starts(&Split { mode: "hours".into(), hours: 1.0 }, &ch, h * 2 + h / 2, rate);
        // 2.5 h in ≤1 h parts: 3 parts, cut near 50 and 100 minutes at chapter starts.
        assert_eq!(cuts.len(), 3);
        assert_eq!(cuts[1], h * 9 / 10);
        assert_eq!(cuts[2], h * 3 / 2);
    }
}

#[cfg(test)]
mod e2e {
    use super::*;

    fn wav(path: &Path, rate: u32, ch: u16, samples: &[f32]) {
        let mut b = Vec::new();
        let data = samples.len() as u32 * 2 * ch as u32;
        b.extend(b"RIFF");
        b.extend((36 + data).to_le_bytes());
        b.extend(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(ch.to_le_bytes());
        b.extend(rate.to_le_bytes());
        b.extend((rate * 2 * ch as u32).to_le_bytes());
        b.extend((2 * ch).to_le_bytes());
        b.extend(16u16.to_le_bytes());
        b.extend(b"data");
        b.extend(data.to_le_bytes());
        for s in samples {
            for _ in 0..ch {
                b.extend(((s * 32767.0) as i16).to_le_bytes());
            }
        }
        fs::write(path, b).unwrap();
    }

    fn tone(t: f64) -> f32 {
        (0.5 * (2.0 * std::f64::consts::PI * (200.0 * t + 4.0 * t * t)).sin()) as f32
    }

    /// Decode the first channel of an M4B (AAC-LC) with symphonia.
    fn decode_all(path: &Path) -> Vec<f32> {
        let mut r = crate::decode::Reader::open(path, 0, 44100, 1).unwrap();
        let mut out = vec![Vec::new()];
        while r.read(&mut out, 1 << 16) > 0 {}
        out.pop().unwrap()
    }

    #[test]
    fn seamless_across_segments_files_and_rates() {
        let dir = std::env::temp_dir().join("bindery-e2e");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Three files, one continuous tone: 44.1k mono, 22.05k mono, 44.1k stereo.
        let specs = [(44100u32, 1u16, 70.3f64), (22050, 1, 65.7), (44100, 2, 72.1)];
        let mut t0 = 0.0;
        let mut paths = Vec::new();
        for (i, &(rate, ch, secs)) in specs.iter().enumerate() {
            let n = (secs * rate as f64) as usize;
            let s: Vec<f32> = (0..n).map(|k| tone(t0 + k as f64 / rate as f64)).collect();
            let p = dir.join(format!("{i}.wav"));
            wav(&p, rate, ch, &s);
            paths.push(p);
            t0 += n as f64 / rate as f64;
        }
        let files: Vec<Arc<Probe>> = paths.iter().map(|p| Arc::new(probe::probe(p).unwrap())).collect();
        let book = Book {
            files: paths.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
            chapters: (0..3).map(|i| ChapterSpec { file: i, offset: 0.0, title: format!("Глава {}", i + 1) }).collect(),
            meta: Meta { title: "Тест".into(), author: "Автор".into(), ..Default::default() },
            cover: None,
            quality: Quality { profile: Profile::Lc, vbr: None, bitrate: 128, rate: 0, channels: 0 },
            split: Split { mode: "none".into(), hours: 0.0 },
            output: dir.join("out.m4b").to_string_lossy().into_owned(),
        };
        let ctl = Control::default();
        let started = std::time::Instant::now();
        let out = run(&book, files, &ctl).unwrap();
        eprintln!("encoded {:.0} s of audio in {:?}", t0, started.elapsed());
        assert_eq!(out.len(), 1);
        let ch = crate::mp4::read_chapters(&out[0]);
        assert_eq!(ch.len(), 3);
        assert!((ch[1].0 - 70.3).abs() < 0.01, "{:?}", ch);

        let dec = decode_all(&out[0]);
        let delay = 0; // Reader applies the edit list (priming)
        let total = (t0 * 44100.0) as usize;
        assert!(dec.len() + 1024 >= total, "decoded {} < {}", dec.len(), total);
        let total = total.min(dec.len());
        // Error per 1024-sample block against the ideal tone.
        let mut worst = (0.0f64, 0usize);
        for b in 1..(total / 1024 - 1) {
            let mut err = 0.0f64;
            for k in b * 1024..(b + 1) * 1024 {
                let d = dec[delay + k] as f64 - tone(k as f64 / 44100.0) as f64;
                err += d * d;
            }
            let rms = (err / 1024.0).sqrt();
            if rms > worst.0 {
                worst = (rms, b);
            }
        }
        eprintln!("worst block rms error {:.5} at {:.2} s", worst.0, worst.1 as f64 * 1024.0 / 44100.0);
        assert!(worst.0 < 0.01, "glitch: rms {:.4} at block {}", worst.0, worst.1);
    }
}

#[cfg(test)]
mod ffcheck {
    #[test]
    #[ignore]
    fn ffmpeg_lag() {
        let p = std::env::temp_dir().join("bindery-e2e").join("ff.wav");
        let mut r = crate::decode::Reader::open(&p, 0, 44100, 1).unwrap();
        let mut out = vec![Vec::new()];
        while r.read(&mut out, 1 << 16) > 0 {}
        let dec = &out[0];
        let sig = |k: usize| (0.5 * (2.0 * std::f64::consts::PI * (200.0 * k as f64 / 44100.0 + 4.0 * (k as f64 / 44100.0).powi(2))).sin()) as f32;
        for at in [1.0f64, 59.5, 69.0, 70.5, 100.0, 136.5, 200.0] {
            let k0 = (at * 44100.0) as usize;
            let mut best = (f64::MAX, 0i64);
            for lag in -3000i64..3000 {
                let mut err = 0.0;
                for k in k0..k0 + 2048 {
                    let x = dec[(k as i64 + lag) as usize] as f64 - sig(k) as f64;
                    err += x * x;
                }
                if err < best.0 { best = (err, lag); }
            }
            eprintln!("at {at}s: lag {} rms {:.4}", best.1, (best.0 / 2048.0).sqrt());
        }
    }
}
