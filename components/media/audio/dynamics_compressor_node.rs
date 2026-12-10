/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! DynamicsCompressorNode の描画側。
//!
//! 仕様 <https://webaudio.github.io/web-audio-api/#DynamicsCompressorNode-processing> は
//! knee の形・envelope 関数・detector curve を実装に任せている。ページが Chromium・Firefox と
//! 同じ音量・割れ方になるよう、両者が使う Blink の DynamicsCompressorKernel と同じ式にする。
//! 6ms の先読み（pre-delay）、適応リリース（4 次多項式）、makeup gain（0.6 乗）を含む。

use std::f32::consts::FRAC_PI_2;
use std::sync::mpsc::Sender;

use malloc_size_of_derive::MallocSizeOf;

use crate::audio_node::{AudioNodeEngine, AudioNodeMessage, AudioNodeType, BlockInfo, ChannelInfo};
use crate::block::{Chunk, FRAMES_PER_BLOCK_USIZE, Tick};
use crate::param::{Param, ParamType};

/// 先読みの長さ（秒）。仕様の内部グラフの DelayNode の delayTime。
const PRE_DELAY_SECONDS: f32 = 0.006;
/// 先読みバッファの長さ。2 の冪にして添字をマスクで回す。
const MAX_PRE_DELAY_FRAMES: usize = 1024;
const MAX_PRE_DELAY_FRAMES_MASK: usize = MAX_PRE_DELAY_FRAMES - 1;
/// envelope rate を計算し直す間隔（フレーム）。
const DIVISION_FRAMES: usize = 32;
/// reduction の表示を戻す時定数（秒）。
const METERING_RELEASE_TIME_CONSTANT: f32 = 0.325;
/// detector の飽和リリース時間（秒）。
const SAT_RELEASE_TIME: f32 = 0.0025;
/// 適応リリースの 4 点（release 時間に対する比）。
const RELEASE_ZONES: [f32; 4] = [0.09, 0.16, 0.42, 0.98];
/// 適応リリースで 1 回に戻す幅（dB）。
const RELEASE_SPACING_DB: f32 = 5.;
/// knee の係数 k を二分探索する回数。
const K_SEARCH_ITERATIONS: usize = 15;

#[derive(Copy, Clone, Debug, MallocSizeOf)]
pub struct DynamicsCompressorNodeOptions {
    pub threshold: f32,
    pub knee: f32,
    pub ratio: f32,
    pub attack: f32,
    pub release: f32,
}

impl Default for DynamicsCompressorNodeOptions {
    fn default() -> Self {
        DynamicsCompressorNodeOptions {
            threshold: -24.,
            knee: 30.,
            ratio: 12.,
            attack: 0.003,
            release: 0.25,
        }
    }
}

#[derive(Debug, MallocSizeOf)]
pub enum DynamicsCompressorNodeMessage {
    /// 直近のブロック末の reduction（dB）を返す。
    GetReduction(Sender<f32>),
}

fn linear_to_db(v: f32) -> f32 {
    // 仕様: 0 は -1000 dB とする。
    if v == 0. { -1000. } else { 20. * v.log10() }
}

fn db_to_linear(v: f32) -> f32 {
    10f32.powf(v / 20.)
}

/// 圧縮カーブ。threshold・knee・ratio が変わったときだけ作り直す。
#[derive(Clone, Copy, PartialEq)]
struct StaticCurve {
    db_threshold: f32,
    db_knee: f32,
    ratio: f32,
    linear_threshold: f32,
    slope: f32,
    knee_threshold: f32,
    db_knee_threshold: f32,
    y_knee_threshold_db: f32,
    k: f32,
}

impl StaticCurve {
    fn new(db_threshold: f32, db_knee: f32, ratio: f32) -> Self {
        let mut curve = StaticCurve {
            db_threshold,
            db_knee,
            ratio,
            linear_threshold: db_to_linear(db_threshold),
            slope: 1. / ratio,
            knee_threshold: 0.,
            db_knee_threshold: 0.,
            y_knee_threshold_db: 0.,
            k: 0.,
        };
        curve.k = curve.k_at_slope(1. / ratio);
        curve.db_knee_threshold = db_threshold + db_knee;
        curve.knee_threshold = db_to_linear(curve.db_knee_threshold);
        curve.y_knee_threshold_db = linear_to_db(curve.knee_curve(curve.knee_threshold, curve.k));
        curve
    }

    fn matches(&self, db_threshold: f32, db_knee: f32, ratio: f32) -> bool {
        self.db_threshold == db_threshold && self.db_knee == db_knee && self.ratio == ratio
    }

    /// threshold までは恒等、その先は指数で 1/k へ漸近する knee。
    fn knee_curve(&self, x: f32, k: f32) -> f32 {
        if x < self.linear_threshold {
            return x;
        }
        self.linear_threshold + (1. - (-k * (x - self.linear_threshold)).exp()) / k
    }

    /// knee の先は ratio の傾きの直線（dB 上）。
    fn saturate(&self, x: f32) -> f32 {
        if x < self.knee_threshold {
            return self.knee_curve(x, self.k);
        }
        let x_db = linear_to_db(x);
        let y_db = self.y_knee_threshold_db + self.slope * (x_db - self.db_knee_threshold);
        db_to_linear(y_db)
    }

    /// x における knee の傾き（dB/dB）。
    fn slope_at(&self, x: f32, k: f32) -> f32 {
        if x < self.linear_threshold {
            return 1.;
        }
        let x2 = x * 1.001;
        let x_db = linear_to_db(x);
        let x2_db = linear_to_db(x2);
        let y_db = linear_to_db(self.knee_curve(x, k));
        let y2_db = linear_to_db(self.knee_curve(x2, k));
        (y2_db - y_db) / (x2_db - x_db)
    }

    /// knee の終端で傾きが desired_slope になる k を探す。
    fn k_at_slope(&self, desired_slope: f32) -> f32 {
        let x_db = self.db_threshold + self.db_knee;
        let x = db_to_linear(x_db);
        let mut min_k = 0.1f32;
        let mut max_k = 10000f32;
        let mut k = 5f32;
        for _ in 0..K_SEARCH_ITERATIONS {
            let slope = self.slope_at(x, k);
            if slope < desired_slope {
                max_k = k;
            } else {
                min_k = k;
            }
            k = (min_k * max_k).sqrt();
        }
        k
    }
}

#[derive(AudioNodeCommon)]
pub(crate) struct DynamicsCompressorNode {
    channel_info: ChannelInfo,
    threshold: Param,
    knee: Param,
    ratio: Param,
    attack: Param,
    release: Param,
    sample_rate: f32,
    curve: Option<StaticCurve>,
    detector_average: f32,
    compressor_gain: f32,
    max_attack_compression_diff_db: f32,
    metering_gain: f32,
    metering_release_k: f32,
    /// 直近のブロック末の metering gain（dB）。reduction として返す。
    reduction: f32,
    pre_delay_buffers: Vec<Vec<f32>>,
    pre_delay_read_index: usize,
    pre_delay_write_index: usize,
}

impl DynamicsCompressorNode {
    pub fn new(
        options: DynamicsCompressorNodeOptions,
        channel_info: ChannelInfo,
        sample_rate: f32,
    ) -> Self {
        let pre_delay_frames =
            ((PRE_DELAY_SECONDS * sample_rate) as usize).min(MAX_PRE_DELAY_FRAMES - 1);
        Self {
            channel_info,
            threshold: Param::new_krate(options.threshold),
            knee: Param::new_krate(options.knee),
            ratio: Param::new_krate(options.ratio),
            attack: Param::new_krate(options.attack),
            release: Param::new_krate(options.release),
            sample_rate,
            curve: None,
            detector_average: 0.,
            compressor_gain: 1.,
            max_attack_compression_diff_db: -1.,
            metering_gain: 0.,
            metering_release_k: 1. - (-1. / (sample_rate * METERING_RELEASE_TIME_CONSTANT)).exp(),
            reduction: 0.,
            pre_delay_buffers: Vec::new(),
            pre_delay_read_index: 0,
            pre_delay_write_index: pre_delay_frames,
        }
    }

    fn update_parameters(&mut self, info: &BlockInfo) {
        // どれも k-rate なのでブロック先頭の値だけ使う。
        self.threshold.update(info, Tick(0));
        self.knee.update(info, Tick(0));
        self.ratio.update(info, Tick(0));
        self.attack.update(info, Tick(0));
        self.release.update(info, Tick(0));
    }

    fn curve(&mut self) -> StaticCurve {
        let (threshold, knee, ratio) = (
            self.threshold.value(),
            self.knee.value(),
            self.ratio.value(),
        );
        match self.curve {
            Some(curve) if curve.matches(threshold, knee, ratio) => curve,
            _ => {
                let curve = StaticCurve::new(threshold, knee, ratio);
                self.curve = Some(curve);
                curve
            },
        }
    }

    /// 入力のチャンネル数に先読みバッファを合わせる。増えたチャンネルは無音から始める。
    fn ensure_channels(&mut self, channels: usize) {
        if self.pre_delay_buffers.len() != channels {
            self.pre_delay_buffers
                .resize_with(channels, || vec![0.; MAX_PRE_DELAY_FRAMES]);
        }
    }

    /// 1 区間（32 フレーム）ぶんの envelope rate と目標 gain を求める。
    fn envelope(&mut self, attack_frames: f32, release_poly: &[f32; 5]) -> (f32, f32) {
        if !self.detector_average.is_finite() {
            self.detector_average = 1.;
        }
        let desired_gain = self.detector_average;
        // 後段の sin で歪ませた結果が desired_gain になるよう先に逆変換しておく。
        let scaled_desired_gain = desired_gain.asin() / FRAC_PI_2;
        let is_releasing = scaled_desired_gain > self.compressor_gain;
        let mut compression_diff_db = linear_to_db(self.compressor_gain / scaled_desired_gain);

        let envelope_rate = if is_releasing {
            self.max_attack_compression_diff_db = -1.;
            if !compression_diff_db.is_finite() {
                compression_diff_db = -1.;
            }
            // 適応リリース: 強く圧縮しているほど速く戻す。-12..0 dB を 0..3 に写す。
            let x = 0.25 * (compression_diff_db.clamp(-12., 0.) + 12.);
            let [a, b, c, d, e] = *release_poly;
            let release_frames = a + x * (b + x * (c + x * (d + x * e)));
            db_to_linear(RELEASE_SPACING_DB / release_frames)
        } else {
            if !compression_diff_db.is_finite() {
                compression_diff_db = 1.;
            }
            // attack 中はこれまでで最大の差に基づく速さを使い続ける。
            if self.max_attack_compression_diff_db == -1. ||
                self.max_attack_compression_diff_db < compression_diff_db
            {
                self.max_attack_compression_diff_db = compression_diff_db;
            }
            let eff_atten_diff_db = self.max_attack_compression_diff_db.max(0.5);
            let x = 0.25 / eff_atten_diff_db;
            1. - x.powf(1. / attack_frames)
        };
        (envelope_rate, scaled_desired_gain)
    }
}

/// release 時間から適応リリースの 4 次多項式の係数を作る。
/// 4 点 (x = 0, 1, 2, 3) を通る滑らかな曲線で、係数は Blink と同じ。
fn release_polynomial(release_frames: f32) -> [f32; 5] {
    let [y1, y2, y3, y4] = RELEASE_ZONES.map(|zone| release_frames * zone);
    [
        0.9999999999999998 * y1 + 1.8432219684323923e-16 * y2 - 1.9373394351676423e-16 * y3 +
            8.824516011816245e-18 * y4,
        -1.5788320352845888 * y1 + 2.3305837032074286 * y2 - 0.9141194204840429 * y3 +
            0.1623677525612032 * y4,
        0.5334142869106424 * y1 - 1.272736789213631 * y2 + 0.9258856042207512 * y3 -
            0.18656310191776226 * y4,
        0.08783463138207234 * y1 - 0.1694162967925622 * y2 + 0.08588057951595272 * y3 -
            0.00429891410546283 * y4,
        -0.042416883008123074 * y1 + 0.1115693827987602 * y2 - 0.09764676325265872 * y3 +
            0.028494263462021576 * y4,
    ]
}

impl AudioNodeEngine for DynamicsCompressorNode {
    fn node_type(&self) -> AudioNodeType {
        AudioNodeType::DynamicsCompressionNode
    }

    fn process(&mut self, mut inputs: Chunk, info: &BlockInfo) -> Chunk {
        debug_assert!(inputs.len() == 1);
        self.update_parameters(info);

        let block = &mut inputs.blocks[0];
        // 無音入力でも先読みバッファに残った音を出し切るため、常に実データで処理する。
        let channels = block.chan_count().max(1);
        block.resize_silence(channels);
        let channels = channels as usize;
        self.ensure_channels(channels);

        let curve = self.curve();
        // 仕様: makeup gain は compression curve(1.0) の逆数の 0.6 乗。
        let master_linear_gain = (1. / curve.saturate(1.)).powf(0.6);
        let attack_frames = self.attack.value().max(0.001) * self.sample_rate;
        let release_poly = release_polynomial(self.release.value() * self.sample_rate);
        let sat_release_frames = SAT_RELEASE_TIME * self.sample_rate;

        let data = block.data_mut();
        let mut frame_index = 0;
        while frame_index < FRAMES_PER_BLOCK_USIZE {
            let (envelope_rate, scaled_desired_gain) = self.envelope(attack_frames, &release_poly);
            let division_end = (frame_index + DIVISION_FRAMES).min(FRAMES_PER_BLOCK_USIZE);
            while frame_index < division_end {
                // 遅らせる前の入力から、全チャンネルの絶対値の最大で圧縮量を決める。
                let mut compressor_input = 0f32;
                for (chan, buffer) in self.pre_delay_buffers.iter_mut().enumerate() {
                    let sample = data[chan * FRAMES_PER_BLOCK_USIZE + frame_index];
                    buffer[self.pre_delay_write_index] = sample;
                    compressor_input = compressor_input.max(sample.abs());
                }

                let shaped_input = curve.saturate(compressor_input);
                let attenuation = if compressor_input <= 0.0001 {
                    1.
                } else {
                    shaped_input / compressor_input
                };
                let attenuation_db = (-linear_to_db(attenuation)).max(2.);
                let sat_release_rate = db_to_linear(attenuation_db / sat_release_frames) - 1.;
                let rate = if attenuation > self.detector_average {
                    sat_release_rate
                } else {
                    1.
                };
                self.detector_average += (attenuation - self.detector_average) * rate;
                self.detector_average = self.detector_average.min(1.);
                if !self.detector_average.is_finite() {
                    self.detector_average = 1.;
                }

                if envelope_rate < 1. {
                    // attack: 目標 gain へ近づける。
                    self.compressor_gain +=
                        (scaled_desired_gain - self.compressor_gain) * envelope_rate;
                } else {
                    // release: 1.0 へ指数的に戻す。
                    self.compressor_gain = (self.compressor_gain * envelope_rate).min(1.);
                }

                // 指数の折れ目をならすため sin で歪ませる。
                let post_warp_compressor_gain = (FRAC_PI_2 * self.compressor_gain).sin();
                let total_gain = master_linear_gain * post_warp_compressor_gain;

                let db_real_gain = 20. * post_warp_compressor_gain.log10();
                if db_real_gain < self.metering_gain {
                    self.metering_gain = db_real_gain;
                } else {
                    self.metering_gain +=
                        (db_real_gain - self.metering_gain) * self.metering_release_k;
                }

                for (chan, buffer) in self.pre_delay_buffers.iter().enumerate() {
                    data[chan * FRAMES_PER_BLOCK_USIZE + frame_index] =
                        buffer[self.pre_delay_read_index] * total_gain;
                }

                frame_index += 1;
                self.pre_delay_read_index =
                    (self.pre_delay_read_index + 1) & MAX_PRE_DELAY_FRAMES_MASK;
                self.pre_delay_write_index =
                    (self.pre_delay_write_index + 1) & MAX_PRE_DELAY_FRAMES_MASK;
            }
        }
        // 仕様: reduction はブロック末に 1 回だけ更新する。
        self.reduction = self.metering_gain;

        inputs
    }

    fn get_param(&mut self, id: ParamType) -> &mut Param {
        match id {
            ParamType::Threshold => &mut self.threshold,
            ParamType::Knee => &mut self.knee,
            ParamType::Ratio => &mut self.ratio,
            ParamType::Attack => &mut self.attack,
            ParamType::Release => &mut self.release,
            _ => panic!("Unknown param {:?} for DynamicsCompressorNode", id),
        }
    }

    fn message_specific(&mut self, message: AudioNodeMessage, _sample_rate: f32) {
        if let AudioNodeMessage::DynamicsCompressorNode(m) = message {
            match m {
                DynamicsCompressorNodeMessage::GetReduction(tx) => {
                    let _ = tx.send(self.reduction);
                },
            }
        }
    }
}
