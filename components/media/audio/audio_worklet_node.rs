/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The rendering side of `AudioWorkletNode`.
//!
//! The processor itself is JavaScript that runs on the AudioWorklet thread
//! owned by the script crate. This engine only gathers what one render quantum
//! needs (input blocks, AudioParam values, the current frame) and hands it to
//! an [`AudioWorkletProcessorProxy`], which runs `process()` and returns the
//! output blocks.

use malloc_size_of_derive::MallocSizeOf;

use crate::audio_node::{AudioNodeEngine, AudioNodeType, BlockInfo, ChannelInfo};
use crate::block::{Block, Chunk, FRAMES_PER_BLOCK_USIZE, Tick};
use crate::param::{Param, ParamRate, ParamType};

/// What one call of `AudioWorkletProcessor.process()` receives.
pub struct AudioWorkletProcessRequest {
    /// One block per input. Every block is planar and explicit
    /// (`chan_count() * FRAMES_PER_BLOCK` samples). An unconnected input has
    /// zero channels.
    pub inputs: Vec<Block>,
    /// The number of channels of each output.
    pub output_channel_counts: Vec<u8>,
    /// The values of each AudioParam, in descriptor order. A param whose value
    /// does not change during the quantum has a single value, otherwise one
    /// value per frame.
    pub params: Vec<Vec<f32>>,
    /// The frame of the start of this quantum (`currentFrame`).
    pub frame: u64,
    /// `currentTime`.
    pub time: f64,
}

/// What one call of `AudioWorkletProcessor.process()` returns.
pub struct AudioWorkletProcessResponse {
    /// One explicit block per output, with the requested channel counts.
    pub outputs: Vec<Block>,
    /// The truthiness of the value `process()` returned.
    pub keep_alive: bool,
}

/// The bridge to the processor on the AudioWorklet thread.
pub trait AudioWorkletProcessorProxy: Send {
    /// Run `process()` for one render quantum. `None` means that the
    /// processor failed (it threw, it was never constructed, or it did not
    /// answer in time); the node then outputs silence from now on.
    fn process(
        &mut self,
        request: AudioWorkletProcessRequest,
    ) -> Option<AudioWorkletProcessResponse>;
}

#[derive(Clone, Copy, Debug, MallocSizeOf)]
pub struct AudioWorkletParamOptions {
    pub value: f32,
    pub default_value: f32,
    pub min_value: f32,
    pub max_value: f32,
    pub rate: ParamRate,
}

#[derive(MallocSizeOf)]
pub struct AudioWorkletNodeOptions {
    pub number_of_inputs: u32,
    pub number_of_outputs: u32,
    /// The channel count of each output, if `outputChannelCount` was given.
    pub output_channel_count: Option<Vec<u8>>,
    pub params: Vec<AudioWorkletParamOptions>,
    #[ignore_malloc_size_of = "trait object"]
    pub processor: Box<dyn AudioWorkletProcessorProxy>,
}

#[derive(AudioNodeCommon)]
pub(crate) struct AudioWorkletNode {
    channel_info: ChannelInfo,
    number_of_inputs: u32,
    number_of_outputs: u32,
    output_channel_count: Option<Vec<u8>>,
    params: Vec<Param>,
    processor: Box<dyn AudioWorkletProcessorProxy>,
    /// Set once `process()` returned a falsy value.
    finished: bool,
    /// Set once the processor failed; the node is silent from then on.
    failed: bool,
}

impl AudioWorkletNode {
    pub fn new(options: AudioWorkletNodeOptions, channel_info: ChannelInfo) -> Self {
        let params = options
            .params
            .iter()
            .map(|p| {
                let mut param = match p.rate {
                    ParamRate::ARate => Param::new(p.value),
                    ParamRate::KRate => Param::new_krate(p.value),
                };
                param.update_range((p.min_value, p.max_value));
                param
            })
            .collect();
        Self {
            channel_info,
            number_of_inputs: options.number_of_inputs,
            number_of_outputs: options.number_of_outputs,
            output_channel_count: options.output_channel_count,
            params,
            processor: options.processor,
            finished: false,
            failed: false,
        }
    }

    /// <https://webaudio.github.io/web-audio-api/#configuring-channels-with-audioworkletnodeoptions>
    fn output_channel_counts(&self, inputs: &[Block]) -> Vec<u8> {
        if let Some(ref counts) = self.output_channel_count {
            return counts.clone();
        }
        if self.number_of_inputs == 1 && self.number_of_outputs == 1 {
            // The output follows the computed number of channels of the input.
            return vec![inputs[0].chan_count().max(1)];
        }
        vec![1; self.number_of_outputs as usize]
    }

    fn silence(&self, counts: &[u8]) -> Chunk {
        let mut chunk = Chunk::default();
        for &count in counts {
            chunk.blocks.push(Block::for_channels_explicit(count));
        }
        chunk
    }

    fn param_values(&mut self, info: &BlockInfo) -> Vec<Vec<f32>> {
        self.params
            .iter_mut()
            .map(|param| {
                param.update(info, Tick(0));
                let first = param.value();
                let mut values = Vec::new();
                for tick in 1..FRAMES_PER_BLOCK_USIZE {
                    param.update(info, Tick(tick as u64));
                    let value = param.value();
                    if values.is_empty() && value != first {
                        values.reserve(FRAMES_PER_BLOCK_USIZE);
                        values.resize(tick, first);
                    }
                    if !values.is_empty() {
                        values.push(value);
                    }
                }
                if values.is_empty() {
                    values.push(first);
                }
                values
            })
            .collect()
    }
}

impl AudioNodeEngine for AudioWorkletNode {
    fn node_type(&self) -> AudioNodeType {
        AudioNodeType::AudioWorkletNode
    }

    fn process(&mut self, inputs: Chunk, info: &BlockInfo) -> Chunk {
        let mut inputs: Vec<Block> = inputs.blocks.into_iter().collect();
        for block in &mut inputs {
            block.explicit_repeat();
        }
        let counts = self.output_channel_counts(&inputs);
        let params = self.param_values(info);

        // <https://webaudio.github.io/web-audio-api/#AudioNode-actively-processing>
        // A processor that returned false is only called again while one of
        // its inputs is connected.
        let has_connected_input = inputs.iter().any(|block| block.chan_count() > 0);
        if self.failed || (self.finished && !has_connected_input) {
            return self.silence(&counts);
        }

        let request = AudioWorkletProcessRequest {
            inputs,
            output_channel_counts: counts.clone(),
            params,
            frame: info.frame.0,
            time: info.time,
        };
        match self.processor.process(request) {
            Some(response) if response.outputs.len() == counts.len() => {
                self.finished = !response.keep_alive;
                let mut chunk = Chunk::default();
                chunk.blocks.extend(response.outputs);
                chunk
            },
            _ => {
                self.failed = true;
                self.silence(&counts)
            },
        }
    }

    fn input_count(&self) -> u32 {
        self.number_of_inputs
    }

    fn output_count(&self) -> u32 {
        self.number_of_outputs
    }

    fn unconnected_input_is_empty(&self) -> bool {
        true
    }

    fn get_param(&mut self, id: ParamType) -> &mut Param {
        match id {
            ParamType::Worklet(index) if (index as usize) < self.params.len() => {
                &mut self.params[index as usize]
            },
            _ => panic!("Unknown param {:?} for AudioWorkletNode", id),
        }
    }
}
