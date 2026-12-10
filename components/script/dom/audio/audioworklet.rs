/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object;

use crate::dom::audioworkletthread::AudioWorkletThreadPool;
use crate::dom::bindings::codegen::Bindings::AudioWorkletBinding::AudioWorkletMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::window::Window;
use crate::dom::worklet::{Worklet, WorkletThreadPool};
use crate::dom::workletglobalscope::{WorkletGlobalScopeInit, WorkletGlobalScopeType};

/// <https://webaudio.github.io/web-audio-api/#AudioWorklet>
#[dom_struct]
pub(crate) struct AudioWorklet {
    worklet: Worklet,
    /// The single thread that runs this worklet's global scope.
    #[ignore_malloc_size_of = "Rc"]
    thread_pool: Rc<AudioWorkletThreadPool>,
}

impl AudioWorklet {
    pub(crate) fn new(cx: &mut JSContext, window: &Window, sample_rate: f32) -> DomRoot<AudioWorklet> {
        let thread_pool = Rc::new(AudioWorkletThreadPool::spawn(
            WorkletGlobalScopeInit::from(window),
            sample_rate,
        ));
        let worklet_thread_pool = thread_pool.clone();
        reflect_dom_object(
            cx,
            Box::new(AudioWorklet {
                worklet: Worklet::new_inherited(
                    window,
                    WorkletGlobalScopeType::Audio,
                    Box::new(move || worklet_thread_pool as Rc<dyn WorkletThreadPool>),
                ),
                thread_pool,
            }),
            window,
        )
    }

    pub(crate) fn thread_pool(&self) -> Rc<AudioWorkletThreadPool> {
        self.thread_pool.clone()
    }
}

impl AudioWorkletMethods<crate::DomTypeHolder> for AudioWorklet {}
