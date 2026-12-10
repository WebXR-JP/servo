/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::atomic::{AtomicU64, Ordering};

use dom_struct::dom_struct;
use indexmap::IndexMap;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::jsval::{ObjectValue, UndefinedValue};
use js::rust::wrappers2::{JS_SetElement, NewArrayObject1};
use js::rust::HandleObject;
use script_bindings::reflector::{DomObject, reflect_dom_object_with_proto};
use servo_media::audio::audio_node::{AudioNodeInit, AudioNodeType};
use servo_media::audio::audio_worklet_node::{AudioWorkletNodeOptions as ServoMediaOptions, AudioWorkletParamOptions};
use servo_media::audio::param::{ParamRate, ParamType};

use crate::dom::audio::audionode::{AudioNode, AudioNodeOptionsHelper, MAX_CHANNEL_COUNT};
use crate::dom::audio::audioparam::AudioParam;
use crate::dom::audio::audioparammap::AudioParamMap;
use crate::dom::audio::baseaudiocontext::BaseAudioContext;
use crate::dom::audioworkletthread::{
    AudioWorkletMsg, AudioWorkletProcessorHandle, ProcessorCreation,
};
use crate::dom::bindings::codegen::Bindings::AudioNodeBinding::{
    ChannelCountMode, ChannelInterpretation,
};
use crate::dom::bindings::codegen::Bindings::AudioParamBinding::{AudioParamMethods, AutomationRate};
use crate::dom::bindings::codegen::Bindings::AudioWorkletNodeBinding::{
    AudioWorkletNodeMethods, AudioWorkletNodeOptions,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::messageport::MessagePort;
use crate::dom::window::Window;

/// Identifies a processor on the AudioWorklet thread.
static NEXT_PROCESSOR_ID: AtomicU64 = AtomicU64::new(0);

/// <https://webaudio.github.io/web-audio-api/#AudioWorkletNode>
#[dom_struct]
pub(crate) struct AudioWorkletNode {
    node: AudioNode,
    parameters: Dom<AudioParamMap>,
    port: Dom<MessagePort>,
}

impl AudioWorkletNodeMethods<crate::DomTypeHolder> for AudioWorkletNode {
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-audioworkletnode>
    #[expect(unsafe_code)]
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        context: &BaseAudioContext,
        name: DOMString,
        options: &AudioWorkletNodeOptions,
    ) -> Fallible<DomRoot<AudioWorkletNode>> {
        let name = String::from(name);
        let number_of_inputs = options.numberOfInputs;
        let number_of_outputs = options.numberOfOutputs;

        // Step 4. If both numberOfInputs and numberOfOutputs are zero, throw a
        // NotSupportedError.
        if number_of_inputs == 0 && number_of_outputs == 0 {
            return Err(Error::NotSupported(Some(
                "numberOfInputs and numberOfOutputs cannot both be zero".into(),
            )));
        }
        // Step 5. If outputChannelCount is present, validate it.
        let output_channel_count = match options.outputChannelCount {
            Some(ref counts) => {
                if counts
                    .iter()
                    .any(|&count| count == 0 || count > MAX_CHANNEL_COUNT)
                {
                    return Err(Error::NotSupported(Some(
                        "outputChannelCount values must be between 1 and 32".into(),
                    )));
                }
                if counts.len() != number_of_outputs as usize {
                    return Err(Error::IndexSize(Some(
                        "outputChannelCount must have numberOfOutputs entries".into(),
                    )));
                }
                Some(counts.iter().map(|&count| count as u8).collect::<Vec<_>>())
            },
            None => None,
        };
        let node_options = options.parent.unwrap_or(
            2,
            ChannelCountMode::Max,
            ChannelInterpretation::Speakers,
        );
        if AudioNode::channel_count_check(node_options.count) {
            return Err(Error::NotSupported(Some(
                "Channel count must be between 1 and 32".into(),
            )));
        }

        // Step 3. If nodeName does not exist as a key in the BaseAudioContext's
        // node name to parameter descriptor map, throw an InvalidStateError.
        let Some(thread_pool) = context.audio_worklet_thread_pool() else {
            return Err(Error::InvalidState(Some(format!(
                "No AudioWorkletProcessor is registered as {name}"
            ))));
        };
        let Some(descriptors) = thread_pool.descriptors(&name) else {
            return Err(Error::InvalidState(Some(format!(
                "No AudioWorkletProcessor is registered as {name}"
            ))));
        };

        // Step 6-8. Create a MessageChannel; the node keeps port1, and port2 is
        // transferred to the processor.
        let global = window.as_global_scope();
        let port1 = MessagePort::new(cx, global);
        let port2 = MessagePort::new(cx, global);
        global.track_message_port(&port1, None);
        global.track_message_port(&port2, None);
        global.entangle_ports(*port1.message_port_id(), *port2.message_port_id());

        // Step 9-10. Serialize the options together with the transferred port.
        rooted!(&in(cx) let mut options_value = UndefinedValue());
        options.to_jsval(cx, options_value.handle_mut());
        rooted!(&in(cx) let message = unsafe { NewArrayObject1(cx, 2) });
        rooted!(&in(cx) let port_value = ObjectValue(port2.reflector().get_jsobject().get()));
        unsafe {
            JS_SetElement(cx, message.handle(), 0, options_value.handle());
            JS_SetElement(cx, message.handle(), 1, port_value.handle());
        }
        rooted!(&in(cx) let message_value = ObjectValue(message.get()));
        auto_root!(&in(cx) let transfer = vec![port2.reflector().get_jsobject().get()]);
        let data = structuredclone::write(cx, message_value.handle(), Some(transfer))?;

        // The value of each AudioParam: parameterData if given, else its default.
        let initial_value = |descriptor_name: &str, default_value: f32| {
            options
                .parameterData
                .as_ref()
                .and_then(|data| {
                    data.iter()
                        .find(|(key, _)| String::from((*key).clone()) == descriptor_name)
                        .map(|(_, value)| **value as f32)
                })
                .unwrap_or(default_value)
        };
        let param_options = descriptors
            .iter()
            .map(|descriptor| AudioWorkletParamOptions {
                value: initial_value(&descriptor.name, descriptor.default_value),
                default_value: descriptor.default_value,
                min_value: descriptor.min_value,
                max_value: descriptor.max_value,
                rate: if descriptor.a_rate {
                    ParamRate::ARate
                } else {
                    ParamRate::KRate
                },
            })
            .collect();

        let id = NEXT_PROCESSOR_ID.fetch_add(1, Ordering::Relaxed);
        let audio_sender = thread_pool.audio_sender();
        let init = AudioNodeInit::AudioWorkletNode(ServoMediaOptions {
            number_of_inputs,
            number_of_outputs,
            output_channel_count,
            params: param_options,
            processor: Box::new(AudioWorkletProcessorHandle::new(id, audio_sender.clone())),
        });
        let node_id = AudioNode::generate_audio_node_id(cx, &node_options, init, context);

        let mut params = IndexMap::new();
        for (index, descriptor) in descriptors.iter().enumerate() {
            let param = AudioParam::new(
                cx,
                window,
                context,
                node_id,
                AudioNodeType::AudioWorkletNode,
                ParamType::Worklet(index as u32),
                if descriptor.a_rate {
                    AutomationRate::A_rate
                } else {
                    AutomationRate::K_rate
                },
                descriptor.default_value,
                descriptor.min_value,
                descriptor.max_value,
            );
            let value = initial_value(&descriptor.name, descriptor.default_value);
            if value != descriptor.default_value {
                param.SetValue(Finite::wrap(value));
            }
            params.insert(DOMString::from(descriptor.name.clone()), param);
        }
        let parameters = AudioParamMap::new(cx, window, params);

        let node = reflect_dom_object_with_proto(
            cx,
            Box::new(AudioWorkletNode {
                node: AudioNode::new_inherited(
                    node_id,
                    context,
                    node_options,
                    number_of_inputs,
                    number_of_outputs,
                ),
                parameters: Dom::from_ref(&*parameters),
                port: Dom::from_ref(&*port1),
            }),
            window,
            proto,
        );

        // Step 13. Construct the processor on the AudioWorklet thread. The
        // rendering thread only calls it once the node is connected, which
        // happens after this message is queued on the same channel.
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let _ = audio_sender.send(AudioWorkletMsg::CreateProcessor(Box::new(
            ProcessorCreation {
                id,
                name,
                data,
                param_names: descriptors.into_iter().map(|d| d.name).collect(),
                node: Trusted::new(&*node),
                task_source,
            },
        )));
        Ok(node)
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-parameters>
    fn Parameters(&self) -> DomRoot<AudioParamMap> {
        DomRoot::from_ref(&*self.parameters)
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-port>
    fn Port(&self) -> DomRoot<MessagePort> {
        DomRoot::from_ref(&*self.port)
    }

    // https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-onprocessorerror
    event_handler!(processorerror, GetOnprocessorerror, SetOnprocessorerror);
}

