//! Independent Intel/DVI IMA-ADPCM stereo blocks. Predictors are little-endian,
//! with the left channel in the low nibble and the right in the high nibble.

const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45,
    50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230,
    253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963,
    1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272, 2499, 2749, 3024,
    3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623,
    27086, 29794, 32767,
];
const INDEX_CHANGE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

struct Channel {
    predictor: i32,
    index: usize,
}

impl Channel {
    fn start(samples: &[i16], header: &mut Vec<u8>) -> Self {
        let predictor = i32::from(samples[0]);
        // Estimate the starting step from the first delta to avoid a cold-start ramp.
        let delta = samples.get(2).map_or(0, |&s| (i32::from(s) - predictor).abs());
        let index = STEPS.partition_point(|&step| step < delta).min(88);
        header.extend_from_slice(&samples[0].to_le_bytes());
        header.extend_from_slice(&[index as u8, 0]);
        Self { predictor, index }
    }

    fn from_header(header: &[u8]) -> Self {
        Self {
            predictor: i32::from(i16::from_le_bytes([header[0], header[1]])),
            index: usize::from(header[2]),
        }
    }

    fn encode(&mut self, sample: i16) -> u8 {
        let delta = i32::from(sample) - self.predictor;
        let mut code = if delta < 0 { 8 } else { 0 };
        let mut remaining = delta.abs();
        let step = STEPS[self.index];
        for (bit, threshold) in [(4, step), (2, step >> 1), (1, step >> 2)] {
            if remaining >= threshold {
                remaining -= threshold;
                code |= bit;
            }
        }
        self.decode(code);
        code
    }

    fn decode(&mut self, code: u8) -> i16 {
        let step = STEPS[self.index];
        let mut delta = step >> 3;
        if code & 4 != 0 {
            delta += step;
        }
        if code & 2 != 0 {
            delta += step >> 1;
        }
        if code & 1 != 0 {
            delta += step >> 2;
        }
        self.predictor += if code & 8 == 0 { delta } else { -delta };
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.index = (self.index as i32 + INDEX_CHANGE[usize::from(code)]).clamp(0, 88) as usize;
        self.predictor as i16
    }
}

/// Ignore a trailing unpaired sample. Empty input produces no block.
pub fn encode_stereo_i16(interleaved_lr: &[i16]) -> Vec<u8> {
    let frames = interleaved_lr.len() / 2;
    if frames == 0 {
        return Vec::new();
    }
    let samples = &interleaved_lr[..frames * 2];
    let mut encoded = Vec::with_capacity(frames + 7);
    let mut left = Channel::start(samples, &mut encoded);
    let mut right = Channel::start(&samples[1..], &mut encoded);
    for pair in samples[2..].as_chunks::<2>().0 {
        encoded.push(left.encode(pair[0]) | (right.encode(pair[1]) << 4));
    }
    encoded
}

/// Reject malformed blocks before allocating output or indexing the step table.
pub fn decode_stereo_i16(encoded: &[u8], samples_per_channel: usize) -> Vec<i16> {
    if encoded.len() < 8
        || encoded.len() - 7 != samples_per_channel
        || encoded[2] > 88
        || encoded[6] > 88
    {
        return Vec::new();
    }
    let mut left = Channel::from_header(encoded);
    let mut right = Channel::from_header(&encoded[4..]);
    let mut pcm = Vec::with_capacity(samples_per_channel * 2);
    pcm.extend_from_slice(&[left.predictor as i16, right.predictor as i16]);
    for &byte in &encoded[8..] {
        pcm.push(left.decode(byte & 15));
        pcm.push(right.decode(byte >> 4));
    }
    pcm
}

pub fn f32_to_i16_interleaved(samples: &[f32]) -> Vec<i16> {
    samples.iter().map(|s| (s * 32768.0).round() as i16).collect()
}

pub fn i16_to_f32_interleaved(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|&s| f32::from(s) / 32768.0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_quality_and_independent_packets() {
        for offset in [0, 480, 1440] {
            let mut signal = Vec::new();
            for i in offset..offset + 480 {
                let phase = std::f32::consts::TAU * 440.0 * i as f32 / 48000.0;
                signal.extend_from_slice(&[0.7 * phase.sin(), 0.7 * (2.0 * phase).sin()]);
            }
            let pcm = f32_to_i16_interleaved(&signal);
            let block = encode_stereo_i16(&pcm);
            assert_eq!(block.len(), 487);
            let decoded = decode_stereo_i16(&block, 480);
            assert_eq!(decoded.len(), pcm.len());
            assert_eq!(&decoded[..2], &pcm[..2]);
            for ch in 0..2 {
                let mut power = 0.0;
                let mut noise = 0.0;
                for i in (ch..pcm.len()).step_by(2) {
                    let sample = f64::from(pcm[i]);
                    power += sample.powi(2);
                    noise += (sample - f64::from(decoded[i])).powi(2);
                }
                let snr = 10.0 * (power / noise).log10();
                assert!(snr > 25.0, "channel {ch}: {snr} dB");
            }
        }
    }

    #[test]
    fn boundary_samples_and_invalid_blocks() {
        let pcm = [i16::MIN, i16::MAX];
        assert_eq!(f32_to_i16_interleaved(&i16_to_f32_interleaved(&pcm)), pcm);
        let mut block = encode_stereo_i16(&pcm);
        assert_eq!(block, [0, 128, 0, 0, 255, 127, 0, 0]);
        assert_eq!(decode_stereo_i16(&block, 1), pcm);
        assert!(decode_stereo_i16(&block, usize::MAX).is_empty());
        assert!(decode_stereo_i16(&block[..7], 1).is_empty());
        block[6] = 89;
        assert!(decode_stereo_i16(&block, 1).is_empty());
        assert!(encode_stereo_i16(&[1]).is_empty());
        assert_eq!(decode_stereo_i16(&[0, 0, 0, 0, 0, 0, 0, 0, 0xf7], 2), [0, 0, 11, -11]);
    }
}
