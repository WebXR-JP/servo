/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::{Heap, IsCallable, IsConstructor, JSObject};
use js::jsval::{JSVal, ObjectValue, UndefinedValue};
use js::rust::wrappers2::{
    Call, Construct1, JS_ClearPendingException, JS_DefineProperty, JS_GetPendingException, JS_GetElement, JS_NewPlainObject, JS_SetElement,
    NewArrayObject1,
};
use js::rust::{HandleObject, HandleValue, MutableHandleObject};
use js::typedarray::{Float32, Float32Array};
use log::warn;
use script_bindings::buffer_source::create_buffer_source;
use script_bindings::callback::{HasCallbackHolder, RootedCallback};
use script_bindings::cell::DomRefCell;
use script_bindings::conversions::StringificationBehavior;
use script_bindings::interfaces::HasOrigin;
use script_bindings::js::JS_IsExceptionPending;
use servo_base::id::PipelineId;
use servo_media::audio::audio_worklet_node::{
    AudioWorkletProcessRequest, AudioWorkletProcessResponse,
};
use servo_media::audio::block::{Block, FRAMES_PER_BLOCK_USIZE};
use servo_url::{MutableOrigin, ServoUrl};
use stylo_atoms::Atom;

use crate::dom::audioworkletnode::AudioWorkletNode;
use crate::dom::audioworkletthread::{
    ProcessorCreation, ProcessorParamDescriptor, ProcessorRegistry,
};
use crate::dom::bindings::codegen::Bindings::AudioParamBinding::AutomationRate;
use crate::dom::bindings::codegen::Bindings::AudioWorkletGlobalScopeBinding;
use crate::dom::bindings::codegen::Bindings::AudioWorkletGlobalScopeBinding::{
    AudioParamDescriptor, AudioWorkletGlobalScopeMethods,
};
use crate::dom::bindings::codegen::Bindings::VoidFunctionBinding::VoidFunction;
use crate::dom::bindings::conversions::{get_property, get_property_jsval};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::bindings::trace::HashMapTracedValues;
use crate::dom::messageport::MessagePort;
use crate::dom::worklet::WorkletExecutor;
use crate::dom::workletglobalscope::{WorkletGlobalScope, WorkletGlobalScopeInit};
use crate::realms::enter_auto_realm;
use crate::tasks::task_source::SendableTaskSource;

/// A processor constructed in this global, and what is needed to run it.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct ProcessorState {
    /// The `AudioWorkletProcessor` instance.
    #[ignore_malloc_size_of = "mozjs"]
    instance: Heap<JSVal>,
    /// The names of the node's AudioParams, in descriptor order.
    param_names: Vec<String>,
    /// The node on the control thread, to fire `processorerror` at.
    #[ignore_malloc_size_of = "Trusted"]
    node: Trusted<AudioWorkletNode>,
    #[ignore_malloc_size_of = "task source"]
    task_source: SendableTaskSource,
}

/// <https://webaudio.github.io/web-audio-api/#AudioWorkletGlobalScope>
#[dom_struct]
pub(crate) struct AudioWorkletGlobalScope {
    worklet_global: WorkletGlobalScope,
    sample_rate: f32,
    current_frame: Cell<u64>,
    current_time: Cell<f64>,
    /// <https://webaudio.github.io/web-audio-api/#node-name-to-processor-constructor-map>
    #[ignore_malloc_size_of = "mozjs"]
    processor_constructors: DomRefCell<HashMapTracedValues<String, Box<Heap<JSVal>>>>,
    /// The node name to parameter descriptor map, shared with the control thread.
    #[no_trace]
    #[ignore_malloc_size_of = "Arc"]
    registry: ProcessorRegistry,
    /// <https://webaudio.github.io/web-audio-api/#pending-processor-construction-data>
    pending_port: MutNullableDom<MessagePort>,
    #[ignore_malloc_size_of = "mozjs"]
    processors: DomRefCell<HashMapTracedValues<u64, Box<ProcessorState>>>,
}

impl AudioWorkletGlobalScope {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        pipeline_id: PipelineId,
        base_url: ServoUrl,
        inherited_secure_context: Option<bool>,
        executor: WorkletExecutor,
        init: &WorkletGlobalScopeInit,
        closing: Arc<AtomicBool>,
        sample_rate: f32,
        registry: ProcessorRegistry,
    ) -> DomRoot<AudioWorkletGlobalScope> {
        let global = Box::new(AudioWorkletGlobalScope {
            worklet_global: WorkletGlobalScope::new_inherited(
                pipeline_id,
                base_url,
                inherited_secure_context,
                executor,
                init,
                closing,
            ),
            sample_rate,
            current_frame: Cell::new(0),
            current_time: Cell::new(0.),
            processor_constructors: Default::default(),
            registry,
            pending_port: Default::default(),
            processors: Default::default(),
        });
        AudioWorkletGlobalScopeBinding::Wrap::<crate::DomTypeHolder>(cx, &global.origin(), global)
    }

    /// Take the port of the pending processor construction data, if any.
    pub(crate) fn take_pending_port(&self) -> Option<DomRoot<MessagePort>> {
        self.pending_port.take()
    }

    /// Queue a `processorerror` event at the node of a failed processor.
    fn queue_processor_error(&self, state: &ProcessorState) {
        let node = state.node.clone();
        state
            .task_source
            .queue(task!(audio_worklet_processor_error: move || {
                let node = node.root();
                node.global()
                    .task_manager()
                    .dom_manipulation_task_source()
                    .queue_simple_event(node.upcast(), Atom::from("processorerror"));
            }));
    }

    /// Log and clear the pending exception. Worklet globals have no console
    /// of their own, so the message goes to the log.
    #[expect(unsafe_code)]
    fn report_exception(&self, cx: &mut JSContext, what: &str) {
        rooted!(&in(cx) let mut exception = UndefinedValue());
        unsafe {
            if !JS_GetPendingException(cx, exception.handle_mut()) {
                warn!("AudioWorkletProcessor {what} failed");
                return;
            }
            JS_ClearPendingException(cx);
        }
        let message = if exception.is_object() {
            rooted!(&in(cx) let object = exception.to_object());
            get_property::<DOMString>(cx, object.handle(), c"message", StringificationBehavior::Default)
                .ok()
                .flatten()
                .map(String::from)
                .unwrap_or_default()
        } else {
            String::new()
        };
        unsafe { JS_ClearPendingException(cx) };
        warn!("AudioWorkletProcessor {what} threw: {message}");
    }

    /// <https://webaudio.github.io/web-audio-api/#instantiation-of-AudioWorkletNode-and-AudioWorkletProcessor>
    /// The steps that run on the rendering thread.
    #[expect(unsafe_code)]
    pub(crate) fn create_processor(&self, cx: &mut JSContext, creation: ProcessorCreation) {
        let ProcessorCreation {
            id,
            name,
            data,
            param_names,
            node,
            task_source,
        } = creation;
        let state = Box::new(ProcessorState {
            instance: Heap::default(),
            param_names,
            node,
            task_source,
        });

        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();

        rooted!(&in(cx) let mut constructor = UndefinedValue());
        match self.processor_constructors.borrow().get(&name) {
            Some(ctor) => constructor.set(ctor.get()),
            None => {
                warn!("No AudioWorkletProcessor registered as {name}");
                self.queue_processor_error(&state);
                return;
            },
        }

        // Deserialize [options, port] with the port transferred to this global.
        rooted!(&in(cx) let mut message = UndefinedValue());
        let ports = match structuredclone::read(cx, self.upcast(), data, message.handle_mut()) {
            Ok(ports) if message.is_object() && ports.len() == 1 => ports,
            _ => {
                warn!("Could not deserialize the options of AudioWorkletProcessor {name}");
                self.queue_processor_error(&state);
                return;
            },
        };
        rooted!(&in(cx) let message_object = message.to_object());
        rooted!(&in(cx) let mut options = UndefinedValue());
        unsafe {
            JS_GetElement(cx, message_object.handle(), 0, options.handle_mut());
        }

        // Set the pending processor construction data and construct the
        // processor. The AudioWorkletProcessor constructor consumes the port.
        self.pending_port.set(Some(&ports[0]));
        rooted!(&in(cx) let mut instance = null_mut::<JSObject>());
        rooted_vec!(let mut args);
        args.push(options.get());
        let args = js::jsapi::HandleValueArray::from(&args);
        unsafe {
            Construct1(cx, constructor.handle(), &args, instance.handle_mut());
        }
        self.pending_port.set(None);
        if JS_IsExceptionPending(cx) || instance.get().is_null() {
            self.report_exception(cx, "constructor");
            self.queue_processor_error(&state);
            return;
        }
        state.instance.set(ObjectValue(instance.get()));
        self.processors.borrow_mut().insert(id, state);
    }

    pub(crate) fn drop_processor(&self, id: u64) {
        self.processors.borrow_mut().remove(&id);
    }

    /// Create a Float32Array holding `data`, and append it to `array`.
    #[expect(unsafe_code)]
    fn push_float32_array(
        cx: &mut JSContext,
        array: HandleObject,
        index: u32,
        data: &[f32],
    ) -> Result<(), ()> {
        rooted!(&in(cx) let mut typed = null_mut::<JSObject>());
        create_buffer_source::<Float32>(cx, data, typed.handle_mut())?;
        rooted!(&in(cx) let value = ObjectValue(typed.get()));
        if unsafe { JS_SetElement(cx, array, index, value.handle()) } {
            Ok(())
        } else {
            Err(())
        }
    }

    /// Build `[[Float32Array per channel] per block]`.
    #[expect(unsafe_code)]
    fn new_block_arrays(
        cx: &mut JSContext,
        blocks: &[Block],
        mut rval: MutableHandleObject,
    ) -> Result<(), ()> {
        rooted!(&in(cx) let outer = unsafe { NewArrayObject1(cx, blocks.len()) });
        for (i, block) in blocks.iter().enumerate() {
            rooted!(&in(cx) let inner = unsafe { NewArrayObject1(cx, block.chan_count() as usize) });
            for chan in 0..block.chan_count() {
                if block.is_silence() {
                    let silence = [0.; FRAMES_PER_BLOCK_USIZE];
                    Self::push_float32_array(cx, inner.handle(), chan as u32, &silence)?;
                } else {
                    let data = block.data_chan(chan);
                    Self::push_float32_array(cx, inner.handle(), chan as u32, data)?;
                }
            }
            rooted!(&in(cx) let value = ObjectValue(inner.get()));
            if !unsafe { JS_SetElement(cx, outer.handle(), i as u32, value.handle()) } {
                return Err(());
            }
        }
        rval.set(outer.get());
        Ok(())
    }

    /// Read back `[[Float32Array per channel] per output]` into blocks.
    #[expect(unsafe_code)]
    fn read_block_arrays(
        cx: &mut JSContext,
        arrays: HandleObject,
        counts: &[u8],
    ) -> Option<Vec<Block>> {
        let mut blocks = Vec::with_capacity(counts.len());
        for (i, &count) in counts.iter().enumerate() {
            rooted!(&in(cx) let mut inner = UndefinedValue());
            unsafe {
                JS_GetElement(cx, arrays, i as u32, inner.handle_mut());
            }
            if !inner.is_object() {
                return None;
            }
            rooted!(&in(cx) let inner = inner.to_object());
            let mut data = Vec::with_capacity(count as usize * FRAMES_PER_BLOCK_USIZE);
            for chan in 0..count {
                rooted!(&in(cx) let mut typed = UndefinedValue());
                unsafe {
                    JS_GetElement(cx, inner.handle(), chan as u32, typed.handle_mut());
                }
                if !typed.is_object() {
                    return None;
                }
                let channel = Float32Array::from(typed.to_object())
                    .ok()?
                    .to_vec()?;
                if channel.len() != FRAMES_PER_BLOCK_USIZE {
                    return None;
                }
                data.extend_from_slice(&channel);
            }
            blocks.push(Block::for_vec(data));
        }
        Some(blocks)
    }

    /// <https://webaudio.github.io/web-audio-api/#rendering-loop>
    /// Step 4.4.4: invoke `process()` of one processor.
    #[expect(unsafe_code)]
    pub(crate) fn process(
        &self,
        cx: &mut JSContext,
        id: u64,
        request: AudioWorkletProcessRequest,
    ) -> Option<AudioWorkletProcessResponse> {
        self.current_frame.set(request.frame);
        self.current_time.set(request.time);

        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();

        rooted!(&in(cx) let mut instance = UndefinedValue());
        let param_names = {
            let processors = self.processors.borrow();
            let state = processors.get(&id)?;
            instance.set(state.instance.get());
            state.param_names.clone()
        };
        rooted!(&in(cx) let instance_object = instance.to_object());

        // Let processFunction be the result of Get(processor, "process").
        rooted!(&in(cx) let mut process = UndefinedValue());
        if get_property_jsval(cx, instance_object.handle(), c"process", process.handle_mut())
            .is_err() ||
            !process.is_object() ||
            !unsafe { IsCallable(process.to_object()) }
        {
            if JS_IsExceptionPending(cx) {
                self.report_exception(cx, "process lookup");
            } else {
                warn!("AudioWorkletProcessor.process is not callable");
            }
            self.fail_processor(id);
            return None;
        }

        rooted!(&in(cx) let mut inputs = null_mut::<JSObject>());
        rooted!(&in(cx) let mut outputs = null_mut::<JSObject>());
        let output_blocks: Vec<Block> = request
            .output_channel_counts
            .iter()
            .map(|&count| Block::for_channels_explicit(count))
            .collect();
        if Self::new_block_arrays(cx, &request.inputs, inputs.handle_mut()).is_err() ||
            Self::new_block_arrays(cx, &output_blocks, outputs.handle_mut()).is_err()
        {
            return None;
        }

        // The outputs array the processor sees may be modified by it; keep
        // our own references to the channel arrays to read back from.
        rooted!(&in(cx) let mut snapshot = null_mut::<JSObject>());
        snapshot.set(unsafe { NewArrayObject1(cx, output_blocks.len()) });
        for i in 0..output_blocks.len() {
            rooted!(&in(cx) let mut inner = UndefinedValue());
            unsafe {
                JS_GetElement(cx, outputs.handle(), i as u32, inner.handle_mut());
                JS_SetElement(cx, snapshot.handle(), i as u32, inner.handle());
            }
        }

        rooted!(&in(cx) let parameters = unsafe { JS_NewPlainObject(cx) });
        for (name, values) in param_names.iter().zip(request.params.iter()) {
            rooted!(&in(cx) let mut typed = null_mut::<JSObject>());
            if create_buffer_source::<Float32>(cx, values, typed.handle_mut()).is_err() {
                return None;
            }
            rooted!(&in(cx) let value = ObjectValue(typed.get()));
            let Ok(name) = std::ffi::CString::new(name.as_str()) else {
                continue;
            };
            unsafe {
                JS_DefineProperty(
                    cx,
                    parameters.handle(),
                    name.as_ptr(),
                    value.handle(),
                    js::jsapi::JSPROP_ENUMERATE as u32,
                );
            }
        }

        rooted_vec!(let mut args);
        args.push(ObjectValue(inputs.get()));
        args.push(ObjectValue(outputs.get()));
        args.push(ObjectValue(parameters.get()));
        let args = js::jsapi::HandleValueArray::from(&args);
        rooted!(&in(cx) let mut result = UndefinedValue());
        let ok = unsafe {
            Call(
                cx,
                instance.handle(),
                process.handle(),
                &args,
                result.handle_mut(),
            )
        };
        if !ok || JS_IsExceptionPending(cx) {
            self.report_exception(cx, "process");
            self.fail_processor(id);
            return None;
        }

        let outputs = Self::read_block_arrays(
            cx,
            snapshot.handle(),
            &request.output_channel_counts,
        )?;
        let keep_alive = to_boolean(result.handle());
        Some(AudioWorkletProcessResponse {
            outputs,
            keep_alive,
        })
    }

    /// Stop running a processor that threw, and tell its node.
    fn fail_processor(&self, id: u64) {
        if let Some(state) = self.processors.borrow_mut().remove(&id) {
            self.queue_processor_error(&state);
        }
    }
}

/// <https://tc39.es/ecma262/#sec-toboolean>
fn to_boolean(value: HandleValue) -> bool {
    if value.is_boolean() {
        value.to_boolean()
    } else if value.is_undefined() || value.is_null() {
        false
    } else if value.is_number() {
        let n = value.to_number();
        n != 0. && !n.is_nan()
    } else if value.is_string() {
        // An empty string is falsy. Checking it needs the string length.
        #[expect(unsafe_code)]
        unsafe {
            js::jsapi::JS_GetStringLength(value.to_string()) != 0
        }
    } else {
        true
    }
}

impl AudioWorkletGlobalScopeMethods<crate::DomTypeHolder> for AudioWorkletGlobalScope {
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-registerprocessor>
    #[expect(unsafe_code)]
    fn RegisterProcessor(
        &self,
        cx: &mut JSContext,
        name: DOMString,
        processor_ctor: RootedCallback<VoidFunction>,
    ) -> Fallible<()> {
        let name = String::from(name);
        rooted!(&in(cx) let ctor_obj = processor_ctor.callback_holder().get());
        rooted!(&in(cx) let ctor_val = ObjectValue(ctor_obj.get()));

        // Step 1. If name is an empty string, throw a NotSupportedError.
        if name.is_empty() {
            return Err(Error::NotSupported(Some(
                "The processor name must not be empty".into(),
            )));
        }
        // Step 2. If name already exists as a key in the node name to processor
        // constructor map, throw a NotSupportedError.
        if self.processor_constructors.borrow().contains_key(&name) {
            return Err(Error::NotSupported(Some(format!(
                "A processor is already registered as {name}"
            ))));
        }
        // Step 3. If the result of IsConstructor(processorCtor) is false, throw a TypeError.
        if !unsafe { IsConstructor(ctor_obj.get()) } {
            return Err(Error::Type(c"The processor is not a constructor".to_owned()));
        }
        // Step 4-5. Let prototype be the result of Get(processorCtor, "prototype").
        // If Type(prototype) is not Object, throw a TypeError.
        rooted!(&in(cx) let mut prototype = UndefinedValue());
        get_property_jsval(cx, ctor_obj.handle(), c"prototype", prototype.handle_mut())?;
        if !prototype.is_object() {
            return Err(Error::Type(c"The prototype is not an object".to_owned()));
        }
        // Step 6. Let parameterDescriptorsValue be the result of
        // Get(processorCtor, "parameterDescriptors").
        // Step 7. If it is not undefined, convert it to sequence<AudioParamDescriptor>.
        let descriptors: Vec<AudioParamDescriptor> =
            get_property(cx, ctor_obj.handle(), c"parameterDescriptors", ())?
                .unwrap_or_default();
        let mut params: Vec<ProcessorParamDescriptor> = Vec::with_capacity(descriptors.len());
        for descriptor in descriptors {
            let param_name = String::from(descriptor.name.clone());
            // Step 7.3.2. If paramName exists in paramNames, throw a NotSupportedError.
            if params.iter().any(|p| p.name == param_name) {
                return Err(Error::NotSupported(Some(format!(
                    "Duplicate AudioParam name {param_name}"
                ))));
            }
            // Step 7.3.4. If defaultValue is less than minValue or greater than
            // maxValue, throw an InvalidStateError.
            let (default_value, min_value, max_value) = (
                *descriptor.defaultValue,
                *descriptor.minValue,
                *descriptor.maxValue,
            );
            if default_value < min_value || default_value > max_value {
                return Err(Error::InvalidState(Some(format!(
                    "The default value of {param_name} is out of range"
                ))));
            }
            params.push(ProcessorParamDescriptor {
                name: param_name,
                default_value,
                min_value,
                max_value,
                a_rate: descriptor.automationRate == AutomationRate::A_rate,
            });
        }

        // Step 8. Append the key-value pair name → processorCtor to the node
        // name to processor constructor map.
        let ctor = Box::new(Heap::default());
        ctor.set(ctor_val.get());
        self.processor_constructors
            .borrow_mut()
            .insert(name.clone(), ctor);

        // Step 9. Queue a media element task to append name → descriptors to the
        // node name to parameter descriptor map. The map is shared with the
        // control thread, so updating it here makes it visible before the
        // addModule() promise resolves.
        self.registry.lock().unwrap().insert(name, params);
        Ok(())
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-currentframe>
    fn CurrentFrame(&self) -> u64 {
        self.current_frame.get()
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-currenttime>
    fn CurrentTime(&self) -> Finite<f64> {
        Finite::wrap(self.current_time.get())
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-samplerate>
    fn SampleRate(&self) -> Finite<f32> {
        Finite::wrap(self.sample_rate)
    }
}

impl HasOrigin for AudioWorkletGlobalScope {
    fn origin(&self) -> MutableOrigin {
        self.worklet_global.origin()
    }
}

