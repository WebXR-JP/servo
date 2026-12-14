/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::thread::Builder;

use byte_slice_cast::*;
use gstreamer;
use gstreamer::prelude::*;
use gstreamer_app::{AppSrc, AppSrcCallbacks};
use gstreamer_audio;
use servo_media_audio::block::{Chunk, FRAMES_PER_BLOCK};
use servo_media_audio::render_thread::AudioRenderThreadMsg;
use servo_media_audio::sink::{AudioSink, AudioSinkError};
use servo_media_streams::MediaSocket;

use crate::media_stream::GstreamerMediaSocket;

const DEFAULT_SAMPLE_RATE: f32 = 44100.;
const BATCH_BLOCKS: usize = 4;

#[derive(Default)]
struct StagingBuffer {
    samples: Vec<f32>,
    pending_frames: u64,
}

fn append_interleaved(samples: &mut Vec<f32>, chunk: &Chunk, channels: usize) {
    let add = FRAMES_PER_BLOCK.0 as usize * channels;
    if chunk.is_empty() || chunk.blocks[0].is_silence() {
        samples.resize(samples.len() + add, 0.0);
        return;
    }

    debug_assert!(chunk.len() == 1);
    let block = &chunk.blocks[0];
    samples.reserve(add);
    if channels == 2 {
        let ch0 = block.data_chan(0);
        let ch1 = block.data_chan(1);
        for i in 0..FRAMES_PER_BLOCK.0 as usize {
            samples.push(ch0[i]);
            samples.push(ch1[i]);
        }
    } else {
        for frame in 0..FRAMES_PER_BLOCK.0 as usize {
            for chan in 0..channels {
                samples.push(block.data_chan(chan as u8)[frame]);
            }
        }
    }
}

pub struct GStreamerAudioSink {
    pipeline: gstreamer::Pipeline,
    appsrc: Arc<AppSrc>,
    sample_rate: Cell<f32>,
    audio_info: RefCell<Option<gstreamer_audio::AudioInfo>>,
    sample_offset: Cell<u64>,
    staging: RefCell<StagingBuffer>,
}

impl GStreamerAudioSink {
    pub fn new() -> Result<Self, AudioSinkError> {
        if let Some(category) = gstreamer::DebugCategory::get("openslessink") {
            category.set_threshold(gstreamer::DebugLevel::Trace);
        }
        gstreamer::init().map_err(|error| {
            AudioSinkError::Backend(format!("GStreamer init failed: {error:?}"))
        })?;

        let appsrc = gstreamer::ElementFactory::make("appsrc")
            .build()
            .map_err(|error| {
                AudioSinkError::Backend(format!("appsrc creation failed: {error:?}"))
            })?;
        let appsrc = appsrc.downcast::<AppSrc>().unwrap();

        Ok(Self {
            pipeline: gstreamer::Pipeline::new(),
            appsrc: Arc::new(appsrc),
            sample_rate: Cell::new(DEFAULT_SAMPLE_RATE),
            audio_info: RefCell::new(None),
            sample_offset: Cell::new(0),
            staging: RefCell::new(StagingBuffer::default()),
        })
    }
}

impl GStreamerAudioSink {
    fn set_audio_info(&self, sample_rate: f32, channels: u8) -> Result<(), AudioSinkError> {
        let audio_info = gstreamer_audio::AudioInfo::builder(
            gstreamer_audio::AUDIO_FORMAT_F32,
            sample_rate as u32,
            channels.into(),
        )
        .build()
        .map_err(|error| AudioSinkError::Backend(format!("AudioInfo failed: {error:?}")))?;
        self.appsrc.set_caps(audio_info.to_caps().ok().as_ref());
        *self.audio_info.borrow_mut() = Some(audio_info);
        Ok(())
    }

    fn set_channels_if_changed(&self, channels: u8) -> Result<(), AudioSinkError> {
        let curr_channels = match self.audio_info.borrow().as_ref() {
            Some(ch) => ch.channels(),
            _ => {
                return Ok(());
            },
        };
        if channels != curr_channels as u8 {
            self.set_audio_info(self.sample_rate.get(), channels)?;
        }
        Ok(())
    }
}

impl AudioSink for GStreamerAudioSink {
    fn init(
        &self,
        sample_rate: f32,
        graph_thread_channel: Sender<AudioRenderThreadMsg>,
    ) -> Result<(), AudioSinkError> {
        self.sample_rate.set(sample_rate);
        self.set_audio_info(sample_rate, 2)?;
        self.appsrc.set_format(gstreamer::Format::Time);

        // Allow only a single chunk.
        self.appsrc.set_max_bytes(1);

        let appsrc = self.appsrc.clone();
        Builder::new()
            .name("GstAppSrcCallbacks".to_owned())
            .spawn(move || {
                let need_data = move |_: &AppSrc, _: u32| {
                    if let Err(e) = graph_thread_channel.send(AudioRenderThreadMsg::SinkNeedData) {
                        log::warn!("Error sending need data event: {:?}", e);
                    }
                };
                appsrc.set_callbacks(AppSrcCallbacks::builder().need_data(need_data).build());
            })
            .unwrap();

        let appsrc = self.appsrc.as_ref().clone().upcast();
        let resample = gstreamer::ElementFactory::make("audioresample")
            .build()
            .map_err(|error| {
                AudioSinkError::Backend(format!("audioresample creation failed: {error:?}"))
            })?;
        let convert = gstreamer::ElementFactory::make("audioconvert")
            .build()
            .map_err(|error| {
                AudioSinkError::Backend(format!("audioconvert creation failed: {error:?}"))
            })?;
        let sink = gstreamer::ElementFactory::make("autoaudiosink")
            .build()
            .map_err(|error| {
                AudioSinkError::Backend(format!("autoaudiosink creation failed: {error:?}"))
            })?;
        self.pipeline
            .add_many([&appsrc, &resample, &convert, &sink])
            .map_err(|error| AudioSinkError::Backend(error.to_string()))?;
        gstreamer::Element::link_many([&appsrc, &resample, &convert, &sink])
            .map_err(|error| AudioSinkError::Backend(error.to_string()))?;

        Ok(())
    }

    fn init_stream(
        &self,
        channels: u8,
        sample_rate: f32,
        socket: Box<dyn MediaSocket>,
    ) -> Result<(), AudioSinkError> {
        self.sample_rate.set(sample_rate);
        self.set_audio_info(sample_rate, channels)?;
        self.appsrc.set_format(gstreamer::Format::Time);

        // Do not set max bytes or callback, we will push as needed

        let appsrc = self.appsrc.as_ref().clone().upcast();
        let convert = gstreamer::ElementFactory::make("audioconvert")
            .build()
            .map_err(|error| {
                AudioSinkError::Backend(format!("audioconvert creation failed: {error:?}"))
            })?;
        let sink = socket
            .as_any()
            .downcast_ref::<GstreamerMediaSocket>()
            .unwrap()
            .proxy_sink()
            .clone();

        self.pipeline
            .add_many([&appsrc, &convert, &sink])
            .map_err(|error| AudioSinkError::Backend(error.to_string()))?;
        gstreamer::Element::link_many([&appsrc, &convert, &sink])
            .map_err(|error| AudioSinkError::Backend(error.to_string()))?;

        Ok(())
    }

    fn play(&self) -> Result<(), AudioSinkError> {
        self.pipeline
            .set_state(gstreamer::State::Playing)
            .map(|_| ())
            .map_err(|_| AudioSinkError::StateChangeFailed)
    }

    fn stop(&self) -> Result<(), AudioSinkError> {
        {
            let mut staging = self.staging.borrow_mut();
            staging.samples.clear();
            staging.pending_frames = 0;
        }
        self.pipeline
            .set_state(gstreamer::State::Paused)
            .map(|_| ())
            .map_err(|_| AudioSinkError::StateChangeFailed)
    }

    fn has_enough_data(&self) -> bool {
        self.appsrc.current_level_bytes() >= self.appsrc.max_bytes()
    }

    fn push_data(&self, chunk: Chunk) -> Result<(), AudioSinkError> {
        if let Some(block) = chunk.blocks.first() {
            let curr_channels = self
                .audio_info
                .borrow()
                .as_ref()
                .map(|info| info.channels() as u8);
            if curr_channels.is_some_and(|ch| ch != block.chan_count()) {
                self.flush_staging()?;
            }
            self.set_channels_if_changed(block.chan_count())?;
        }

        let channels = self
            .audio_info
            .borrow()
            .as_ref()
            .unwrap()
            .channels() as usize;

        let should_flush = {
            let mut staging = self.staging.borrow_mut();
            append_interleaved(&mut staging.samples, &chunk, channels);
            staging.pending_frames += FRAMES_PER_BLOCK.0;
            staging.pending_frames >= (BATCH_BLOCKS as u64) * FRAMES_PER_BLOCK.0
        };

        if should_flush {
            self.flush_staging()?;
        }

        Ok(())
    }

    fn set_eos_callback(&self, _: Box<dyn Fn(Box<dyn AsRef<[f32]>>) + Send + Sync + 'static>) {}
}

impl Drop for GStreamerAudioSink {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl GStreamerAudioSink {
    fn flush_staging(&self) -> Result<(), AudioSinkError> {
        let mut staging = self.staging.borrow_mut();
        if staging.pending_frames == 0 {
            return Ok(());
        }

        let sample_rate = self.sample_rate.get() as u64;
        let bpf = {
            let audio_info = self.audio_info.borrow();
            let audio_info = audio_info.as_ref().unwrap();
            let bpf = audio_info.bpf() as usize;
            assert_eq!(bpf, 4 * audio_info.channels() as usize);
            bpf
        };

        let n_samples = staging.pending_frames;
        let buf_size = (n_samples as usize) * bpf;
        let mut buffer = gstreamer::Buffer::with_size(buf_size).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            let sample_offset = self.sample_offset.get();
            // Calculate the current timestamp (PTS) and the next one,
            // and calculate the duration from the difference instead of
            // simply the number of samples to prevent rounding errors
            let pts = gstreamer::ClockTime::from_nseconds(
                sample_offset
                    .mul_div_floor(gstreamer::ClockTime::SECOND.nseconds(), sample_rate)
                    .unwrap(),
            );
            let next_pts = gstreamer::ClockTime::from_nseconds(
                (sample_offset + n_samples)
                    .mul_div_floor(gstreamer::ClockTime::SECOND.nseconds(), sample_rate)
                    .unwrap(),
            );
            buffer.set_pts(Some(pts));
            buffer.set_duration(next_pts - pts);
            buffer
                .copy_from_slice(0, staging.samples.as_byte_slice())
                .expect("copying failed");
            self.sample_offset.set(sample_offset + n_samples);
        }

        staging.samples.clear();
        staging.pending_frames = 0;
        drop(staging);

        self.appsrc
            .push_buffer(buffer)
            .map(|_| ())
            .map_err(|_| AudioSinkError::BufferPushFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use servo_media_audio::block::{Block, FRAMES_PER_BLOCK_USIZE};

    #[test]
    fn append_interleaved_matches_block_interleave() {
        // 1. Stereo block
        let mut stereo_raw = vec![0.0_f32; FRAMES_PER_BLOCK_USIZE * 2];
        for i in 0..FRAMES_PER_BLOCK_USIZE {
            stereo_raw[i] = i as f32 * 0.01;
            stereo_raw[FRAMES_PER_BLOCK_USIZE + i] = -(i as f32) * 0.02;
        }
        let mut ref_stereo = Block::for_vec(stereo_raw.clone());
        let expected_stereo = ref_stereo.interleave();
        let chunk_stereo = Chunk::new(Block::for_vec(stereo_raw));
        let mut actual = Vec::new();
        append_interleaved(&mut actual, &chunk_stereo, 2);
        assert_eq!(actual, expected_stereo);

        // 2. Mono repeat block
        let mut mono_raw = vec![0.0_f32; FRAMES_PER_BLOCK_USIZE];
        for (i, s) in mono_raw.iter_mut().enumerate() {
            *s = (i as f32 + 1.0) * 0.5;
        }
        let mut ref_repeat = Block::for_vec(mono_raw.clone());
        ref_repeat.repeat(2);
        let expected_repeat = ref_repeat.interleave();

        let mut blk_repeat = Block::for_vec(mono_raw);
        blk_repeat.repeat(2);
        let mut actual_repeat = Vec::new();
        append_interleaved(&mut actual_repeat, &Chunk::new(blk_repeat), 2);
        assert_eq!(actual_repeat, expected_repeat);

        // 3. Silence / empty chunk
        let mut actual_silence = Vec::new();
        append_interleaved(&mut actual_silence, &Chunk::default(), 2);
        assert_eq!(actual_silence.len(), FRAMES_PER_BLOCK_USIZE * 2);
        assert!(actual_silence.iter().all(|&x| x == 0.0));
    }
}
