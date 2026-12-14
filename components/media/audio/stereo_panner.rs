/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::f32::consts::PI;

use malloc_size_of_derive::MallocSizeOf;

use crate::audio_node::{AudioNodeEngine, AudioNodeType, BlockInfo, ChannelInfo};
use crate::block::{Chunk, FRAMES_PER_BLOCK, Tick};
use crate::param::{Param, ParamType};

#[derive(Copy, Clone, Debug, MallocSizeOf)]
pub struct StereoPannerOptions {
    pub pan: f32,
}

impl Default for StereoPannerOptions {
    fn default() -> Self {
        StereoPannerOptions { pan: 0. }
    }
}

#[derive(AudioNodeCommon)]
pub(crate) struct StereoPannerNode {
    channel_info: ChannelInfo,
    pan: Param,
}

impl StereoPannerNode {
    pub fn new(options: StereoPannerOptions, channel_info: ChannelInfo) -> Self {
        Self {
            channel_info,
            pan: Param::new(options.pan),
        }
    }

    pub fn update_parameters(&mut self, info: &BlockInfo, tick: Tick) -> bool {
        self.pan.update(info, tick)
    }
}

#[inline]
fn pan_gains(pan: f32, mono: bool) -> (f32, f32, f32) {
    // https://webaudio.github.io/web-audio-api/#stereopanner-algorithm
    // clamp pan to [-1, 1]
    let pan = pan.clamp(-1., 1.);

    let x = if mono {
        (pan + 1.) / 2.
    } else if pan <= 0. {
        pan + 1.
    } else {
        pan
    };
    let x = x * PI / 2.;

    let mut gain_l = x.cos();
    let mut gain_r = x.sin();
    // 9. * PI / 2 is often slightly negative, clamp
    if gain_l <= 0. {
        gain_l = 0.;
    }
    if gain_r <= 0. {
        gain_r = 0.;
    }
    (pan, gain_l, gain_r)
}

impl AudioNodeEngine for StereoPannerNode {
    fn node_type(&self) -> AudioNodeType {
        AudioNodeType::StereoPannerNode
    }

    fn process(&mut self, mut inputs: Chunk, info: &BlockInfo) -> Chunk {
        debug_assert!(inputs.len() == 1);

        {
            let block = &mut inputs.blocks[0];

            if block.is_silence() {
                self.update_parameters(info, Tick(0));
                if self.pan.has_pending_events() {
                    for frame in 1..FRAMES_PER_BLOCK.0 {
                        self.update_parameters(info, Tick(frame));
                    }
                }
                if block.chan_count() == 1 {
                    block.repeat(2);
                }
                return inputs;
            }

            block.explicit_repeat();

            let mono = if block.chan_count() == 1 {
                block.resize_silence(2);
                true
            } else {
                debug_assert!(block.chan_count() == 2);
                false
            };

            let (l, r) = block.data_mut().split_at_mut(FRAMES_PER_BLOCK.0 as usize);
            self.update_parameters(info, Tick(0));
            let (mut pan, mut gain_l, mut gain_r) = pan_gains(self.pan.value(), mono);
            for frame in 0..FRAMES_PER_BLOCK.0 {
                if frame > 0 && self.update_parameters(info, Tick(frame)) {
                    (pan, gain_l, gain_r) = pan_gains(self.pan.value(), mono);
                }

                let index = frame as usize;
                if mono {
                    let input = l[index];
                    l[index] = input * gain_l;
                    r[index] = input * gain_r;
                } else if pan <= 0. {
                    l[index] += r[index] * gain_l;
                    r[index] *= gain_r;
                } else {
                    r[index] += l[index] * gain_r;
                    l[index] *= gain_l;
                }
            }
        }

        inputs
    }

    fn input_count(&self) -> u32 {
        1
    }

    fn get_param(&mut self, id: ParamType) -> &mut Param {
        match id {
            ParamType::Pan => &mut self.pan,
            _ => panic!("Unknown param {:?} for PannerNode", id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_node::{AudioNodeMessage, ChannelInfo};
    use crate::block::{Block, FRAMES_PER_BLOCK_USIZE};
    use crate::param::{RampKind, UserAutomationEvent};

    fn test_info() -> BlockInfo {
        BlockInfo {
            sample_rate: 44100.,
            frame: Tick(0),
            time: 0.,
        }
    }

    fn reference_pan(pan: f32, mono: bool, l_in: f32, r_in: f32) -> (f32, f32) {
        let (p, gl, gr) = pan_gains(pan, mono);
        if mono {
            (l_in * gl, l_in * gr)
        } else if p <= 0. {
            (l_in + r_in * gl, r_in * gr)
        } else {
            (l_in * gl, r_in + l_in * gr)
        }
    }

    #[test]
    fn constant_pan_matches_reference_for_mono_and_stereo() {
        for &pan in &[-1.0_f32, -0.5, 0.0, 0.5, 1.0] {
            let mut node =
                StereoPannerNode::new(StereoPannerOptions { pan }, ChannelInfo::default());
            let mut buf = vec![0.0_f32; FRAMES_PER_BLOCK_USIZE];
            for (i, s) in buf.iter_mut().enumerate() {
                *s = (i as f32 + 1.0) * 0.01;
            }
            let out = node.process(Chunk::new(Block::for_vec(buf.clone())), &test_info());
            let l_out = out.blocks[0].data_chan(0);
            let r_out = out.blocks[0].data_chan(1);
            for i in 0..FRAMES_PER_BLOCK_USIZE {
                let (exp_l, exp_r) = reference_pan(pan, true, buf[i], 0.0);
                assert!((l_out[i] - exp_l).abs() < 1e-6);
                assert!((r_out[i] - exp_r).abs() < 1e-6);
            }

            let mut node =
                StereoPannerNode::new(StereoPannerOptions { pan }, ChannelInfo::default());
            let mut st = vec![0.0_f32; FRAMES_PER_BLOCK_USIZE * 2];
            for i in 0..FRAMES_PER_BLOCK_USIZE {
                st[i] = 0.25 + i as f32 * 0.001;
                st[FRAMES_PER_BLOCK_USIZE + i] = -0.5 + i as f32 * 0.002;
            }
            let out = node.process(Chunk::new(Block::for_vec(st.clone())), &test_info());
            let l_out = out.blocks[0].data_chan(0);
            let r_out = out.blocks[0].data_chan(1);
            for i in 0..FRAMES_PER_BLOCK_USIZE {
                let (exp_l, exp_r) =
                    reference_pan(pan, false, st[i], st[FRAMES_PER_BLOCK_USIZE + i]);
                assert!((l_out[i] - exp_l).abs() < 1e-6);
                assert!((r_out[i] - exp_r).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn ramp_pan_updates_per_sample() {
        let mut node = StereoPannerNode::new(
            StereoPannerOptions { pan: -1.0 },
            ChannelInfo::default(),
        );
        let info = test_info();
        node.message(
            AudioNodeMessage::SetParam(
                ParamType::Pan,
                UserAutomationEvent::SetValueAtTime(-1.0, 0.0),
            ),
            info.sample_rate,
        );
        node.message(
            AudioNodeMessage::SetParam(
                ParamType::Pan,
                UserAutomationEvent::RampToValueAtTime(
                    RampKind::Linear,
                    1.0,
                    (FRAMES_PER_BLOCK_USIZE as f64) / (info.sample_rate as f64),
                ),
            ),
            info.sample_rate,
        );

        let buf = vec![1.0_f32; FRAMES_PER_BLOCK_USIZE];
        let out = node.process(Chunk::new(Block::for_vec(buf)), &info);
        let l_out = out.blocks[0].data_chan(0);
        let r_out = out.blocks[0].data_chan(1);

        assert!(l_out[0] > 0.99);
        assert!(r_out[0] < 0.05);
        assert!(r_out[FRAMES_PER_BLOCK_USIZE - 1] > l_out[FRAMES_PER_BLOCK_USIZE - 1]);
        assert!(r_out[FRAMES_PER_BLOCK_USIZE - 1] > 0.95);
    }

    #[test]
    fn silence_input_returns_stereo_silence_without_allocation() {
        let mut node = StereoPannerNode::new(
            StereoPannerOptions { pan: 0.25 },
            ChannelInfo::default(),
        );
        let out = node.process(Chunk::new(Block::default()), &test_info());
        assert_eq!(out.blocks[0].chan_count(), 2);
        assert!(out.blocks[0].is_silence());
    }
}
