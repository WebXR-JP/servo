/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The thread that runs the `AudioWorkletGlobalScope` of one `BaseAudioContext`.
//!
//! Unlike the paint worklet, processors keep state between calls, so the
//! global lives on a single thread. The audio rendering thread of servo-media
//! calls `process()` through [`AudioWorkletProcessorHandle`], which sends a
//! request here and waits for the answer. This thread never waits on the
//! rendering thread or the script thread, so the wait cannot deadlock.

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded, select, unbounded};
use js::context::JSContext;
use js::jsapi::JSTracer;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::policy_container::PolicyContainer;
use net_traits::request::Destination;
use servo_base::id::{PipelineId, PipelineNamespace};
use servo_constellation_traits::StructuredSerializedData;
use servo_media::audio::audio_worklet_node::{
    AudioWorkletProcessRequest, AudioWorkletProcessResponse, AudioWorkletProcessorProxy,
};
use servo_url::{ImmutableOrigin, ServoUrl};
use style::thread_state::{self, ThreadState};

use crate::dom::RootedPromise;
use crate::dom::audioworkletglobalscope::AudioWorkletGlobalScope;
use crate::dom::audioworkletnode::AudioWorkletNode;
use crate::dom::bindings::codegen::Bindings::RequestBinding::RequestCredentials;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::trace::{JSTraceable, RootedTraceableBox};
use crate::dom::bindings::utils::define_all_exposed_interfaces;
use crate::dom::globalscope::GlobalScope;
use crate::dom::worklet::{
    PendingTasksStruct, WorkletControl, WorkletData, WorkletExecutor, WorkletId,
    WorkletThreadPool, fetch_and_invoke_a_worklet_script,
};
use crate::dom::workletglobalscope::{
    WorkletGlobalScope, WorkletGlobalScopeInit, WorkletGlobalScopeType,
};
use crate::messaging::CommonScriptMsg;
use crate::realms::enter_auto_realm;
use crate::runtime::script_runtime::Runtime;
use crate::tasks::task_source::SendableTaskSource;

/// How long the rendering thread waits for one `process()` call. A processor
/// that takes longer is treated as failed, so that a stuck worklet cannot
/// stall the rendering thread (and the script thread waiting on it) forever.
const PROCESS_TIMEOUT: Duration = Duration::from_secs(1);

/// An AudioParam descriptor registered with `registerProcessor()`.
#[derive(Clone, Debug)]
pub(crate) struct ProcessorParamDescriptor {
    pub(crate) name: String,
    pub(crate) default_value: f32,
    pub(crate) min_value: f32,
    pub(crate) max_value: f32,
    pub(crate) a_rate: bool,
}

/// <https://webaudio.github.io/web-audio-api/#node-name-to-parameter-descriptor-map>
pub(crate) type ProcessorRegistry = Arc<Mutex<HashMap<String, Vec<ProcessorParamDescriptor>>>>;

/// What the AudioWorklet thread needs to construct a processor.
pub(crate) struct ProcessorCreation {
    pub(crate) id: u64,
    pub(crate) name: String,
    /// `[options, port]`, with the port transferred.
    pub(crate) data: StructuredSerializedData,
    pub(crate) param_names: Vec<String>,
    pub(crate) node: Trusted<AudioWorkletNode>,
    pub(crate) task_source: SendableTaskSource,
}

/// Messages from the control and rendering threads to the AudioWorklet thread.
pub(crate) enum AudioWorkletMsg {
    CreateProcessor(Box<ProcessorCreation>),
    Process {
        id: u64,
        request: AudioWorkletProcessRequest,
        reply: Sender<Option<AudioWorkletProcessResponse>>,
    },
    DropProcessor(u64),
}

/// The proxy that the servo-media `AudioWorkletNode` engine calls.
pub(crate) struct AudioWorkletProcessorHandle {
    id: u64,
    sender: Sender<AudioWorkletMsg>,
}

impl AudioWorkletProcessorHandle {
    pub(crate) fn new(id: u64, sender: Sender<AudioWorkletMsg>) -> Self {
        Self { id, sender }
    }
}

impl AudioWorkletProcessorProxy for AudioWorkletProcessorHandle {
    fn process(
        &mut self,
        request: AudioWorkletProcessRequest,
    ) -> Option<AudioWorkletProcessResponse> {
        // A fresh channel per call, so that a late answer to a call that timed
        // out cannot be taken as the answer to the next one.
        let (reply, response) = bounded(1);
        self.sender
            .send(AudioWorkletMsg::Process {
                id: self.id,
                request,
                reply,
            })
            .ok()?;
        match response.recv_timeout(PROCESS_TIMEOUT) {
            Ok(response) => response,
            Err(_) => {
                warn!("AudioWorkletProcessor did not answer in time");
                None
            },
        }
    }
}

impl Drop for AudioWorkletProcessorHandle {
    fn drop(&mut self) {
        let _ = self.sender.send(AudioWorkletMsg::DropProcessor(self.id));
    }
}

/// A [`WorkletThreadPool`] made of one thread, for the AudioWorklet of one
/// `BaseAudioContext`.
#[derive(JSTraceable)]
pub(crate) struct AudioWorkletThreadPool {
    #[no_trace]
    data_sender: Sender<WorkletData>,
    #[no_trace]
    control_sender: Sender<WorkletControl>,
    #[no_trace]
    audio_sender: Sender<AudioWorkletMsg>,
    #[no_trace]
    registry: ProcessorRegistry,
}

impl Drop for AudioWorkletThreadPool {
    fn drop(&mut self) {
        let _ = self.data_sender.send(WorkletData::Quit);
    }
}

impl AudioWorkletThreadPool {
    /// Spawn the AudioWorklet thread. It quits when the pool is dropped.
    pub(crate) fn spawn(global_init: WorkletGlobalScopeInit, sample_rate: f32) -> Self {
        let (data_sender, data_receiver) = unbounded();
        let (control_sender, control_receiver) = unbounded();
        let (audio_sender, audio_receiver) = unbounded();
        let registry = ProcessorRegistry::default();
        let thread_init = AudioWorkletThreadInit {
            data_sender: data_sender.clone(),
            data_receiver,
            control_sender: control_sender.clone(),
            control_receiver,
            audio_receiver,
            global_init,
            sample_rate,
            registry: registry.clone(),
        };
        thread::Builder::new()
            .name("AudioWorklet".to_owned())
            .spawn(move || AudioWorkletThread::run(thread_init))
            .expect("Couldn't start the AudioWorklet thread");
        Self {
            data_sender,
            control_sender,
            audio_sender,
            registry,
        }
    }

    pub(crate) fn audio_sender(&self) -> Sender<AudioWorkletMsg> {
        self.audio_sender.clone()
    }

    /// The AudioParam descriptors of the processor registered as `name`.
    pub(crate) fn descriptors(&self, name: &str) -> Option<Vec<ProcessorParamDescriptor>> {
        self.registry.lock().unwrap().get(name).cloned()
    }
}

impl WorkletThreadPool for AudioWorkletThreadPool {
    #[allow(clippy::too_many_arguments)]
    fn fetch_and_invoke_a_worklet_script(
        &self,
        pipeline_id: PipelineId,
        worklet_id: WorkletId,
        global_type: WorkletGlobalScopeType,
        origin: ImmutableOrigin,
        base_url: ServoUrl,
        script_url: UrlWithBlobClaim,
        policy_container: Arc<PolicyContainer>,
        credentials: RequestCredentials,
        pending_tasks_struct: PendingTasksStruct,
        promise: &RootedPromise,
        inherited_secure_context: Option<bool>,
    ) {
        // There is a single global scope, so a single pending task.
        pending_tasks_struct.set_counter_to(1);
        let _ = self
            .control_sender
            .send(WorkletControl::FetchAndInvokeAWorkletScript {
                pipeline_id,
                worklet_id,
                global_type,
                origin,
                base_url,
                script_url,
                policy_container,
                credentials,
                pending_tasks_struct,
                promise: TrustedPromise::from(promise),
                inherited_secure_context,
            });
    }

    fn exit_worklet(&self, worklet_id: WorkletId) {
        let _ = self
            .control_sender
            .send(WorkletControl::ExitWorklet(worklet_id));
    }

    fn wake_threads(&self) {
        let _ = self.data_sender.send(WorkletData::WakeUp);
    }

    fn perform_a_worklet_task(&self, worklet_id: WorkletId, worklet_task: super::WorkletTask) {
        let _ = self
            .data_sender
            .send(WorkletData::Task(worklet_id, worklet_task));
    }
}

struct AudioWorkletThreadInit {
    data_sender: Sender<WorkletData>,
    data_receiver: Receiver<WorkletData>,
    control_sender: Sender<WorkletControl>,
    control_receiver: Receiver<WorkletControl>,
    audio_receiver: Receiver<AudioWorkletMsg>,
    global_init: WorkletGlobalScopeInit,
    sample_rate: f32,
    registry: ProcessorRegistry,
}

#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct AudioWorkletThread {
    init: AudioWorkletThreadInit,
    /// The global scope. There is one per AudioWorklet, created by the first
    /// `addModule()`.
    global: Option<(WorkletId, Dom<AudioWorkletGlobalScope>)>,
    closing: Arc<AtomicBool>,
    /// The JS runtime. Dropped last.
    _runtime: Runtime,
}

#[expect(unsafe_code)]
unsafe impl JSTraceable for AudioWorkletThread {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        if let Some((_, ref global)) = self.global {
            unsafe { global.trace(trc) };
        }
    }
}

impl AudioWorkletThread {
    #[expect(unsafe_code)]
    fn run(init: AudioWorkletThreadInit) {
        thread_state::initialize(ThreadState::SCRIPT | ThreadState::IN_WORKER);
        // Transferring a MessagePort here creates a MessagePortRouterId, which
        // needs a pipeline namespace on this thread.
        PipelineNamespace::auto_install();
        let runtime = Runtime::new(None);
        let mut cx = unsafe { runtime.cx() };
        let mut thread = RootedTraceableBox::new(AudioWorkletThread {
            init,
            global: None,
            closing: Arc::new(AtomicBool::new(false)),
            _runtime: runtime,
        });
        thread.event_loop(&mut cx);
        thread.closing.store(true, Ordering::SeqCst);
        if let Some((_, global)) = thread.global.take() {
            global.upcast::<GlobalScope>().tear_down();
        }
    }

    fn event_loop(&mut self, cx: &mut JSContext) {
        loop {
            select! {
                recv(self.init.data_receiver) -> message => match message {
                    Ok(WorkletData::Task(worklet_id, task)) => {
                        if let Some(global) = self.global_for(worklet_id) {
                            task(cx, global.upcast());
                        }
                    },
                    Ok(WorkletData::Quit) | Err(_) => return,
                    Ok(_) => {},
                },
                recv(self.init.control_receiver) -> message => match message {
                    Ok(control) => self.process_control(cx, control),
                    Err(_) => return,
                },
                recv(self.init.audio_receiver) -> message => match message {
                    Ok(message) => self.process_audio(cx, message),
                    Err(_) => return,
                },
            }
            if let Some((_, ref global)) = self.global {
                let global = DomRoot::from_ref(&**global);
                global.upcast::<WorkletGlobalScope>().perform_a_microtask_checkpoint(cx);
            }
        }
    }

    fn global_for(&self, worklet_id: WorkletId) -> Option<DomRoot<AudioWorkletGlobalScope>> {
        match self.global {
            Some((id, ref global)) if id == worklet_id => Some(DomRoot::from_ref(&**global)),
            _ => None,
        }
    }

    fn process_audio(&mut self, cx: &mut JSContext, message: AudioWorkletMsg) {
        let global = self.global.as_ref().map(|(_, global)| DomRoot::from_ref(&**global));
        match message {
            AudioWorkletMsg::CreateProcessor(creation) => match global {
                Some(global) => global.create_processor(cx, *creation),
                None => warn!("AudioWorkletNode created before any module was added"),
            },
            AudioWorkletMsg::Process { id, request, reply } => {
                let response = global.and_then(|global| global.process(cx, id, request));
                let _ = reply.send(response);
            },
            AudioWorkletMsg::DropProcessor(id) => {
                if let Some(global) = global {
                    global.drop_processor(id);
                }
            },
        }
    }

    fn process_control(&mut self, cx: &mut JSContext, control: WorkletControl) {
        match control {
            WorkletControl::ExitWorklet(worklet_id) => {
                if matches!(self.global, Some((id, _)) if id == worklet_id) &&
                    let Some((_, global)) = self.global.take()
                {
                    global.upcast::<GlobalScope>().tear_down();
                }
            },
            WorkletControl::FetchAndInvokeAWorkletScript {
                pipeline_id,
                worklet_id,
                global_type: _,
                origin,
                base_url,
                script_url,
                policy_container,
                credentials,
                pending_tasks_struct,
                promise,
                inherited_secure_context,
            } => {
                let global = self.get_or_create_global(
                    cx,
                    pipeline_id,
                    worklet_id,
                    base_url,
                    inherited_secure_context,
                );
                fetch_and_invoke_a_worklet_script(
                    global.upcast(),
                    pipeline_id,
                    origin,
                    script_url,
                    policy_container,
                    credentials,
                    pending_tasks_struct,
                    promise,
                    Destination::AudioWorklet,
                    self.init.global_init.to_script_thread_sender.clone(),
                    cx,
                );
            },
            WorkletControl::Common(worklet_id, script_msg) => {
                if let CommonScriptMsg::Task(_, task, _, _) = script_msg &&
                    let Some(global) = self.global_for(worklet_id)
                {
                    let mut realm = enter_auto_realm(cx, global.upcast::<GlobalScope>());
                    let cx = &mut realm;
                    task.run_box(cx);
                }
            },
        }
    }

    fn get_or_create_global(
        &mut self,
        cx: &mut JSContext,
        pipeline_id: PipelineId,
        worklet_id: WorkletId,
        base_url: ServoUrl,
        inherited_secure_context: Option<bool>,
    ) -> DomRoot<AudioWorkletGlobalScope> {
        if let Some(global) = self.global_for(worklet_id) {
            return global;
        }
        let executor = WorkletExecutor {
            worklet_id,
            primary_sender: self.init.data_sender.clone(),
            hot_backup_sender: self.init.data_sender.clone(),
            cold_backup_sender: self.init.data_sender.clone(),
            control_sender: self.init.control_sender.clone(),
        };
        let global = AudioWorkletGlobalScope::new(
            cx,
            pipeline_id,
            base_url,
            inherited_secure_context,
            executor,
            &self.init.global_init,
            self.closing.clone(),
            self.init.sample_rate,
            self.init.registry.clone(),
        );
        {
            let mut realm = enter_auto_realm(cx, &*global);
            let mut realm = realm.current_realm();
            define_all_exposed_interfaces(&mut realm, global.upcast());
        }
        self.global = Some((worklet_id, Dom::from_ref(&*global)));
        global
    }
}
