//! M4B writing (AAC track, QuickTime chapter track, Nero `chpl`, iTunes
//! tags, moov before mdat) and chapter reading from existing MP4 files.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

// ---------------------------------------------------------------- writing

struct B(Vec<u8>);

impl B {
    fn new() -> Self {
        B(Vec::new())
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend(v.to_be_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend(v.to_be_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend(v.to_be_bytes());
        self
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
    fn zeros(&mut self, n: usize) -> &mut Self {
        self.0.resize(self.0.len() + n, 0);
        self
    }
    /// A child box whose body is filled by `f`.
    fn bx(&mut self, name: &[u8; 4], f: impl FnOnce(&mut B)) -> &mut Self {
        let mut b = B::new();
        f(&mut b);
        self.u32(8 + b.0.len() as u32).bytes(name).bytes(&b.0);
        self
    }
    /// A full box (version + flags) whose body is filled by `f`.
    fn fbx(&mut self, name: &[u8; 4], version: u8, flags: u32, f: impl FnOnce(&mut B)) -> &mut Self {
        self.bx(name, |b| {
            b.u32(((version as u32) << 24) | flags);
            f(b)
        })
    }
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

pub struct Chapter {
    /// Start in milliseconds from the beginning of the file.
    pub start_ms: u64,
    pub title: String,
}

#[derive(Default)]
pub struct Tags {
    pub title: String,
    pub album: String,
    pub author: String,
    pub narrator: String,
    pub genre: String,
    pub year: String,
    pub comment: String,
    pub series: String,
    pub series_index: Option<u32>,
    /// Part number and count when a book is split into several files.
    pub track: Option<(u16, u16)>,
    /// JPEG or PNG bytes.
    pub cover: Option<Vec<u8>>,
}

pub struct AudioTrack {
    pub rate: u32,
    pub channels: u32,
    pub frame_len: u32,
    /// Encoder delay (priming) in samples, skipped through the edit list.
    pub delay: u32,
    /// Real audio length in samples, without priming and padding.
    pub samples: u64,
    pub asc: Vec<u8>,
    pub sizes: Vec<u32>,
    pub bitrate: u32,
}

const CHUNK: usize = 32; // frames per chunk

/// Seconds between 1904-01-01 and now.
fn mac_time() -> u64 {
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    unix + 2_082_844_800
}

fn desc(b: &mut B, tag: u8, body: &[u8]) {
    let n = body.len() as u32;
    b.u8(tag).u8(0x80 | ((n >> 21) & 0x7f) as u8).u8(0x80 | ((n >> 14) & 0x7f) as u8).u8(0x80 | ((n >> 7) & 0x7f) as u8).u8((n & 0x7f) as u8);
    b.bytes(body);
}

fn esds(t: &AudioTrack) -> Vec<u8> {
    let mut dsi = B::new();
    desc(&mut dsi, 0x05, &t.asc);
    let mut dcd = B::new();
    let max = t.sizes.iter().copied().max().unwrap_or(0);
    dcd.u8(0x40).u8(0x15).u8((max >> 16) as u8).u16(max as u16).u32(t.bitrate).u32(t.bitrate).bytes(&dsi.0);
    let mut dcd_d = B::new();
    desc(&mut dcd_d, 0x04, &dcd.0);
    let mut es = B::new();
    es.u16(1).u8(0).bytes(&dcd_d.0);
    let mut sl = B::new();
    desc(&mut sl, 0x06, &[0x02]);
    es.bytes(&sl.0);
    let mut out = B::new();
    desc(&mut out, 0x03, &es.0);
    out.0
}

fn mvhd_like_dur(b: &mut B, v1: bool, now: u64, timescale: u32, dur: u64) {
    if v1 {
        b.u64(now).u64(now).u32(timescale).u64(dur);
    } else {
        b.u32(now as u32).u32(now as u32).u32(timescale).u32(dur as u32);
    }
}

fn tkhd(b: &mut B, id: u32, flags: u32, dur_ms: u64, now: u64, audio: bool) {
    let v1 = dur_ms > u32::MAX as u64;
    b.fbx(b"tkhd", v1 as u8, flags, |b| {
        if v1 {
            b.u64(now).u64(now).u32(id).u32(0).u64(dur_ms);
        } else {
            b.u32(now as u32).u32(now as u32).u32(id).u32(0).u32(dur_ms as u32);
        }
        b.zeros(8).u16(0).u16(0).u16(if audio { 0x0100 } else { 0 }).u16(0);
        for m in MATRIX {
            b.u32(m);
        }
        b.u32(0).u32(0);
    });
}

fn stbl_tables(b: &mut B, sizes: &[u32], durations: &[(u32, u32)], offsets: &[u64], per_chunk: usize, co64: bool) {
    b.fbx(b"stts", 0, 0, |b| {
        b.u32(durations.len() as u32);
        for &(n, d) in durations {
            b.u32(n).u32(d);
        }
    });
    b.fbx(b"stsc", 0, 0, |b| {
        let full = sizes.len() / per_chunk;
        let rest = sizes.len() % per_chunk;
        let mut entries = Vec::new();
        if full > 0 {
            entries.push((1u32, per_chunk as u32));
        }
        if rest > 0 {
            entries.push((full as u32 + 1, rest as u32));
        }
        b.u32(entries.len() as u32);
        for (first, n) in entries {
            b.u32(first).u32(n).u32(1);
        }
    });
    b.fbx(b"stsz", 0, 0, |b| {
        b.u32(0).u32(sizes.len() as u32);
        for &s in sizes {
            b.u32(s);
        }
    });
    if co64 {
        b.fbx(b"co64", 0, 0, |b| {
            b.u32(offsets.len() as u32);
            for &o in offsets {
                b.u64(o);
            }
        });
    } else {
        b.fbx(b"stco", 0, 0, |b| {
            b.u32(offsets.len() as u32);
            for &o in offsets {
                b.u32(o as u32);
            }
        });
    }
}

fn chapter_sample(title: &str) -> Vec<u8> {
    let t = title.as_bytes();
    let t = &t[..t.len().min(1000)];
    let mut b = B::new();
    b.u16(t.len() as u16).bytes(t).u32(12).bytes(b"encd").u32(0x100);
    b.0
}

fn item(ilst: &mut B, name: &[u8; 4], kind: u32, payload: &[u8]) {
    ilst.bx(name, |b| {
        b.bx(b"data", |b| {
            b.u32(kind).u32(0).bytes(payload);
        });
    });
}

fn text_item(ilst: &mut B, name: &[u8; 4], v: &str) {
    if !v.trim().is_empty() {
        item(ilst, name, 1, v.trim().as_bytes());
    }
}

fn freeform(ilst: &mut B, name: &str, v: &str) {
    ilst.bx(b"----", |b| {
        b.fbx(b"mean", 0, 0, |b| {
            b.bytes(b"com.apple.iTunes");
        });
        b.fbx(b"name", 0, 0, |b| {
            b.bytes(name.as_bytes());
        });
        b.bx(b"data", |b| {
            b.u32(1).u32(0).bytes(v.as_bytes());
        });
    });
}

fn ilst(tags: &Tags, t: &AudioTrack) -> B {
    let mut l = B::new();
    text_item(&mut l, b"\xa9nam", &tags.title);
    text_item(&mut l, b"\xa9alb", &tags.album);
    text_item(&mut l, b"\xa9ART", &tags.author);
    text_item(&mut l, b"aART", &tags.author);
    // Narrator: Apple's field, and composer, which most audiobook apps read.
    text_item(&mut l, b"\xa9nrt", &tags.narrator);
    text_item(&mut l, b"\xa9wrt", &tags.narrator);
    text_item(&mut l, b"\xa9gen", &tags.genre);
    text_item(&mut l, b"\xa9day", &tags.year);
    text_item(&mut l, b"\xa9cmt", &tags.comment);
    text_item(&mut l, b"desc", &tags.comment);
    if !tags.series.trim().is_empty() {
        let grp = match tags.series_index {
            Some(n) => format!("{} #{n}", tags.series.trim()),
            None => tags.series.trim().to_string(),
        };
        text_item(&mut l, b"\xa9grp", &grp);
        text_item(&mut l, b"\xa9mvn", &tags.series);
        if let Some(n) = tags.series_index {
            item(&mut l, b"\xa9mvi", 21, &(n.min(u16::MAX as u32) as u16).to_be_bytes());
        }
    }
    if let Some((n, total)) = tags.track {
        let mut p = B::new();
        p.u16(0).u16(n).u16(total).u16(0);
        item(&mut l, b"trkn", 0, &p.0);
    }
    item(&mut l, b"stik", 21, &[2]); // media kind: audiobook
    text_item(&mut l, b"\xa9too", concat!("Bindery ", env!("CARGO_PKG_VERSION")));
    // Gapless info for Apple players: priming, padding, real length.
    let total = t.sizes.len() as u64 * t.frame_len as u64;
    let pad = total.saturating_sub(t.delay as u64 + t.samples);
    freeform(
        &mut l,
        "iTunSMPB",
        &format!(" 00000000 {:08X} {:08X} {:016X} 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000", t.delay, pad, t.samples),
    );
    if let Some(c) = &tags.cover {
        let kind = if c.starts_with(b"\x89PNG") { 14 } else { 13 };
        item(&mut l, b"covr", kind, c);
    }
    l
}

fn moov(t: &AudioTrack, chapters: &[Chapter], tags: &Tags, audio_at: u64, co64: bool) -> Vec<u8> {
    let now = mac_time();
    let dur_ms = t.samples * 1000 / t.rate as u64;
    let media_dur = t.sizes.len() as u64 * t.frame_len as u64;

    // Audio chunk offsets: frames are contiguous from `audio_at`.
    let mut offsets = Vec::with_capacity(t.sizes.len() / CHUNK + 1);
    let mut pos = audio_at;
    for (i, &s) in t.sizes.iter().enumerate() {
        if i % CHUNK == 0 {
            offsets.push(pos);
        }
        pos += s as u64;
    }
    // Chapter text samples follow the audio, one chunk each.
    let samples: Vec<Vec<u8>> = chapters.iter().map(|c| chapter_sample(&c.title)).collect();
    let mut ch_offsets = Vec::new();
    for s in &samples {
        ch_offsets.push(pos);
        pos += s.len() as u64;
    }
    let ch_durs: Vec<(u32, u32)> = chapters
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let end = chapters.get(i + 1).map(|n| n.start_ms).unwrap_or(dur_ms).max(c.start_ms);
            (1, (end - c.start_ms).max(1) as u32)
        })
        .collect();
    let has_ch = !chapters.is_empty();

    let mut m = B::new();
    m.bx(b"moov", |m| {
        let v1 = dur_ms > u32::MAX as u64;
        m.fbx(b"mvhd", v1 as u8, 0, |b| {
            mvhd_like_dur(b, v1, now, 1000, dur_ms);
            b.u32(0x10000).u16(0x100).zeros(10);
            for x in MATRIX {
                b.u32(x);
            }
            b.zeros(24).u32(if has_ch { 3 } else { 2 });
        });
        // Audio track.
        m.bx(b"trak", |tr| {
            tkhd(tr, 1, 3, dur_ms, now, true);
            tr.bx(b"edts", |b| {
                b.fbx(b"elst", 0, 0, |b| {
                    b.u32(1).u32(dur_ms.min(u32::MAX as u64) as u32).u32(t.delay).u32(0x10000);
                });
            });
            if has_ch {
                tr.bx(b"tref", |b| {
                    b.bx(b"chap", |b| {
                        b.u32(2);
                    });
                });
            }
            tr.bx(b"mdia", |md| {
                let v1 = media_dur > u32::MAX as u64;
                md.fbx(b"mdhd", v1 as u8, 0, |b| {
                    mvhd_like_dur(b, v1, now, t.rate, media_dur);
                    b.u16(0x55c4).u16(0); // language "und"
                });
                md.fbx(b"hdlr", 0, 0, |b| {
                    b.u32(0).bytes(b"soun").zeros(12).bytes(b"SoundHandler\0");
                });
                md.bx(b"minf", |mi| {
                    mi.fbx(b"smhd", 0, 0, |b| {
                        b.u32(0);
                    });
                    mi.bx(b"dinf", |b| {
                        b.fbx(b"dref", 0, 0, |b| {
                            b.u32(1).fbx(b"url ", 0, 1, |_| {});
                        });
                    });
                    mi.bx(b"stbl", |st| {
                        st.fbx(b"stsd", 0, 0, |b| {
                            b.u32(1).bx(b"mp4a", |b| {
                                b.zeros(6).u16(1).zeros(8).u16(t.channels as u16).u16(16).u16(0).u16(0).u32(t.rate << 16);
                                b.fbx(b"esds", 0, 0, |b| {
                                    b.bytes(&esds(t));
                                });
                            });
                        });
                        stbl_tables(st, &t.sizes, &[(t.sizes.len() as u32, t.frame_len)], &offsets, CHUNK, co64);
                    });
                });
            });
        });
        // QuickTime chapter track (what Apple Books and most players read).
        if has_ch {
            m.bx(b"trak", |tr| {
                tkhd(tr, 2, 0, dur_ms, now, false);
                tr.bx(b"mdia", |md| {
                    md.fbx(b"mdhd", 0, 0, |b| {
                        mvhd_like_dur(b, false, now, 1000, dur_ms.min(u32::MAX as u64));
                        b.u16(0x55c4).u16(0);
                    });
                    md.fbx(b"hdlr", 0, 0, |b| {
                        b.u32(0).bytes(b"text").zeros(12).bytes(b"ChapterHandler\0");
                    });
                    md.bx(b"minf", |mi| {
                        mi.bx(b"gmhd", |b| {
                            b.fbx(b"gmin", 0, 0, |b| {
                                b.u16(0x40).u16(0x8000).u16(0x8000).u16(0x8000).u16(0).u16(0);
                            });
                            b.bx(b"text", |b| {
                                b.u16(1).u32(0).u32(0).u32(0).u32(1).u32(0).u32(0).u32(0).u32(0x4000).u16(0);
                            });
                        });
                        mi.bx(b"dinf", |b| {
                            b.fbx(b"dref", 0, 0, |b| {
                                b.u32(1).fbx(b"url ", 0, 1, |_| {});
                            });
                        });
                        mi.bx(b"stbl", |st| {
                            st.fbx(b"stsd", 0, 0, |b| {
                                b.u32(1).bx(b"text", |b| {
                                    b.zeros(6).u16(1);
                                    // Display flags 0, justification 1, then colors/box/font: zeros.
                                    b.u32(0).u32(1).zeros(35);
                                });
                            });
                            let sizes: Vec<u32> = samples.iter().map(|s| s.len() as u32).collect();
                            stbl_tables(st, &sizes, &ch_durs, &ch_offsets, 1, co64);
                        });
                    });
                });
            });
        }
        m.bx(b"udta", |u| {
            // Nero chapters: 100 ns units, at most 255 entries, titles up to 255 bytes.
            if has_ch {
                u.fbx(b"chpl", 1, 0, |b| {
                    let list = &chapters[..chapters.len().min(255)];
                    b.u32(0).u8(list.len() as u8);
                    for c in list {
                        let mut title = c.title.as_bytes();
                        if title.len() > 255 {
                            let mut end = 255;
                            while !c.title.is_char_boundary(end) {
                                end -= 1;
                            }
                            title = &title[..end];
                        }
                        b.u64(c.start_ms * 10_000).u8(title.len() as u8).bytes(title);
                    }
                });
            }
            u.fbx(b"meta", 0, 0, |b| {
                b.fbx(b"hdlr", 0, 0, |b| {
                    b.u32(0).bytes(b"mdir").bytes(b"appl").zeros(8).u8(0);
                });
                let l = ilst(tags, t);
                b.bx(b"ilst", |b| {
                    b.bytes(&l.0);
                });
                b.bx(b"free", |b| {
                    b.zeros(1024);
                });
            });
        });
    });
    m.0
}

/// Write a complete M4B: `audio` is called once to copy the AAC frames
/// (exactly `track.sizes`, in order) into the file.
pub fn write(
    path: &Path,
    track: &AudioTrack,
    chapters: &[Chapter],
    tags: &Tags,
    audio: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> Result<(), String> {
    let mut ftyp = B::new();
    ftyp.bx(b"ftyp", |b| {
        b.bytes(b"M4B ").u32(0).bytes(b"M4B ").bytes(b"M4A ").bytes(b"mp42").bytes(b"isom");
    });
    let audio_len: u64 = track.sizes.iter().map(|&s| s as u64).sum();
    let text_len: u64 = chapters.iter().map(|c| chapter_sample(&c.title).len() as u64).sum();
    let co64 = audio_len + text_len + 64 * 1024 * 1024 > u32::MAX as u64;
    // moov's size doesn't depend on the offsets it holds: measure, then build for real.
    let probe = moov(track, chapters, tags, 0, co64);
    let mdat_header = 16u64; // 64-bit size form
    let audio_at = ftyp.0.len() as u64 + probe.len() as u64 + mdat_header;
    let moov = moov(track, chapters, tags, audio_at, co64);
    debug_assert_eq!(moov.len(), probe.len());

    let file = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut w = io::BufWriter::with_capacity(1 << 20, file);
    let res = (|| -> io::Result<()> {
        w.write_all(&ftyp.0)?;
        w.write_all(&moov)?;
        w.write_all(&1u32.to_be_bytes())?;
        w.write_all(b"mdat")?;
        w.write_all(&(mdat_header + audio_len + text_len).to_be_bytes())?;
        audio(&mut w)?;
        for c in chapters {
            w.write_all(&chapter_sample(&c.title))?;
        }
        w.flush()
    })();
    res.map_err(|e| format!("{}: {e}", path.display()))
}

// ---------------------------------------------------------------- reading

/// Box tree over an in-memory buffer.
fn children(buf: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut p = 0;
    while p + 8 <= buf.len() {
        let mut size = u32::from_be_bytes(buf[p..p + 4].try_into().unwrap()) as usize;
        let name: [u8; 4] = buf[p + 4..p + 8].try_into().unwrap();
        let mut head = 8;
        if size == 1 && p + 16 <= buf.len() {
            size = u64::from_be_bytes(buf[p + 8..p + 16].try_into().unwrap()) as usize;
            head = 16;
        } else if size == 0 {
            size = buf.len() - p;
        }
        if size < head || p + size > buf.len() {
            break;
        }
        out.push((name, &buf[p + head..p + size]));
        p += size;
    }
    out
}

fn child<'a>(buf: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    children(buf).into_iter().find(|(n, _)| n == name).map(|(_, b)| b)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|s| u32::from_be_bytes(s.try_into().unwrap()))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 8).map(|s| u64::from_be_bytes(s.try_into().unwrap()))
}

/// The moov box of an MP4 file (wherever it sits).
fn read_moov(f: &mut File) -> Option<Vec<u8>> {
    let len = f.metadata().ok()?.len();
    let mut pos = 0u64;
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let mut size = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        let mut head = 8;
        if size == 1 {
            f.read_exact(&mut h[8..]).ok()?;
            size = u64::from_be_bytes(h[8..].try_into().unwrap());
            head = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < head {
            return None;
        }
        if &h[4..8] == b"moov" {
            if size > 256 * 1024 * 1024 {
                return None;
            }
            let mut buf = vec![0; (size - head) as usize];
            f.read_exact(&mut buf).ok()?;
            return Some(buf);
        }
        pos += size;
    }
    None
}

/// Chapters of an MP4/M4B file as (start in seconds, title): the QuickTime
/// chapter track if there is one, else Nero `chpl`.
pub fn read_chapters(path: &Path) -> Vec<(f64, String)> {
    let Ok(mut f) = File::open(path) else { return Vec::new() };
    let Some(moov) = read_moov(&mut f) else { return Vec::new() };
    if let Some(ch) = qt_chapters(&mut f, &moov) {
        if !ch.is_empty() {
            return ch;
        }
    }
    nero_chapters(&moov).unwrap_or_default()
}

fn nero_chapters(moov: &[u8]) -> Option<Vec<(f64, String)>> {
    let chpl = child(child(moov, b"udta")?, b"chpl")?;
    let version = *chpl.first()?;
    let mut p = if version == 1 { 8 } else { 4 };
    let n = *chpl.get(p)? as usize;
    p += 1;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let t = be64(chpl, p)?;
        let len = *chpl.get(p + 8)? as usize;
        let title = String::from_utf8_lossy(chpl.get(p + 9..p + 9 + len)?).into_owned();
        out.push((t as f64 / 1e7, title));
        p += 9 + len;
    }
    Some(out)
}

fn qt_chapters(f: &mut File, moov: &[u8]) -> Option<Vec<(f64, String)>> {
    let traks: Vec<&[u8]> = children(moov).into_iter().filter(|(n, _)| n == b"trak").map(|(_, b)| b).collect();
    // The track the audio track's tref/chap points to.
    let chap_id = traks.iter().find_map(|t| be32(child(child(t, b"tref")?, b"chap")?, 0))?;
    let trak = traks.iter().find(|t| {
        child(t, b"tkhd").and_then(|h| if h[0] == 1 { be32(h, 20) } else { be32(h, 12) }) == Some(chap_id)
    })?;
    let mdia = child(trak, b"mdia")?;
    let mdhd = child(mdia, b"mdhd")?;
    let timescale = if mdhd[0] == 1 { be32(mdhd, 20)? } else { be32(mdhd, 12)? };
    let stbl = child(child(mdia, b"minf")?, b"stbl")?;

    let stts = child(stbl, b"stts")?;
    let mut durs = Vec::new();
    for i in 0..be32(stts, 4)? as usize {
        let (n, d) = (be32(stts, 8 + i * 8)?, be32(stts, 12 + i * 8)?);
        durs.extend(std::iter::repeat(d).take(n as usize));
    }
    let stsz = child(stbl, b"stsz")?;
    let fixed = be32(stsz, 4)?;
    let count = be32(stsz, 8)? as usize;
    let sizes: Vec<u32> = (0..count).map(|i| if fixed != 0 { Some(fixed) } else { be32(stsz, 12 + i * 4) }).collect::<Option<_>>()?;
    let offsets_of_chunks: Vec<u64> = if let Some(co) = child(stbl, b"stco") {
        (0..be32(co, 4)? as usize).map(|i| be32(co, 8 + i * 4).map(u64::from)).collect::<Option<_>>()?
    } else {
        let co = child(stbl, b"co64")?;
        (0..be32(co, 4)? as usize).map(|i| be64(co, 8 + i * 8)).collect::<Option<_>>()?
    };
    let stsc = child(stbl, b"stsc")?;
    let entries: Vec<(u32, u32)> = (0..be32(stsc, 4)? as usize).map(|i| Some((be32(stsc, 8 + i * 12)?, be32(stsc, 12 + i * 12)?))).collect::<Option<_>>()?;
    // Sample offsets from chunk layout.
    let mut offsets = Vec::with_capacity(count);
    for (ci, &base) in offsets_of_chunks.iter().enumerate() {
        let chunk = ci as u32 + 1;
        let per = entries.iter().rev().find(|(first, _)| *first <= chunk).map(|e| e.1).unwrap_or(1);
        let mut o = base;
        for _ in 0..per {
            if offsets.len() == count {
                break;
            }
            offsets.push(o);
            o += sizes[offsets.len() - 1] as u64;
        }
    }
    let mut out = Vec::new();
    let mut t = 0u64;
    for i in 0..count.min(offsets.len()) {
        let mut buf = vec![0u8; sizes[i] as usize];
        f.seek(SeekFrom::Start(offsets[i])).ok()?;
        f.read_exact(&mut buf).ok()?;
        let len = u16::from_be_bytes([*buf.first()?, *buf.get(1)?]) as usize;
        let raw = buf.get(2..2 + len)?;
        let title = if raw.starts_with(&[0xFE, 0xFF]) {
            let u: Vec<u16> = raw[2..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&u)
        } else {
            String::from_utf8_lossy(raw).into_owned()
        };
        out.push((t as f64 / timescale.max(1) as f64, title));
        t += *durs.get(i).unwrap_or(&0) as u64;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_reads_chapters() {
        let dir = std::env::temp_dir().join("bindery-mp4-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.m4b");
        let track = AudioTrack {
            rate: 44100,
            channels: 1,
            frame_len: 1024,
            delay: 2048,
            samples: 44100 * 10,
            asc: vec![0x12, 0x08],
            sizes: vec![10; 433],
            bitrate: 64000,
        };
        let chapters = vec![
            Chapter { start_ms: 0, title: "Пролог".into() },
            Chapter { start_ms: 4000, title: "Глава 1".into() },
        ];
        let tags = Tags { title: "Книга".into(), author: "Автор".into(), ..Default::default() };
        write(&path, &track, &chapters, &tags, |w| w.write_all(&vec![0u8; 4330])).unwrap();
        let ch = read_chapters(&path);
        assert_eq!(ch.len(), 2);
        assert_eq!(ch[1].1, "Глава 1");
        assert!((ch[1].0 - 4.0).abs() < 0.01);
        let moov = read_moov(&mut File::open(&path).unwrap()).unwrap();
        let nero = nero_chapters(&moov).unwrap();
        assert_eq!(nero[0].1, "Пролог");
    }
}

/// Seconds of encoder priming at the start of an MP4's audio track, from its
/// edit list (the media time where playback starts), or iTunSMPB.
pub fn priming_secs(path: &Path) -> Option<f64> {
    let mut f = File::open(path).ok()?;
    let moov = read_moov(&mut f)?;
    for (name, trak) in children(&moov) {
        if &name != b"trak" {
            continue;
        }
        let mdia = child(trak, b"mdia")?;
        if child(mdia, b"hdlr").and_then(|h| h.get(8..12)) != Some(b"soun") {
            continue;
        }
        let mdhd = child(mdia, b"mdhd")?;
        let timescale = if mdhd[0] == 1 { be32(mdhd, 20)? } else { be32(mdhd, 12)? } as f64;
        if let Some(elst) = child(trak, b"edts").and_then(|e| child(e, b"elst")) {
            let v1 = elst[0] == 1;
            let n = be32(elst, 4)? as usize;
            for i in 0..n {
                let media_time = if v1 { be64(elst, 8 + i * 20 + 8)? as i64 } else { be32(elst, 8 + i * 12 + 4)? as i32 as i64 };
                if media_time >= 0 {
                    return Some(media_time as f64 / timescale.max(1.0));
                }
            }
        }
        // iTunSMPB: " 00000000 PRIMING PADDING LENGTH ..." in hex.
        let ilst = child(child(child(&moov, b"udta")?, b"meta")?.get(4..)?, b"ilst")?;
        for (n, it) in children(ilst) {
            if &n != b"----" || !it.windows(8).any(|w| w == b"iTunSMPB") {
                continue;
            }
            let data = child(it, b"data")?;
            let text = String::from_utf8_lossy(data.get(8..)?).into_owned();
            let priming = u64::from_str_radix(text.split_whitespace().nth(1)?, 16).ok()?;
            let rate = timescale.max(1.0);
            return Some(priming as f64 / rate);
        }
        return None;
    }
    None
}
