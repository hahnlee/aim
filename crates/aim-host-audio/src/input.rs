//! What an input stream needs beyond its unit: AUHAL neither converts the
//! rate on capture (Apple TN2091) nor follows the user's choice of input
//! device, as the DefaultOutput unit does for output.

use std::ffi::c_void;
use std::sync::{Mutex, Once};

use crate::coreaudio::{self as ca, AudioBufferList, AudioObjectID, OSStatus};

/// Returned by [`feed`] once its frames are taken: more follow with the next
/// capture (0 frames without an error would end the stream).
const NO_MORE_NOW: OSStatus = ca::fourcc(b"more") as OSStatus;

/// Captured frames from the device's rate to the stream's.
pub(crate) struct Converter {
    converter: ca::AudioConverterRef,
    frame_bytes: usize,
    ratio: f64,
    out: Vec<u8>,
}

// SAFETY: a converter may be used from any thread, one at a time.
unsafe impl Send for Converter {}

struct Feed<'a> {
    data: &'a [u8],
    channels: u32,
    frame_bytes: usize,
}

impl Converter {
    /// From `device`'s format to `stream`'s, which differ in their rate, for
    /// captures of up to `frames` frames.
    pub(crate) fn new(
        device: &ca::AudioStreamBasicDescription,
        stream: &ca::AudioStreamBasicDescription,
        frames: usize,
    ) -> Option<Self> {
        let mut converter = std::ptr::null_mut();
        // SAFETY: two formats and a local out-parameter.
        if unsafe { ca::AudioConverterNew(device, stream, &mut converter) } != 0 {
            return None;
        }
        let ratio = stream.sample_rate / device.sample_rate;
        let frame_bytes = stream.bytes_per_frame as usize;
        // What one capture leaves in the converter comes out with the next.
        let room = (frames as f64 * ratio) as usize + 64;
        Some(Self {
            converter,
            frame_bytes,
            ratio,
            out: vec![0; room * frame_bytes],
        })
    }

    /// The frames `data` makes, some of which may be of the capture before.
    pub(crate) fn convert(&mut self, data: &[u8], channels: u32) -> &[u8] {
        let mut feed = Feed {
            data,
            channels,
            frame_bytes: self.frame_bytes,
        };
        let captured = data.len() / self.frame_bytes;
        let mut frames = ((captured as f64 * self.ratio) as usize + 64)
            .min(self.out.len() / self.frame_bytes) as u32;
        let mut list = AudioBufferList {
            count: 1,
            buffers: [ca::AudioBuffer {
                channels,
                byte_size: frames * self.frame_bytes as u32,
                data: self.out.as_mut_ptr().cast(),
            }],
        };
        // SAFETY: `feed` outlives the call, and `out` holds `frames` frames.
        let status = unsafe {
            ca::AudioConverterFillComplexBuffer(
                self.converter,
                feed_captured,
                (&mut feed as *mut Feed).cast(),
                &mut frames,
                &mut list,
                std::ptr::null_mut(),
            )
        };
        let made = if matches!(status, 0 | NO_MORE_NOW) {
            frames as usize
        } else {
            0
        };
        &self.out[..made * self.frame_bytes]
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        // SAFETY: made in `new`, and used no more.
        unsafe { ca::AudioConverterDispose(self.converter) };
    }
}

/// The converter's input: a [`Feed`]'s frames, once.
unsafe extern "C" fn feed_captured(
    _converter: ca::AudioConverterRef,
    frames: *mut u32,
    list: *mut AudioBufferList,
    _descriptions: *mut *mut c_void,
    feed: *mut c_void,
) -> OSStatus {
    // SAFETY: `convert`'s feed, and the converter's own out-parameters.
    unsafe {
        let feed = &mut *feed.cast::<Feed>();
        let data = std::mem::take(&mut feed.data);
        *frames = (data.len() / feed.frame_bytes) as u32;
        (*list).buffers[0] = ca::AudioBuffer {
            channels: feed.channels,
            byte_size: data.len() as u32,
            data: data.as_ptr().cast_mut().cast(),
        };
        if data.is_empty() { NO_MORE_NOW } else { 0 }
    }
}

/// The input device whose rate is watched.
static WATCHED: Mutex<Option<AudioObjectID>> = Mutex::new(None);

const DEFAULT_INPUT: ca::AudioObjectPropertyAddress = ca::AudioObjectPropertyAddress {
    selector: ca::DEFAULT_INPUT_DEVICE,
    scope: ca::OBJECT_SCOPE_GLOBAL,
    element: 0,
};

const RATE: ca::AudioObjectPropertyAddress = ca::AudioObjectPropertyAddress {
    selector: ca::NOMINAL_SAMPLE_RATE,
    scope: ca::OBJECT_SCOPE_GLOBAL,
    element: 0,
};

/// Call [`crate::stream::follow_input`] whenever the user's input device or
/// its rate changes, from now on.
pub(crate) fn watch() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: a listener with a static function and no client data.
        unsafe {
            ca::AudioObjectAddPropertyListener(
                ca::SYSTEM_OBJECT,
                &DEFAULT_INPUT,
                on_change,
                std::ptr::null_mut(),
            );
        }
        watch_rate();
    });
}

/// Move the rate's listener to the current input device.
fn watch_rate() {
    let mut watched = WATCHED.lock().unwrap_or_else(|e| e.into_inner());
    let current = ca::default_device(true);
    if *watched == current {
        return;
    }
    // SAFETY: as in `watch`; the one removed was added with the same
    // arguments.
    unsafe {
        if let Some(old) = *watched {
            ca::AudioObjectRemovePropertyListener(old, &RATE, on_change, std::ptr::null_mut());
        }
        if let Some(new) = current {
            ca::AudioObjectAddPropertyListener(new, &RATE, on_change, std::ptr::null_mut());
        }
    }
    *watched = current;
}

/// On CoreAudio's notification thread, which a unit being stopped or
/// disposed may wait for: the streams' locks are taken on another.
unsafe extern "C" fn on_change(
    _object: AudioObjectID,
    _count: u32,
    _addresses: *const ca::AudioObjectPropertyAddress,
    _client_data: *mut c_void,
) -> OSStatus {
    let spawned = std::thread::Builder::new()
        .name("audio-input-follow".into())
        .spawn(|| {
            watch_rate();
            crate::stream::follow_input();
        });
    if let Err(error) = spawned {
        eprintln!("audio-io: cannot follow the input device: {error}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn float(rate: u32, channels: u32) -> ca::AudioStreamBasicDescription {
        ca::AudioStreamBasicDescription {
            sample_rate: rate as f64,
            format_id: ca::FORMAT_LINEAR_PCM,
            format_flags: ca::FORMAT_FLAG_IS_PACKED | ca::FORMAT_FLAG_IS_FLOAT,
            bytes_per_packet: 4 * channels,
            frames_per_packet: 1,
            bytes_per_frame: 4 * channels,
            channels_per_frame: channels,
            bits_per_channel: 32,
            reserved: 0,
        }
    }

    /// A second of a 440 Hz tone, 10 ms at a time, stays a second of it in
    /// every channel.
    #[test]
    fn converts_between_the_rates_of_microphones() {
        for (device, stream) in [
            (24000, 48000),
            (48000, 24000),
            (16000, 48000),
            (44100, 24000),
        ] {
            for channels in [1, 2] {
                let burst = device as usize / 100;
                let (from, to) = (float(device, channels), float(stream, channels));
                let mut converter = Converter::new(&from, &to, burst).unwrap();
                let tone: Vec<u8> = (0..device)
                    .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / device as f32).sin() / 2.0)
                    .flat_map(|s| vec![s; channels as usize])
                    .flat_map(f32::to_ne_bytes)
                    .collect();
                let made: Vec<u8> = tone
                    .chunks(burst * from.bytes_per_frame as usize)
                    .flat_map(|data| converter.convert(data, channels).to_vec())
                    .collect();
                let made: Vec<f32> = made
                    .chunks_exact(4)
                    .map(|s| f32::from_ne_bytes(s.try_into().unwrap()))
                    .collect();
                for channel in 0..channels as usize {
                    let made: Vec<f32> = made
                        .iter()
                        .skip(channel)
                        .step_by(channels as usize)
                        .copied()
                        .collect();
                    let missing = stream as usize - made.len();
                    assert!(missing < stream as usize / 100, "{missing} missing");
                    let crossings = made
                        .windows(2)
                        .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
                        .count();
                    assert!((434..=441).contains(&crossings), "{crossings} Hz");
                    let peak = made.iter().fold(0f32, |peak, s| peak.max(s.abs()));
                    assert!((0.45..0.55).contains(&peak), "peak {peak}");
                }
            }
        }
    }
}
