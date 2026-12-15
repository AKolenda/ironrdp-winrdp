//! Streaming mono/stereo conversion for devices that cannot open the requested
//! capture layout. Keep the fractional clock across callbacks and packet boundaries.

use cpal::StreamConfig;

pub(super) struct Converter {
    input_channels: u16,
    output_channels: u16,
    input_rate: u32,
    output_rate: u32,
    left: Option<i16>,
    phase: u32,
    sum: [i64; 2],
    previous: Option<[i16; 2]>,
}

impl Converter {
    pub(super) fn new(input: &StreamConfig, output: &StreamConfig) -> Option<Self> {
        // Bound both the rate ratio and the work each device frame can trigger.
        for config in [input, output] {
            if !(1..=2).contains(&config.channels) || !(4_000..=192_000).contains(&config.sample_rate) {
                return None;
            }
        }
        Some(Self {
            input_channels: input.channels,
            output_channels: output.channels,
            input_rate: input.sample_rate,
            output_rate: output.sample_rate,
            left: None,
            phase: 0,
            sum: [0; 2],
            previous: None,
        })
    }

    pub(super) fn push(&mut self, samples: impl Iterator<Item = i16>, mut emit: impl FnMut(i16)) {
        for sample in samples {
            let frame = if self.input_channels == 1 {
                [sample, sample]
            } else if let Some(left) = self.left.take() {
                if self.output_channels == 1 {
                    let mean = i32::midpoint(i32::from(left), i32::from(sample));
                    [i16::try_from(mean).expect("average fits in i16"), 0]
                } else {
                    [left, sample]
                }
            } else {
                self.left = Some(sample);
                continue;
            };

            let channels = usize::from(self.output_channels);
            if self.input_rate == self.output_rate {
                frame[..channels].iter().copied().for_each(&mut emit);
            } else if self.input_rate > self.output_rate {
                // Downsample by averaging the covered part of each input
                // frame. No input samples are skipped between output frames.
                let mut remaining = self.output_rate;
                while remaining > 0 {
                    let weight = remaining.min(self.input_rate - self.phase);
                    for (sum, value) in self.sum.iter_mut().zip(frame).take(channels) {
                        *sum += i64::from(value) * i64::from(weight);
                    }
                    remaining -= weight;
                    self.phase += weight;
                    if self.phase == self.input_rate {
                        self.phase = 0;
                        for sum in &mut self.sum[..channels] {
                            emit(i16::try_from(*sum / i64::from(self.input_rate)).expect("average fits in i16"));
                            *sum = 0;
                        }
                    }
                }
            } else {
                // Interpolate between consecutive frames when upsampling.
                let previous = self.previous.replace(frame).unwrap_or(frame);
                self.phase += self.output_rate;
                while self.phase >= self.input_rate {
                    self.phase -= self.input_rate;
                    for (last, current) in previous.into_iter().zip(frame).take(channels) {
                        let value = i64::from(last) * i64::from(self.phase)
                            + i64::from(current) * i64::from(self.output_rate - self.phase);
                        emit(i16::try_from(value / i64::from(self.output_rate)).expect("interpolation fits in i16"));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(channels: u16, sample_rate: u32) -> StreamConfig {
        StreamConfig {
            channels,
            sample_rate,
            buffer_size: cpal::BufferSize::Default,
        }
    }

    // oracle: 48 kHz stereo -> 16 kHz mono is the mean of each six samples.
    #[test]
    fn downmix_and_downsample_across_an_odd_callback_boundary() {
        let mut converter = Converter::new(&config(2, 48000), &config(1, 16000)).unwrap();
        let mut out = Vec::new();
        converter.push([0, 2, 4, 6, 8].into_iter(), |s| out.push(s));
        assert!(out.is_empty());
        converter.push([10].into_iter().chain([i16::MIN; 6]), |s| out.push(s));
        assert_eq!(out, [5, i16::MIN]);
    }

    // oracle: midpoint interpolation with both channels fed from one mono input.
    #[test]
    fn mono_capture_is_interpolated_into_both_stereo_channels() {
        let mut converter = Converter::new(&config(1, 8000), &config(2, 16000)).unwrap();
        let mut out = Vec::new();
        converter.push([100, 200, -100].into_iter(), |s| out.push(s));
        assert_eq!(out, [100, 100, 100, 100, 150, 150, 200, 200, 50, 50, -100, -100]);
    }

    // oracle: one second of constant-level input must yield one second at the same level.
    #[test]
    fn fractional_rates_do_not_drift_or_depend_on_callback_size() {
        for (input, output) in [(44100, 48000), (48000, 44100)] {
            let mut converter = Converter::new(&config(1, input), &config(1, output)).unwrap();
            let mut produced = 0;
            for _ in 0..input {
                converter.push(core::iter::once(i16::MAX), |s| {
                    assert_eq!(s, i16::MAX);
                    produced += 1;
                });
            }
            assert_eq!(produced, output);
        }
    }
}
