//! Decoding any input into float PCM at the output's rate and channel
//! count, starting anywhere in the file. Containers and most codecs are
//! symphonia's; AAC (incl. HE-AAC) goes through the FDK decoder.

use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;

use rubato::{FftFixedIn, Resampler};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_AAC, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymErr;
use symphonia::core::formats::{FormatOptions, FormatReader, Packet};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::aac::FdkDecoder;

pub const AUDIO_EXTS: &[&str] = &["mp3", "m4a", "m4b", "mp4", "aac", "flac", "wav", "ogg", "oga", "aif", "aiff", "caf", "mka"];

pub fn is_audio(path: &Path) -> bool {
    path.extension().map(|e| AUDIO_EXTS.contains(&e.to_string_lossy().to_lowercase().as_str())).unwrap_or(false)
}

fn open_format(path: &Path) -> Result<(Box<dyn FormatReader>, u32), String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension() {
        hint.with_extension(&ext.to_string_lossy());
    }
    let opts = FormatOptions { enable_gapless: true, ..Default::default() };
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &opts, &MetadataOptions::default())
        .map_err(|e| format!("{}: формат не распознан ({e})", name(path)))?;
    let format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some())
        .ok_or_else(|| format!("{}: нет звуковой дорожки", name(path)))?;
    let id = track.id;
    Ok((format, id))
}

fn name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

enum Dec {
    Sym(Box<dyn Decoder>, Option<SampleBuffer<f32>>),
    Fdk(FdkDecoder),
}

impl Dec {
    /// Decode a packet into interleaved f32; returns the channel count.
    fn decode(&mut self, packet: &Packet, out: &mut Vec<f32>) -> Result<usize, ()> {
        out.clear();
        match self {
            Dec::Sym(d, sbuf) => {
                let buf = d.decode(packet).map_err(|_| ())?;
                let spec = *buf.spec();
                let n = buf.frames();
                let sb = match sbuf.as_mut() {
                    Some(s) if s.capacity() >= n => s,
                    _ => sbuf.insert(SampleBuffer::new(n.max(packet.block_dur() as usize) as u64, spec)),
                };
                sb.copy_interleaved_ref(buf);
                out.extend_from_slice(sb.samples());
                Ok(spec.channels.count())
            }
            Dec::Fdk(d) => {
                let (pcm, ch, _) = d.decode(packet.buf()).map_err(|_| ())?;
                out.extend(pcm.iter().map(|&s| s as f32 / 32768.0));
                Ok(ch)
            }
        }
    }
}

/// A file's track as decoding sees it.
struct Opened {
    format: Box<dyn FormatReader>,
    track: u32,
    dec: Dec,
    /// Decoded sample rate (HE-AAC: twice what the container may say).
    rate: u32,
    channels: Option<u32>,
    /// Packet timestamp units per second.
    ts_rate: f64,
    /// Decoded frames before the real start: AAC priming plus the FDK
    /// decoder's one-frame delay.
    lead: u64,
}

fn open(path: &Path) -> Result<Opened, String> {
    let (format, track) = open_format(path)?;
    let params = format.tracks().iter().find(|t| t.id == track).unwrap().codec_params.clone();
    let mut rate = params.sample_rate.unwrap_or(44100);
    let ts_rate = params.time_base.map(|tb| tb.denom as f64 / tb.numer.max(1) as f64).unwrap_or(rate as f64);
    let mut channels = params.channels.map(|c| c.count() as u32);
    let mut lead = 0u64;
    let dec = match (&params.codec, &params.extra_data) {
        (&CODEC_TYPE_AAC, Some(asc)) => {
            let d = FdkDecoder::new(asc).map_err(|e| format!("{}: {e}", name(path)))?;
            // The real output rate and channels: decode the first frame in a second pass.
            let (mut f2, t2) = open_format(path)?;
            let mut probe = FdkDecoder::new(asc).map_err(|e| format!("{}: {e}", name(path)))?;
            while let Ok(p) = f2.next_packet() {
                if p.track_id() == t2 {
                    if let Ok((pcm, ch, r)) = probe.decode(p.buf()) {
                        rate = r;
                        channels = Some(ch as u32);
                        let priming = crate::mp4::priming_secs(path).unwrap_or(0.0);
                        lead = (pcm.len() / ch.max(1)) as u64 + (priming * r as f64).round() as u64;
                    }
                    break;
                }
            }
            Dec::Fdk(d)
        }
        _ => {
            let d = symphonia::default::get_codecs()
                .make(&params, &DecoderOptions::default())
                .map_err(|e| format!("{}: кодек не поддерживается ({e})", name(path)))?;
            Dec::Sym(d, None)
        }
    };
    Ok(Opened { format, track, dec, rate, channels, ts_rate, lead })
}

/// Exact length of a file as decoded: rate, channels, frames.
#[derive(Debug, Clone, Copy)]
pub struct Shape {
    pub rate: u32,
    pub channels: u32,
    pub frames: u64,
}

/// Measure a file without decoding it: frame counts come from the container
/// (FLAC, WAV) or from walking its packets (MP3 and the rest), which reads
/// the file but skips the expensive part.
pub fn shape(path: &Path) -> Result<Shape, String> {
    let mut o = open(path)?;
    let params = o.format.tracks().iter().find(|t| t.id == o.track).unwrap().codec_params.clone();
    let exact = matches!(
        path.extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref(),
        Some("flac" | "wav" | "aif" | "aiff")
    );
    if let (true, Some(ch), Some(n)) = (exact, o.channels, params.n_frames) {
        return Ok(Shape { rate: o.rate, channels: ch, frames: n });
    }
    let mut ts = 0u64;
    let mut scratch = Vec::new();
    loop {
        let packet = match o.format.next_packet() {
            Ok(p) => p,
            Err(SymErr::IoError(_)) | Err(SymErr::ResetRequired) => break,
            Err(e) => return Err(format!("{}: {e}", name(path))),
        };
        if packet.track_id() != o.track {
            continue;
        }
        if o.channels.is_none() {
            if let Ok(ch) = o.dec.decode(&packet, &mut scratch) {
                o.channels = Some(ch as u32);
            }
        }
        ts += packet.dur;
    }
    let frames = ((ts as f64 * o.rate as f64 / o.ts_rate).round() as u64).saturating_sub(o.lead);
    Ok(Shape { rate: o.rate, channels: o.channels.unwrap_or(2), frames })
}

/// Map `src` interleaved channels to `dst` (1 or 2): average for mono,
/// duplicate mono into stereo, keep the front pair of anything wider.
fn remix(input: &[f32], src: usize, dst: usize, out: &mut [Vec<f32>]) {
    for frame in input.chunks_exact(src) {
        match (src, dst) {
            (s, 1) => out[0].push(frame.iter().sum::<f32>() / s as f32),
            (1, _) => {
                out[0].push(frame[0]);
                out[1].push(frame[0]);
            }
            _ => {
                out[0].push(frame[0]);
                out[1].push(frame[1]);
            }
        }
    }
}

/// Streams one file as planar f32 at the target rate and channel count.
pub struct Reader {
    format: Box<dyn FormatReader>,
    dec: Dec,
    track: u32,
    src_rate: u32,
    /// Decoded frames per packet-timestamp unit.
    ts_scale: f64,
    dst_ch: usize,
    /// Source frames still to drop before output starts (seek precision).
    skip_src: u64,
    /// Packets to decode before the rest (pre-roll after a skip).
    queued: VecDeque<Packet>,
    resampler: Option<Rs>,
    out: Vec<VecDeque<f32>>,
    interleaved: Vec<f32>,
    planar: Vec<Vec<f32>>,
    eof: bool,
}

struct Rs {
    r: FftFixedIn<f32>,
    input: Vec<Vec<f32>>,
    /// Output frames still to drop (the resampler's own delay).
    drop: usize,
    flushed: bool,
}

/// Packets decoded (and discarded) before the starting point: MP3 frames
/// borrow bits from earlier ones, AAC overlaps with the previous frame.
const PREROLL: usize = 4;

impl Reader {
    /// Open `path` to produce output from `start` (in target-rate frames).
    pub fn open(path: &Path, start: u64, dst_rate: u32, dst_ch: usize) -> Result<Self, String> {
        let Opened { mut format, track, dec, rate: src_rate, ts_rate, lead, .. } = open(path)?;
        let ts_scale = src_rate as f64 / ts_rate;
        let src_start = (start as u128 * src_rate as u128 / dst_rate as u128) as u64 + lead;
        let ts_start = (src_start as f64 / ts_scale) as u64;

        // Walk packets up to the start without decoding them, keeping the
        // last few for pre-roll; their output counts toward the skip.
        let mut queued: VecDeque<Packet> = VecDeque::new();
        let mut pos = 0u64; // timestamp where the first queued packet begins
        let mut eof = false;
        if ts_start > 0 {
            loop {
                let packet = match format.next_packet() {
                    Ok(p) => p,
                    Err(_) => {
                        eof = true;
                        break;
                    }
                };
                if packet.track_id() != track {
                    continue;
                }
                let end = pos + queued.iter().map(|p| p.dur).sum::<u64>() + packet.dur;
                queued.push_back(packet);
                if queued.len() > PREROLL {
                    pos += queued.pop_front().unwrap().dur;
                }
                if end > ts_start {
                    break;
                }
            }
        }
        let resampler = if src_rate != dst_rate {
            let r = FftFixedIn::<f32>::new(src_rate as usize, dst_rate as usize, 1024, 2, dst_ch)
                .map_err(|e| format!("ресемплер: {e}"))?;
            let drop = r.output_delay();
            Some(Rs { r, input: vec![Vec::new(); dst_ch], drop, flushed: false })
        } else {
            None
        };
        Ok(Reader {
            format,
            dec,
            track,
            src_rate,
            ts_scale,
            dst_ch,
            skip_src: src_start.saturating_sub((pos as f64 * ts_scale).round() as u64),
            queued,
            resampler,
            out: vec![VecDeque::new(); dst_ch],
            interleaved: Vec::new(),
            planar: vec![Vec::new(); dst_ch],
            eof,
        })
    }

    pub fn src_rate(&self) -> u32 {
        self.src_rate
    }

    fn next_packet(&mut self) -> Option<Packet> {
        if let Some(p) = self.queued.pop_front() {
            return Some(p);
        }
        if self.eof {
            return None;
        }
        loop {
            match self.format.next_packet() {
                Ok(p) if p.track_id() == self.track => return Some(p),
                Ok(_) => continue,
                Err(_) => {
                    self.eof = true;
                    return None;
                }
            }
        }
    }

    /// Decode one more packet into `out`. False at the end of the stream.
    fn pump(&mut self) -> bool {
        let Some(packet) = self.next_packet() else {
            return self.finish_resampler();
        };
        for ch in self.planar.iter_mut() {
            ch.clear();
        }
        match self.dec.decode(&packet, &mut self.interleaved) {
            Ok(src_ch) => remix(&self.interleaved, src_ch, self.dst_ch, &mut self.planar),
            // A damaged frame: keep the timing with silence.
            Err(_) => {
                let n = (packet.dur as f64 * self.ts_scale).round() as usize;
                for ch in self.planar.iter_mut() {
                    ch.resize(n, 0.0);
                }
            }
        }
        // Drop the part before the starting point.
        let have = self.planar[0].len() as u64;
        let skip = self.skip_src.min(have) as usize;
        self.skip_src -= skip as u64;
        for ch in self.planar.iter_mut() {
            ch.drain(..skip);
        }
        self.feed();
        true
    }

    fn feed(&mut self) {
        let Some(rs) = self.resampler.as_mut() else {
            for (o, p) in self.out.iter_mut().zip(&self.planar) {
                o.extend(p.iter());
            }
            return;
        };
        for (i, p) in rs.input.iter_mut().zip(&self.planar) {
            i.extend_from_slice(p);
        }
        loop {
            let need = rs.r.input_frames_next();
            if rs.input[0].len() < need {
                break;
            }
            let chunk: Vec<Vec<f32>> = rs.input.iter_mut().map(|c| c.drain(..need).collect()).collect();
            if let Ok(res) = rs.r.process(&chunk, None) {
                push_resampled(&mut self.out, &res, &mut rs.drop);
            }
        }
    }

    fn finish_resampler(&mut self) -> bool {
        let Some(rs) = self.resampler.as_mut() else { return false };
        if rs.flushed {
            return false;
        }
        rs.flushed = true;
        let rest: Vec<Vec<f32>> = std::mem::take(&mut rs.input);
        if let Ok(res) = rs.r.process_partial(Some(&rest), None) {
            push_resampled(&mut self.out, &res, &mut rs.drop);
        }
        // Push the delayed tail out.
        for _ in 0..3 {
            if let Ok(res) = rs.r.process_partial::<Vec<f32>>(None, None) {
                push_resampled(&mut self.out, &res, &mut rs.drop);
            }
        }
        true
    }

    /// Append up to `max` frames (planar, per channel) to `dst`. Returns the
    /// number appended; 0 only at the end of the file.
    pub fn read(&mut self, dst: &mut [Vec<f32>], max: usize) -> usize {
        while self.out[0].len() < max {
            if !self.pump() {
                break;
            }
        }
        let n = self.out[0].len().min(max);
        for (d, o) in dst.iter_mut().zip(self.out.iter_mut()) {
            d.extend(o.drain(..n));
        }
        n
    }
}

fn push_resampled(out: &mut [VecDeque<f32>], res: &[Vec<f32>], drop: &mut usize) {
    let skip = (*drop).min(res[0].len());
    *drop -= skip;
    for (o, r) in out.iter_mut().zip(res) {
        o.extend(r[skip..].iter());
    }
}
