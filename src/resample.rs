//! A small resampler that absorbs clock drift on the receiving side.
//!
//! The two machines' audio clocks never run at exactly the same rate. If the
//! receiver played back exactly what arrived, its buffer would slowly fill up
//! or run dry and click every so often. So for every output frame the reader
//! consumes `ratio` input frames instead, with `ratio` within a fraction of a
//! percent of 1. That is a tiny pitch shift, far too small to hear.
//!
//! This is a windowed-sinc (polyphase) design: 48 taps, a table of 512
//! fractional phases, linear interpolation between neighbouring phases. The
//! table is computed once at start-up, so there are no data files.

/// Number of filter taps per output frame.
const TAPS: usize = 48;
/// Number of fractional phases in the table.
const PHASES: usize = 512;
const PHASE_BITS: u32 = 9;
/// Filter cutoff as a fraction of Nyquist. Anything below 1 keeps the filter
/// alias-free while the rate strays either way.
const CUTOFF: f64 = 0.92;
const PHASE_MASK: u64 = (1 << 32) - 1;

/// Input frames the output runs ahead of the window start: the filter is
/// centred on its input, and this is the distance to its centre.
pub const GROUP_DELAY: usize = TAPS / 2 - 1;
/// Input frames each output frame's filter window spans.
pub const WINDOW: usize = TAPS;

pub struct Resampler {
    /// `(PHASES + 1)` rows of `TAPS` coefficients; row `p` is the filter for
    /// fractional phase `p / PHASES`.
    table: Vec<f32>,
}

impl Default for Resampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Resampler {
    pub fn new() -> Self {
        // Blackman-Harris window coefficients.
        const A0: f64 = 0.358_75;
        const A1: f64 = 0.488_29;
        const A2: f64 = 0.141_28;
        const A3: f64 = 0.011_68;

        fn sinc(x: f64) -> f64 {
            let px = std::f64::consts::PI * x;
            if px == 0.0 { 1.0 } else { px.sin() / px }
        }

        let mut table = Vec::with_capacity((PHASES + 1) * TAPS);
        for phase in 0..=PHASES {
            let p = phase as f64 / PHASES as f64;
            let mut row = [0.0f64; TAPS];
            for (k, h) in row.iter_mut().enumerate() {
                let t = k as f64 - GROUP_DELAY as f64 - p; // offset from the filter centre
                let w = t + (TAPS as f64 - 1.0) / 2.0; // window is centred on the filter
                let angle = 2.0 * std::f64::consts::PI * w / TAPS as f64;
                let window = A0 - A1 * angle.cos() + A2 * (2.0 * angle).cos() - A3 * (3.0 * angle).cos();
                *h = CUTOFF * sinc(CUTOFF * t) * window;
            }
            // Each phase must have unit gain at DC, or a steady signal would
            // ripple as the phase slides across the table.
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|h| (h / sum) as f32));
        }
        Self { table }
    }

    /// Produces `n_out` interleaved stereo frames into `out`.
    ///
    /// For each output frame the filter is centred at a fractional position
    /// in `input`, advancing by `step` (the ratio in 32.32 fixed point) each
    /// time. `phase` is the fractional part of the next position and carries
    /// over between calls. Returns the whole input frames consumed.
    ///
    /// The caller must make sure `input` is long enough for the last window:
    /// `input_frames(step, phase, n_out)` frames.
    pub fn process(
        &self,
        input: &[f32],
        out: &mut [f32],
        n_out: usize,
        step: u64,
        phase: &mut u64,
    ) -> u64 {
        let start = *phase;
        let mut acc = start;
        for frame in out[..n_out * 2].as_chunks_mut::<2>().0 {
            let at = (acc >> 32) as usize;
            let frac = acc & PHASE_MASK;
            let row = (frac >> (32 - PHASE_BITS)) as usize;
            let blend = (frac & ((1 << (32 - PHASE_BITS)) - 1)) as f32 / (1u64 << (32 - PHASE_BITS)) as f32;
            let h0 = &self.table[row * TAPS..row * TAPS + TAPS];
            let h1 = &self.table[(row + 1) * TAPS..(row + 1) * TAPS + TAPS];
            for (channel, sample) in frame.iter_mut().enumerate() {
                let mut s0 = 0.0;
                let mut s1 = 0.0;
                for k in 0..TAPS {
                    let x = input[(at + k) * 2 + channel];
                    s0 += x * h0[k];
                    s1 += x * h1[k];
                }
                *sample = s0 + (s1 - s0) * blend;
            }
            acc += step;
        }
        *phase = acc & PHASE_MASK;
        (acc >> 32) - (start >> 32)
    }
}

/// Converts a ratio (input frames per output frame) to fixed point.
pub fn ratio_to_step(ratio: f64) -> u64 {
    (ratio * 4_294_967_296.0).round() as u64
}

/// Input frames [`Resampler::process`] needs to see for `n_out` output frames.
pub fn input_frames(step: u64, phase: u64, n_out: usize) -> usize {
    let last = phase + step * (n_out as u64 - 1);
    ((last >> 32) + TAPS as u64) as usize
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const FS: f64 = 48_000.0;

    fn tone(freq: f64, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|n| {
                let v = (2.0 * std::f64::consts::PI * freq * n as f64 / FS).sin() as f32;
                [v, v]
            })
            .collect()
    }

    /// Least-squares fit of `a·sin + b·cos + c` at `freq`. Returns the fit's
    /// amplitude in dB (the input is a unit sine) and the residual's power
    /// relative to it, in dB.
    fn fit_sine(freq: f64, samples: &[f32], times: &[f64]) -> (f64, f64) {
        let mut normal = [[0.0f64; 3]; 3];
        let mut rhs = [0.0f64; 3];
        let mut energy = 0.0;
        for (&y, &t) in samples.iter().zip(times) {
            let w = 2.0 * std::f64::consts::PI * freq * t;
            let basis = [w.sin(), w.cos(), 1.0];
            for i in 0..3 {
                for j in 0..3 {
                    normal[i][j] += basis[i] * basis[j];
                }
                rhs[i] += basis[i] * f64::from(y);
            }
            energy += f64::from(y).powi(2);
        }
        // Solve the 3x3 system by Gaussian elimination.
        let mut m = normal.iter().zip(rhs).map(|(r, b)| [r[0], r[1], r[2], b]).collect::<Vec<_>>();
        for col in 0..3 {
            let pivot = (col..3).max_by(|&a, &b| m[a][col].abs().total_cmp(&m[b][col].abs())).unwrap();
            m.swap(col, pivot);
            let pivot_value = m[col][col];
            for cell in &mut m[col][col..4] {
                *cell /= pivot_value;
            }
            for r in 0..3 {
                if r != col {
                    let f = m[r][col];
                    for c in col..4 {
                        m[r][c] -= f * m[col][c];
                    }
                }
            }
        }
        let fit: Vec<f64> = times.iter().map(|&t| {
            let w = 2.0 * std::f64::consts::PI * freq * t;
            m[0][3] * w.sin() + m[1][3] * w.cos() + m[2][3]
        }).collect();
        let residual: f64 = samples.iter().zip(&fit).map(|(&y, f)| (f64::from(y) - f).powi(2)).sum();
        let amplitude_db = 10.0 * (m[0][3].powi(2) + m[1][3].powi(2)).log10();
        (amplitude_db, 10.0 * (residual / energy).log10())
    }

    #[test]
    fn passes_constant_signal_unchanged() {
        let resampler = Resampler::new();
        let input = vec![0.5; 4096 * 2];
        for (step, phase) in [(ratio_to_step(1.0), 0), (ratio_to_step(1.0007), 123), (ratio_to_step(0.998), PHASE_MASK)] {
            let mut phase = phase;
            let mut out = vec![0.0; 1024 * 2];
            resampler.process(&input, &mut out, 1024, step, &mut phase);
            assert!(out.iter().all(|s| (s - 0.5).abs() < 1e-5), "step {step} phase {phase}");
        }
    }

    #[test]
    fn keeps_tones_clean_while_drifting() {
        let resampler = Resampler::new();
        let ratio = 1.0007;
        let step = ratio_to_step(ratio);
        for (freq, limit_db) in [(1000.0, -85.0), (10_000.0, -65.0)] {
            let frames = 48_000;
            let input = tone(freq, frames);
            let n_out = (frames as f64 / ratio) as usize - 2 * TAPS;
            let mut out = vec![0.0; n_out * 2];
            let mut phase = 0;
            resampler.process(&input, &mut out, n_out, step, &mut phase);
            // Time of output frame j is (GROUP_DELAY + j * ratio) / FS; skip
            // the ends, where the window runs off the input.
            let out = &out[TAPS * 2..out.len() - TAPS * 2];
            let times: Vec<f64> = (TAPS..n_out - TAPS).map(|j| (GROUP_DELAY as f64 + j as f64 * ratio) / FS).collect();
            let left: Vec<f32> = out.as_chunks::<2>().0.iter().map(|c| c[0]).collect();
            let (_, residual_db) = fit_sine(freq, &left, &times);
            assert!(residual_db < limit_db, "{freq} Hz: residual {residual_db:.1} dB (limit {limit_db})");
        }
    }

    #[test]
    fn is_flat_in_the_passband_and_fades_at_nyquist() {
        let resampler = Resampler::new();
        for (freq, low, high) in [(10_000.0, -0.1, 0.1), (20_000.0, -1.0, 0.1), (23_000.0, f64::MIN, -10.0)] {
            let input = tone(freq, 8192);
            let n_out = 8192 - 2 * TAPS;
            let mut out = vec![0.0; n_out * 2];
            let mut phase = 0;
            resampler.process(&input, &mut out, n_out, ratio_to_step(1.0), &mut phase);
            let out = &out[TAPS * 2..out.len() - TAPS * 2];
            let times: Vec<f64> = (TAPS..n_out - TAPS).map(|j| (GROUP_DELAY + j) as f64 / FS).collect();
            let left: Vec<f32> = out.as_chunks::<2>().0.iter().map(|c| c[0]).collect();
            let (amplitude_db, _) = fit_sine(freq, &left, &times);
            assert!((low..=high).contains(&amplitude_db), "{freq} Hz: amplitude {amplitude_db:.2} dB, expected {low} to {high}");
        }
    }

    #[test]
    fn unit_ratio_advances_one_frame_per_output() {
        let resampler = Resampler::new();
        let input = tone(440.0, 2048);
        let mut out = vec![0.0; 1000 * 2];
        let mut phase = 7;
        assert_eq!(input_frames(ratio_to_step(1.0), phase, 1000), 1047);
        let consumed = resampler.process(&input, &mut out, 1000, ratio_to_step(1.0), &mut phase);
        assert_eq!(consumed, 1000);
        assert_eq!(phase, 7);
        // At ratio 1 with a whole-phase offset the output is the input, low-pass filtered.
        assert!((f64::from(out[600 * 2]) - (2.0 * std::f64::consts::PI * 440.0 * (600 + GROUP_DELAY) as f64 / FS).sin()).abs() < 1e-3);
    }
}
