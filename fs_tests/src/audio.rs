//! PCM audio decoding and verification helpers for captured and recorded L16 streams.

/// Decodes little-endian L16 bytes into signed 16-bit samples.
pub fn samples(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| i16::from_le_bytes(*s))
        .collect()
}

/// Extracts one channel from interleaved PCM samples.
pub fn channel(samples: &[i16], channels: usize, index: usize) -> Vec<i16> {
    samples
        .iter()
        .skip(index)
        .step_by(channels)
        .copied()
        .collect()
}

/// From where the counter starts, every sample is one more than the one before: nothing was
/// dropped, repeated or reordered. Samples of -1 are skipped: that is FreeSWITCH's silence
/// before playback and the comfort-noise frames mod_loopback inserts when the other leg is a
/// little late (the counter only reaches -1 after 65535 samples). Silence after it is where
/// the counter ended. Returns how many counter samples there were.
pub fn assert_counter(samples: &[i16]) -> usize {
    let consecutive = |w: &[i16]| w.windows(2).all(|p| p[1] == p[0].wrapping_add(1));
    let start = samples
        .windows(16)
        .position(consecutive)
        .unwrap_or_else(|| {
            let head = &samples[..samples.len().min(32)];
            panic!("no counter in {} samples, starting {head:?}", samples.len())
        });
    let mut counter: Vec<i16> = samples[start..]
        .iter()
        .copied()
        .filter(|&s| s != -1)
        .collect();
    let end = counter.iter().rposition(|&s| s != 0).map_or(0, |i| i + 1);
    counter.truncate(end);
    for (i, pair) in counter.windows(2).enumerate() {
        let around = &counter[i.saturating_sub(10)..(i + 30).min(counter.len())];
        assert_eq!(
            pair[1],
            pair[0].wrapping_add(1),
            "gap after counter sample {i} of {}: {around:?}",
            counter.len()
        );
    }
    counter.len()
}

/// Estimates the dominant tone frequency in Hz from zero crossings between leading and trailing
/// silence.
pub fn frequency(samples: &[i16], rate: u32) -> f64 {
    let loud = |s: &i16| s.unsigned_abs() > 1000;
    let start = samples.iter().position(loud).expect("only silence");
    let end = samples.iter().rposition(loud).unwrap() + 1;
    let tone = &samples[start..end];
    let crossings = tone.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
    crossings as f64 / 2.0 / (tone.len() as f64 / rate as f64)
}
