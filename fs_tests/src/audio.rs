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

/// Checks that from where the counter starts, every sample is one more than the one before, so
/// nothing was dropped, repeated or reordered, and returns how many counter samples there were.
///
/// Samples of -1 are FreeSWITCH's silence before playback and the comfort-noise frames
/// mod_loopback inserts when the other leg is a little late. They are skipped, except for the one
/// -1 the counter itself produces when it wraps from -2 to 0. Silence after the counter is where
/// it ended.
pub fn assert_counter(samples: &[i16]) -> usize {
    let consecutive = |w: &[i16]| w.windows(2).all(|p| p[1] == p[0].wrapping_add(1));
    let start = samples
        .windows(16)
        .position(consecutive)
        .unwrap_or_else(|| {
            let head = &samples[..samples.len().min(32)];
            panic!("no counter in {} samples, starting {head:?}", samples.len())
        });
    let mut counter: Vec<i16> = Vec::with_capacity(samples.len() - start);
    for &s in &samples[start..] {
        if s != -1 || counter.last() == Some(&-2) {
            counter.push(s);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assert_counter_handles_wrap_through_minus_one_with_comfort_noise() {
        let mut plain_wrap: Vec<i16> = (-30i16..=30).collect();
        // Comfort-noise burst mid-stream away from the wrap point.
        plain_wrap.splice(40..40, [-1; 160]);
        assert_eq!(assert_counter(&plain_wrap), 61);

        // Comfort-noise burst colliding with the -2 -> -1 -> 0 wrap point.
        let mut wrap_with_noise: Vec<i16> = (-30i16..=30).collect();
        wrap_with_noise.splice(29..29, [-1; 160]);
        assert_eq!(assert_counter(&wrap_with_noise), 61);
    }

    #[test]
    #[should_panic(expected = "gap after counter sample")]
    fn assert_counter_catches_drop_before_minus_one() {
        let mut dropped: Vec<i16> = (-30i16..=30).collect();
        // Drop -2 (index 28), leaving -3 -> -1 -> 0.
        dropped.remove(28);
        assert_counter(&dropped);
    }

    #[test]
    #[should_panic(expected = "gap after counter sample")]
    fn assert_counter_catches_drop_after_minus_one() {
        let mut dropped: Vec<i16> = (-30i16..=30).collect();
        // Drop 0 (index 30), leaving -2 -> -1 -> 1.
        dropped.remove(30);
        assert_counter(&dropped);
    }
}
