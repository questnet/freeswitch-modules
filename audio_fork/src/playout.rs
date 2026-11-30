//! Server audio played to the caller (bidirectional audio).
//!
//! The socket task turns inbound binary frames into samples with [`Prebuffer`], and the media
//! write-replace callback mixes them into outgoing frames with [`Playout`].

use std::collections::VecDeque;
use std::mem;

use parking_lot::Mutex;

/// Samples held before the first release (160 ms at 8 kHz, 80 ms at 16 kHz) so playout does not
/// start on a few samples and immediately run dry between network chunks.
const FIRST_RELEASE: usize = 320 * 4;
/// Samples held before each later release while the playout buffer still holds audio, keeping it
/// fed with lower latency.
const LATER_RELEASE: usize = 320 * 2;

/// Inbound L16 bytes collected until there is enough to release as resampler-sized chunks.
#[derive(Debug)]
pub struct Prebuffer {
    held: Vec<i16>,
    /// Leading byte of a sample split across two WebSocket frames; `None` when aligned.
    set_aside: Option<u8>,
    /// Server samples required before the next release.
    threshold: usize,
    /// Server samples per codec sample when downsampling, otherwise 1.
    factor: usize,
}

impl Prebuffer {
    pub fn new(server_rate: u32, codec_rate: u32) -> Self {
        assert!(codec_rate > 0, "codec rate must be positive");
        let factor = if server_rate > codec_rate {
            (server_rate / codec_rate) as usize
        } else {
            1
        };
        Prebuffer {
            held: Vec::new(),
            set_aside: None,
            threshold: FIRST_RELEASE * factor,
            factor,
        }
    }

    /// Drops held samples and any split byte so a killed stream never precedes the next one.
    pub fn reset(&mut self) {
        self.held.clear();
        self.set_aside = None;
    }

    /// Adds a binary frame and returns a whole multiple of `factor` samples once the release
    /// threshold is reached, keeping any remainder for the next release.
    pub fn push(&mut self, mut bytes: &[u8]) -> Option<Vec<i16>> {
        if let Some(first) = self.set_aside
            && let Some((&second, tail)) = bytes.split_first()
        {
            self.set_aside = None;
            self.held.push(i16::from_le_bytes([first, second]));
            bytes = tail;
        }
        let (pairs, rem) = bytes.as_chunks::<2>();
        self.held
            .extend(pairs.iter().map(|p| i16::from_le_bytes(*p)));
        if let [odd] = rem {
            self.set_aside = Some(*odd);
        }
        if self.held.len() < self.threshold {
            return None;
        }
        self.threshold = LATER_RELEASE * self.factor;
        let whole = self.held.len() / self.factor * self.factor;
        let rest = self.held.split_off(whole);
        Some(mem::replace(&mut self.held, rest))
    }
}

/// Unbounded queue of resampled playout samples shared between the socket task and the media
/// write-replace callback. Long streamed utterances arrive faster than real time.
#[derive(Debug, Default)]
pub struct Playout {
    buffer: Mutex<VecDeque<i16>>,
}

impl Playout {
    pub fn append(&self, samples: &[i16]) {
        self.buffer.lock().extend(samples);
    }

    /// Clears pending playout audio immediately so frames appended after `killAudio` belong to the
    /// next stream.
    pub fn clear(&self) {
        self.buffer.lock().clear();
    }

    /// Mixes buffered playout samples into an outgoing frame and returns whether any samples were
    /// mixed.
    ///
    /// Never blocks the media thread. If the socket task holds the buffer lock, the frame passes
    /// untouched and the samples wait for the next callback.
    pub fn mix_into(&self, frame: &mut [i16]) -> bool {
        let Some(mut buffer) = self.buffer.try_lock() else {
            return false;
        };
        let n = frame.len().min(buffer.len());
        if n == 0 {
            return false;
        }
        for (out, sample) in frame.iter_mut().zip(buffer.drain(..n)) {
            *out = out.saturating_add(sample);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Any split of a byte stream across frames yields the same samples in order, including
        /// when downsampling leaves remainders in the prebuffer.
        #[test]
        fn any_split_yields_the_same_samples(
            server_rate in prop::sample::select(&[8000u32, 16000, 24000, 48000][..]),
            samples in prop::collection::vec(any::<i16>(), 0..6000),
            cuts in prop::collection::vec(any::<prop::sample::Index>(), 0..40),
        ) {
            let stream = bytes(&samples);
            let mut cuts: Vec<usize> = cuts.iter().map(|c| c.index(stream.len() + 1)).collect();
            cuts.extend([0, stream.len()]);
            cuts.sort();
            let mut prebuffer = Prebuffer::new(server_rate, 8000);
            let mut out = Vec::new();
            for w in cuts.windows(2) {
                out.extend(prebuffer.push(&stream[w[0]..w[1]]).unwrap_or_default());
            }
            out.extend(&prebuffer.held);
            prop_assert_eq!(out, samples);
        }
    }

    #[test]
    fn first_release_waits_for_four_frames_later_ones_for_two() {
        // 16 kHz from the server to an 8 kHz codec: factor 2.
        let mut prebuffer = Prebuffer::new(16000, 8000);
        assert_eq!(prebuffer.push(&bytes(&[1; 2559])), None);
        // 2560 + 1 held: the odd sample waits because releases are whole multiples of factor.
        assert_eq!(prebuffer.push(&bytes(&[1; 2])).map(|r| r.len()), Some(2560));
        assert_eq!(prebuffer.push(&bytes(&[1; 1278])), None);
        assert_eq!(prebuffer.push(&bytes(&[1; 1])).map(|r| r.len()), Some(1280));
    }

    #[test]
    fn mixing_saturates() {
        let playout = Playout::default();
        playout.append(&[30000, -30000, 5]);
        let mut frame = [10000, -10000, 5, 7];
        assert!(playout.mix_into(&mut frame));
        assert_eq!(frame, [i16::MAX, i16::MIN, 10, 7]);
    }

    #[test]
    fn a_busy_buffer_passes_the_frame_and_keeps_the_samples() {
        let playout = Playout::default();
        playout.append(&[1, 2]);
        let mut frame = [0; 2];
        {
            let _task = playout.buffer.lock();
            assert!(!playout.mix_into(&mut frame));
        }
        assert_eq!(frame, [0, 0]);
        assert!(playout.mix_into(&mut frame));
        assert_eq!(frame, [1, 2]);
    }

    #[test]
    fn empty_buffer_leaves_the_frame_untouched() {
        let playout = Playout::default();
        let mut frame = [10, -20];
        assert!(!playout.mix_into(&mut frame));
        assert_eq!(frame, [10, -20]);
    }

    fn bytes(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }
}
