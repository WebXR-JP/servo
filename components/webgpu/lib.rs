/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use canvas_context::WebGpuExternalImageMap;
pub use canvas_context::{ContextData, WebGpuExternalImages};
use log::warn;
use servo_base::generic_channel::{self, GenericReceiver};
pub use webgpu_traits::set_xr_vulkan_device_uuid;
use webgpu_traits::{WebGPU, WebGPUMsg};
use wgpu_thread::WGPU;

mod encoders;
mod poll_thread;
mod wgpu_thread;

use std::borrow::Cow;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use paint_api::{CrossProcessPaintApi, WebRenderExternalImageIdManager};
use servo_config::pref;

pub mod canvas_context;

static ACTIVE_WGPU_THREADS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct WgpuThreadGuard;

impl WgpuThreadGuard {
    fn acquire() -> Self {
        let (lock, _) = &ACTIVE_WGPU_THREADS;
        let mut count = lock.lock().unwrap();
        *count += 1;
        Self
    }
}

impl Drop for WgpuThreadGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &ACTIVE_WGPU_THREADS;
        let mut count = lock.lock().unwrap();
        *count = count.saturating_sub(1);
        cvar.notify_all();
    }
}

/// 終了時に起動済みの全 WebGPU スレッドと Vulkan デバイス破棄完了を待機する。
pub fn wait_for_webgpu_shutdown() {
    let (lock, cvar) = &ACTIVE_WGPU_THREADS;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut count = lock.lock().unwrap();
    while *count > 0 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            warn!("Timed out waiting for {} WebGPU thread(s) to shut down", *count);
            break;
        }
        let (guard, timeout_res) = cvar.wait_timeout(count, remaining).unwrap();
        count = guard;
        if timeout_res.timed_out() && *count > 0 {
            warn!("Timed out waiting for {} WebGPU thread(s) to shut down", *count);
            break;
        }
    }
}

pub fn start_webgpu_thread(
    paint_api: CrossProcessPaintApi,
    webrender_external_image_id_manager: WebRenderExternalImageIdManager,
    wgpu_image_map: WebGpuExternalImageMap,
) -> Option<(WebGPU, GenericReceiver<WebGPUMsg>)> {
    if !pref!(dom_webgpu_enabled) {
        return None;
    }
    let (sender, receiver) = match generic_channel::channel() {
        Some(sender_and_receiver) => sender_and_receiver,
        None => {
            warn!("Failed to create sender and receiver for WGPU thread",);
            return None;
        },
    };
    let sender_clone = sender.clone();

    let (script_sender, script_recv) = match generic_channel::channel() {
        Some(sender_and_receiver) => sender_and_receiver,
        None => {
            warn!("Failed to create receiver and sender for WGPU thread",);
            return None;
        },
    };

    let thread_guard = WgpuThreadGuard::acquire();
    if let Err(e) = std::thread::Builder::new()
        .name("WGPU".to_owned())
        .spawn(move || {
            let _guard = thread_guard;
            let exit_sender = WGPU::new(
                receiver,
                sender_clone,
                script_sender,
                paint_api,
                webrender_external_image_id_manager,
                wgpu_image_map,
            )
            .run();
            // `WGPU` と `Poller` の破棄完了後に Exit 応答を返す。
            if let Some(exit_sender) = exit_sender {
                if let Err(e) = exit_sender.send(()) {
                    warn!("Failed to send response to WebGPURequest::Exit ({})", e);
                }
            }
        })
    {
        warn!("Failed to spawn WGPU thread ({})", e);
        return None;
    }
    Some((WebGPU(sender), script_recv))
}
