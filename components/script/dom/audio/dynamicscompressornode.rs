/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::mpsc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::audio::audio_node::{AudioNodeInit, AudioNodeMessage, AudioNodeType};
use servo_media::audio::dynamics_compressor_node::{
    DynamicsCompressorNodeMessage, DynamicsCompressorNodeOptions,
};
use servo_media::audio::graph::NodeId;
use servo_media::audio::param::ParamType;

use crate::dom::audio::audionode::{AudioNode, AudioNodeOptionsHelper};
use crate::dom::audio::audioparam::AudioParam;
use crate::dom::audio::baseaudiocontext::BaseAudioContext;
use crate::dom::audionode::UnwrappedAudioNodeOptions;
use crate::dom::bindings::codegen::Bindings::AudioNodeBinding::{
    ChannelCountMode, ChannelInterpretation,
};
use crate::dom::bindings::codegen::Bindings::AudioParamBinding::AutomationRate;
use crate::dom::bindings::codegen::Bindings::DynamicsCompressorNodeBinding::{
    DynamicsCompressorNodeMethods, DynamicsCompressorOptions,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::window::Window;

/// <https://webaudio.github.io/web-audio-api/#DynamicsCompressorNode>
#[dom_struct]
pub(crate) struct DynamicsCompressorNode {
    node: AudioNode,
    threshold: Dom<AudioParam>,
    knee: Dom<AudioParam>,
    ratio: Dom<AudioParam>,
    attack: Dom<AudioParam>,
    release: Dom<AudioParam>,
}

impl DynamicsCompressorNode {
    fn new_inherited(
        node_id: Option<NodeId>,
        context: &BaseAudioContext,
        node_options: UnwrappedAudioNodeOptions,
        params: [&AudioParam; 5],
    ) -> Self {
        let [threshold, knee, ratio, attack, release] = params;
        DynamicsCompressorNode {
            node: AudioNode::new_inherited(
                node_id,
                context,
                node_options,
                1, // inputs
                1, // outputs
            ),
            threshold: Dom::from_ref(threshold),
            knee: Dom::from_ref(knee),
            ratio: Dom::from_ref(ratio),
            attack: Dom::from_ref(attack),
            release: Dom::from_ref(release),
        }
    }
}

impl DynamicsCompressorNodeMethods<crate::DomTypeHolder> for DynamicsCompressorNode {
    /// <https://webaudio.github.io/web-audio-api/#dom-dynamicscompressornode-dynamicscompressornode>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        context: &BaseAudioContext,
        options: &DynamicsCompressorOptions,
    ) -> Fallible<DomRoot<DynamicsCompressorNode>> {
        let node_options = options.parent.unwrap_or(
            2,
            ChannelCountMode::Clamped_max,
            ChannelInterpretation::Speakers,
        );
        // > channelCount ... Has channelCount constraints: The channel count cannot be greater than two.
        if node_options.count == 0 || node_options.count > 2 {
            return Err(Error::NotSupported(Some(
                "Channel count must be 1 or 2".into(),
            )));
        }
        // > channelCountMode ... Has channelCountMode constraints: cannot be "max".
        if node_options.mode == ChannelCountMode::Max {
            return Err(Error::NotSupported(Some(
                "Channel count mode cannot be \"max\"".into(),
            )));
        }

        let threshold = *options.threshold;
        let knee = *options.knee;
        let ratio = *options.ratio;
        let attack = *options.attack;
        let release = *options.release;
        let init = AudioNodeInit::DynamicsCompressionNode(DynamicsCompressorNodeOptions {
            threshold,
            knee,
            ratio,
            attack,
            release,
        });
        let node_id = AudioNode::generate_audio_node_id(cx, &node_options, init, context);

        // 5 つの AudioParam はどれも k-rate 固定（仕様）。
        let mut new_param = |param: ParamType, default: f32, min: f32, max: f32| {
            AudioParam::new(
                cx,
                window,
                context,
                node_id,
                AudioNodeType::DynamicsCompressionNode,
                param,
                AutomationRate::K_rate,
                default,
                min,
                max,
            )
        };
        let threshold = new_param(ParamType::Threshold, threshold, -100., 0.);
        let knee = new_param(ParamType::Knee, knee, 0., 40.);
        let ratio = new_param(ParamType::Ratio, ratio, 1., 20.);
        let attack = new_param(ParamType::Attack, attack, 0., 1.);
        let release = new_param(ParamType::Release, release, 0., 1.);

        Ok(reflect_dom_object_with_proto(
            cx,
            Box::new(DynamicsCompressorNode::new_inherited(
                node_id,
                context,
                node_options,
                [&threshold, &knee, &ratio, &attack, &release],
            )),
            window,
            proto,
        ))
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-dynamicscompressornode-threshold>
    fn Threshold(&self) -> DomRoot<AudioParam> {
        DomRoot::from_ref(&self.threshold)
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-dynamicscompressornode-knee>
    fn Knee(&self) -> DomRoot<AudioParam> {
        DomRoot::from_ref(&self.knee)
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-dynamicscompressornode-ratio>
    fn Ratio(&self) -> DomRoot<AudioParam> {
        DomRoot::from_ref(&self.ratio)
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-dynamicscompressornode-attack>
    fn Attack(&self) -> DomRoot<AudioParam> {
        DomRoot::from_ref(&self.attack)
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-dynamicscompressornode-release>
    fn Release(&self) -> DomRoot<AudioParam> {
        DomRoot::from_ref(&self.release)
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-dynamicscompressornode-reduction>
    fn Reduction(&self) -> Finite<f32> {
        if self.node.node_id().is_none() {
            return Finite::wrap(0.);
        }
        let (tx, rx) = mpsc::channel();
        self.node.message(AudioNodeMessage::DynamicsCompressorNode(
            DynamicsCompressorNodeMessage::GetReduction(tx),
        ));
        // 描画スレッドが終了していて応答が来ない場合は 0 を返す。
        Finite::wrap(rx.recv().unwrap_or(0.))
    }
}
