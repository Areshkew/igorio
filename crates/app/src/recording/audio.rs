//! Sound for a recording: the system sound (WASAPI loopback of the default output device,
//! what the speakers or headphones play) and, when the user turned it on, the default
//! microphone, mixed into one 48 kHz stereo 16-bit PCM track. Windows converts each device's
//! mix format (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`).
//!
//! Every packet carries the QPC time of its first frame, the clock the capture frames use, so
//! it is placed on the video's timeline by that time. Loopback delivers packets only while
//! something plays: gaps become silence, and while nothing plays a source is kept going with
//! silence up to a little before now ([`LAG`]). The mix holds each source's frames until all
//! sources reached them, then adds them up.

use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture,
    eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::Result;

/// Frames per second.
pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
/// Bytes per frame (two 16-bit samples).
pub const BLOCK: u32 = 4;
/// 100 ns units per second, the unit of QPC positions and sample times.
const SECOND: i64 = 10_000_000;
/// The capture buffer: packets wait here between two drains.
const BUFFER: i64 = SECOND;
/// Silence is added only up to this long before now: a packet still in the buffer may
/// cover that time.
pub const LAG: i64 = SECOND / 5;
/// A packet this far from where the track is (in frames, 20 ms) moves the track: silence
/// before a later one, a cut for an earlier one. Closer, it is appended as it is.
const SLACK: i64 = RATE as i64 / 50;

/// Frames from the start of the timeline to `time` (100 ns units).
pub fn frames_at(time: i64) -> i64 {
    (i128::from(time) * i128::from(RATE) / i128::from(SECOND)) as i64
}

/// Time (100 ns units) of frame `frames`.
pub fn time_of(frames: i64) -> i64 {
    (i128::from(frames) * i128::from(SECOND) / i128::from(RATE)) as i64
}

/// Where a packet goes on the track. `written` is the track's length in frames, `start`
/// where the packet's first frame belongs and `frames` its length. Returns the silence to
/// add before it and the frames to drop from its start.
pub fn place(written: i64, start: i64, frames: i64) -> (i64, i64) {
    if start > written + SLACK {
        (start - written, 0)
    } else if written > start + SLACK {
        (0, (written - start).min(frames))
    } else {
        (0, 0)
    }
}

/// Adds up the sources' samples, clipping at the 16-bit range.
pub fn mix_samples(sources: &[&[i16]], len: usize) -> Vec<i16> {
    (0..len)
        .map(|i| {
            let sum: i32 = sources.iter().map(|s| i32::from(s[i])).sum();
            sum.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// What the default output device plays.
    System,
    /// The default microphone.
    Microphone,
}

impl Endpoint {
    pub fn name(self) -> &'static str {
        match self {
            Endpoint::System => "system sound",
            Endpoint::Microphone => "microphone",
        }
    }
}

/// One device's sound, placed on the timeline.
pub struct Source {
    endpoint: Endpoint,
    /// None once the device failed (unplugged, switched off): the source goes on silent.
    device: Option<(IAudioClient, IAudioCaptureClient)>,
    /// Frames placed so far.
    written: i64,
    /// Why the device stopped.
    lost: Option<String>,
}

impl Source {
    /// Starts capturing the default device of `endpoint`. Needs COM on this thread.
    pub fn start(endpoint: Endpoint) -> Result<Self> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * BLOCK,
            nBlockAlign: BLOCK as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let (flow, loopback) = match endpoint {
            Endpoint::System => (eRender, AUDCLNT_STREAMFLAGS_LOOPBACK),
            Endpoint::Microphone => (eCapture, 0),
        };
        // SAFETY: COM is initialized on the recorder worker; the format outlives Initialize,
        // and every interface comes from the call before it.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(flow, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                loopback
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER,
                0,
                &format,
                None,
            )?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                endpoint,
                device: Some((client, capture)),
                written: 0,
                lost: None,
            })
        }
    }

    /// The samples placed since the last call, from where the source stood. `origin` is the
    /// QPC time (100 ns units) of the timeline's start, `now` the current one. A device error
    /// ends the capture (`lost`); the source goes on with silence.
    fn drain(&mut self, origin: i64, now: i64, out: &mut Vec<i16>) {
        if let Some((_, capture)) = &self.device
            && let Err(e) = self.read(capture.clone(), origin, out)
        {
            self.lost = Some(format!("{} stopped: {e}", self.endpoint.name()));
            self.device = None;
        }
        // Nothing playing: keep the source going with silence.
        let quiet = frames_at(now - origin - LAG) - self.written;
        if quiet > 0 {
            out.resize(out.len() + (quiet * i64::from(CHANNELS)) as usize, 0);
            self.written += quiet;
        }
    }

    /// Appends the waiting packets to `out`, each where its time puts it.
    fn read(
        &mut self,
        capture: IAudioCaptureClient,
        origin: i64,
        out: &mut Vec<i16>,
    ) -> Result<()> {
        let channels = CHANNELS as usize;
        // SAFETY: the buffer GetBuffer returns holds `frames` frames of the requested
        // format until the matching ReleaseBuffer.
        unsafe {
            while capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let start = frames_at(qpc as i64 - origin);
                let count = i64::from(frames);
                let (silence, skip) = place(self.written, start, count);
                out.resize(out.len() + silence as usize * channels, 0);
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    out.resize(out.len() + (count - skip) as usize * channels, 0);
                } else {
                    // The format is 16-bit PCM, so the buffer is 2-byte aligned.
                    let samples =
                        std::slice::from_raw_parts(data.cast::<i16>(), frames as usize * channels);
                    out.extend_from_slice(&samples[skip as usize * channels..]);
                }
                self.written += silence + count - skip;
                capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Some((client, _)) = &self.device {
            // SAFETY: the client was started in `start`.
            let _ = unsafe { client.Stop() };
        }
    }
}

/// The recording's sound track: its sources added up.
pub struct Mix {
    sources: Vec<Source>,
    /// Per source, samples placed but not mixed yet. Each starts at frame `mixed`.
    pending: Vec<Vec<i16>>,
    /// Frames on the track so far.
    mixed: i64,
}

impl Mix {
    /// None without sources.
    pub fn new(sources: Vec<Source>) -> Option<Self> {
        if sources.is_empty() {
            return None;
        }
        Some(Self {
            pending: vec![Vec::new(); sources.len()],
            sources,
            mixed: 0,
        })
    }

    /// Why a source stopped part way, once.
    pub fn lost(&mut self) -> Option<String> {
        self.sources.iter_mut().find_map(|s| s.lost.take())
    }

    /// The track from where it stood: the PCM every source reached, its time and its length
    /// (100 ns units), or None when there is nothing new. See [`Source::drain`].
    pub fn drain(&mut self, origin: i64, now: i64) -> Option<(Vec<u8>, i64, i64)> {
        for (source, pending) in self.sources.iter_mut().zip(&mut self.pending) {
            source.drain(origin, now, pending);
        }
        let len = self.pending.iter().map(Vec::len).min().unwrap_or(0);
        let len = len - len % CHANNELS as usize;
        if len == 0 {
            return None;
        }
        let ready: Vec<&[i16]> = self.pending.iter().map(|p| &p[..len]).collect();
        let samples = mix_samples(&ready, len);
        for pending in &mut self.pending {
            pending.drain(..len);
        }
        let time = time_of(self.mixed);
        self.mixed += (len / CHANNELS as usize) as i64;
        let pcm = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        Some((pcm, time, time_of(self.mixed) - time))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_placed_by_their_time() {
        // On time, or off by less than 20 ms: appended as it is.
        assert_eq!(place(4800, 4800, 480), (0, 0));
        assert_eq!(place(4800, 4800 + SLACK, 480), (0, 0));
        assert_eq!(place(4800, 4800 - SLACK, 480), (0, 0));
        // Later: silence first. Earlier: its start is cut, at most all of it.
        assert_eq!(place(4800, 9600, 480), (4800, 0));
        assert_eq!(place(4800, 3000, 2400), (0, 1800));
        assert_eq!(place(4800, -48_000, 480), (0, 480));
    }

    #[test]
    fn frames_and_times_convert_both_ways() {
        assert_eq!(frames_at(SECOND), i64::from(RATE));
        assert_eq!(time_of(i64::from(RATE) / 2), SECOND / 2);
        assert_eq!(frames_at(-SECOND), -i64::from(RATE));
    }

    #[test]
    fn sources_add_up_and_clip() {
        let a = [1000, -1000, 30_000, -30_000];
        let b = [500, 500, 10_000, -10_000];
        assert_eq!(mix_samples(&[&a, &b], 4), [1500, -500, 32_767, -32_768]);
        assert_eq!(mix_samples(&[&a], 2), [1000, -1000]);
    }
}
