//! AAC encoding with the Fraunhofer FDK library (built from source by
//! fdk-aac-sys): AAC-LC, HE-AAC and HE-AAC v2, raw frames for MP4.

use std::mem::{self, MaybeUninit};
use std::os::raw::{c_int, c_void};
use std::ptr;

use fdk_aac_sys as sys;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    /// AAC-LC: the safe choice, plays everywhere.
    Lc,
    /// HE-AAC (SBR): much better at 24–64 kbit/s, ideal for speech.
    He,
    /// HE-AAC v2 (SBR + parametric stereo): stereo at very low bitrates.
    He2,
}

#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub profile: Profile,
    /// Bits per second for CBR; ignored when `vbr` is set.
    pub bitrate: u32,
    /// FDK VBR mode 1 (lowest) ..= 5 (highest).
    pub vbr: Option<u8>,
    pub rate: u32,
    pub channels: u32,
}

pub struct Encoder {
    h: sys::HANDLE_AACENCODER,
    channels: usize,
    /// Input samples per channel consumed by one frame (1024, or 2048 with SBR).
    pub frame_len: usize,
    /// Codec delay in samples per channel: decoded output lags input by this much.
    pub delay: usize,
    /// AudioSpecificConfig for the MP4 esds box.
    pub asc: Vec<u8>,
    out: Vec<u8>,
}

// The handle is only ever used from one thread at a time.
unsafe impl Send for Encoder {}

fn check(e: sys::AACENC_ERROR, what: &str) -> Result<(), String> {
    if e == sys::AACENC_ERROR_AACENC_OK {
        Ok(())
    } else {
        Err(format!("AAC-кодер: {what} (код {e:#x})"))
    }
}

impl Encoder {
    pub fn new(s: &Settings) -> Result<Self, String> {
        let mut h: sys::HANDLE_AACENCODER = ptr::null_mut();
        check(unsafe { sys::aacEncOpen(&mut h, 0, 2) }, "не удалось открыть")?;
        let mut enc = Encoder { h, channels: s.channels as usize, frame_len: 0, delay: 0, asc: Vec::new(), out: Vec::new() };
        let aot = match s.profile {
            Profile::Lc => sys::AUDIO_OBJECT_TYPE_AOT_AAC_LC,
            Profile::He => sys::AUDIO_OBJECT_TYPE_AOT_SBR,
            Profile::He2 => sys::AUDIO_OBJECT_TYPE_AOT_PS,
        };
        let set = |p: sys::AACENC_PARAM, v: u32, what: &str| check(unsafe { sys::aacEncoder_SetParam(h, p, v) }, what);
        set(sys::AACENC_PARAM_AACENC_AOT, aot as u32, "профиль не поддерживается")?;
        set(sys::AACENC_PARAM_AACENC_SAMPLERATE, s.rate, "частота не поддерживается")?;
        set(sys::AACENC_PARAM_AACENC_CHANNELMODE, s.channels, "число каналов не поддерживается")?;
        set(sys::AACENC_PARAM_AACENC_CHANNELORDER, 1, "порядок каналов")?;
        match s.vbr {
            Some(m) => set(sys::AACENC_PARAM_AACENC_BITRATEMODE, m.clamp(1, 5) as u32, "режим VBR")?,
            None => {
                set(sys::AACENC_PARAM_AACENC_BITRATEMODE, 0, "режим CBR")?;
                set(sys::AACENC_PARAM_AACENC_BITRATE, s.bitrate, "битрейт не поддерживается")?;
            }
        }
        set(sys::AACENC_PARAM_AACENC_TRANSMUX, 0, "raw-транспорт")?;
        // Explicit hierarchical signaling: the ASC names HE-AAC outright, as MP4 players expect.
        if s.profile != Profile::Lc {
            set(sys::AACENC_PARAM_AACENC_SIGNALING_MODE, 2, "сигнализация SBR")?;
        }
        set(sys::AACENC_PARAM_AACENC_AFTERBURNER, 1, "afterburner")?;
        check(
            unsafe { sys::aacEncEncode(h, ptr::null(), ptr::null(), ptr::null(), ptr::null_mut()) },
            "недопустимое сочетание параметров",
        )?;
        let mut info = MaybeUninit::<sys::AACENC_InfoStruct>::uninit();
        check(unsafe { sys::aacEncInfo(h, info.as_mut_ptr()) }, "нет сведений о кодере")?;
        let info = unsafe { info.assume_init() };
        enc.frame_len = info.frameLength as usize;
        enc.delay = info.nDelay as usize;
        enc.asc = info.confBuf[..info.confSize as usize].to_vec();
        enc.out = vec![0; (info.maxOutBufBytes as usize).max(8192)];
        Ok(enc)
    }

    /// Feed one frame of interleaved samples (`frame_len * channels`), or
    /// `None` to flush. Returns the encoded AAC frame, if one is ready.
    pub fn encode(&mut self, pcm: Option<&[i16]>) -> Result<Option<&[u8]>, String> {
        let (mut in_ptr, n) = match pcm {
            Some(p) => (p.as_ptr() as *mut c_void, p.len() as c_int),
            None => (ptr::null_mut(), -1),
        };
        let mut in_id: c_int = sys::AACENC_BufferIdentifier_IN_AUDIO_DATA as c_int;
        let mut in_size: c_int = n.max(0) * 2;
        let mut in_el: c_int = 2;
        let in_desc = sys::AACENC_BufDesc {
            numBufs: if pcm.is_some() { 1 } else { 0 },
            bufs: &mut in_ptr,
            bufferIdentifiers: &mut in_id,
            bufSizes: &mut in_size,
            bufElSizes: &mut in_el,
        };
        let mut out_ptr = self.out.as_mut_ptr() as *mut c_void;
        let mut out_id: c_int = sys::AACENC_BufferIdentifier_OUT_BITSTREAM_DATA as c_int;
        let mut out_size: c_int = self.out.len() as c_int;
        let mut out_el: c_int = 1;
        let out_desc = sys::AACENC_BufDesc {
            numBufs: 1,
            bufs: &mut out_ptr,
            bufferIdentifiers: &mut out_id,
            bufSizes: &mut out_size,
            bufElSizes: &mut out_el,
        };
        let in_args = sys::AACENC_InArgs { numInSamples: n, numAncBytes: 0 };
        let mut out_args: sys::AACENC_OutArgs = unsafe { mem::zeroed() };
        let e = unsafe { sys::aacEncEncode(self.h, &in_desc, &out_desc, &in_args, &mut out_args) };
        if e == sys::AACENC_ERROR_AACENC_ENCODE_EOF {
            return Ok(None);
        }
        check(e, "ошибка кодирования")?;
        if pcm.is_some_and(|p| out_args.numInSamples as usize != p.len()) {
            return Err("AAC-кодер: принял не весь фрейм".into());
        }
        let n = out_args.numOutBytes as usize;
        Ok(if n > 0 { Some(&self.out[..n]) } else { None })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { sys::aacEncClose(&mut self.h) };
    }
}

/// Sample rates AAC (and FDK) accept.
pub const RATES: &[u32] = &[8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000];

/// The nearest supported rate not above `rate` (or the lowest one).
pub fn fit_rate(rate: u32) -> u32 {
    RATES.iter().copied().filter(|&r| r <= rate).max().unwrap_or(RATES[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(s: Settings) -> (Encoder, usize) {
        let mut e = Encoder::new(&s).unwrap();
        let n = e.frame_len * e.channels();
        let pcm: Vec<i16> = (0..n * 50).map(|i| ((i as f32 * 0.05).sin() * 8000.0) as i16).collect();
        let mut count = 0;
        for f in pcm.chunks(n) {
            if e.encode(Some(f)).unwrap().is_some() {
                count += 1;
            }
        }
        while e.encode(None).unwrap().is_some() {
            count += 1;
        }
        (e, count)
    }

    #[test]
    fn lc_and_he() {
        let (e, n) = frames(Settings { profile: Profile::Lc, bitrate: 64_000, vbr: None, rate: 44100, channels: 1 });
        assert_eq!(e.frame_len, 1024);
        assert!(e.asc.len() >= 2);
        assert!(n >= 50, "{n}");
        let (e, _) = frames(Settings { profile: Profile::He, bitrate: 48_000, vbr: None, rate: 44100, channels: 2 });
        assert_eq!(e.frame_len, 2048);
        let (_, _) = frames(Settings { profile: Profile::He2, bitrate: 32_000, vbr: None, rate: 44100, channels: 2 });
        let (_, _) = frames(Settings { profile: Profile::Lc, bitrate: 0, vbr: Some(4), rate: 22050, channels: 1 });
    }
}

/// AAC decoding with FDK (raw MP4 frames + AudioSpecificConfig). Handles
/// HE-AAC and HE-AAC v2, which symphonia's decoder doesn't.
pub struct FdkDecoder {
    h: sys::HANDLE_AACDECODER,
    pcm: Vec<i16>,
}

unsafe impl Send for FdkDecoder {}

impl FdkDecoder {
    pub fn new(asc: &[u8]) -> Result<Self, String> {
        let h = unsafe { sys::aacDecoder_Open(sys::TRANSPORT_TYPE_TT_MP4_RAW, 1) };
        if h.is_null() {
            return Err("AAC-декодер: не удалось открыть".into());
        }
        let dec = FdkDecoder { h, pcm: vec![0; 2048 * 8 * 2] };
        // The PCM limiter delays output (and only matters for clipping): off.
        unsafe { sys::aacDecoder_SetParam(h, sys::AACDEC_PARAM_AAC_PCM_LIMITER_ENABLE, 0) };
        let mut conf = asc.as_ptr() as *mut u8;
        let len = asc.len() as u32;
        let e = unsafe { sys::aacDecoder_ConfigRaw(h, &mut conf, &len) };
        if e != sys::AAC_DECODER_ERROR_AAC_DEC_OK {
            return Err(format!("AAC-декодер: неподдерживаемый формат (код {e:#x})"));
        }
        Ok(dec)
    }

    /// Decode one raw frame: interleaved samples, channels, sample rate.
    pub fn decode(&mut self, frame: &[u8]) -> Result<(&[i16], usize, u32), String> {
        let mut ptr = frame.as_ptr() as *mut u8;
        let size = frame.len() as u32;
        let mut valid = size;
        let e = unsafe { sys::aacDecoder_Fill(self.h, &mut ptr, &size, &mut valid) };
        if e != sys::AAC_DECODER_ERROR_AAC_DEC_OK {
            return Err(format!("AAC-декодер: {e:#x}"));
        }
        let e = unsafe { sys::aacDecoder_DecodeFrame(self.h, self.pcm.as_mut_ptr(), self.pcm.len() as i32, 0) };
        if e != sys::AAC_DECODER_ERROR_AAC_DEC_OK {
            return Err(format!("AAC-декодер: {e:#x}"));
        }
        let info = unsafe { &*sys::aacDecoder_GetStreamInfo(self.h) };
        let (n, ch) = (info.frameSize as usize, info.numChannels as usize);
        Ok((&self.pcm[..n * ch], ch, info.sampleRate as u32))
    }
}

impl Drop for FdkDecoder {
    fn drop(&mut self) {
        unsafe { sys::aacDecoder_Close(self.h) };
    }
}

#[cfg(test)]
mod roundtrip {
    use super::*;

    #[test]
    fn codec_delay() {
        for (profile, rate, ch) in [(Profile::Lc, 44100, 1), (Profile::Lc, 44100, 2), (Profile::He, 44100, 2), (Profile::He2, 44100, 2)] {
            let mut e = Encoder::new(&Settings { profile, bitrate: 64000, vbr: None, rate, channels: ch }).unwrap();
            let sig = |k: usize| (0.5 * (2.0 * std::f64::consts::PI * (200.0 * k as f64 / 44100.0 + 4.0 * (k as f64 / 44100.0).powi(2))).sin()) as f32;
            let n = 44100 * 3;
            let mut frames = Vec::new();
            let fl = e.frame_len;
            let mut empty_first = 0;
            for f in 0..n / fl {
                let pcm: Vec<i16> = (0..fl * ch as usize).map(|i| (sig(f * fl + i / ch as usize) * 32767.0) as i16).collect();
                match e.encode(Some(&pcm)).unwrap() {
                    Some(fr) => frames.push(fr.to_vec()),
                    None => if frames.is_empty() { empty_first += 1 },
                }
            }
            let mut d = FdkDecoder::new(&e.asc).unwrap();
            let mut out = Vec::new();
            for fr in &frames {
                let (pcm, c, _) = d.decode(fr).unwrap();
                out.extend(pcm.iter().step_by(c).map(|&s| s as f32 / 32768.0));
            }
            let mut best = (f64::MAX, 0);
            for lag in 0..12000 {
                let mut err = 0.0;
                for k in 44100..44100 + 4096 {
                    let x = out[lag + k] as f64 - sig(k) as f64;
                    err += x * x;
                }
                if err < best.0 { best = (err, lag); }
            }
            eprintln!("{profile:?} ch{ch}: nDelay {} frame_len {fl} empty_first {empty_first} measured lag {} rms {:.4}", e.delay, best.1, (best.0 / 4096.0).sqrt());
        }
    }
}
