/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! 常駐 OpenXR シェル（Linux / `XR_KHR_vulkan_enable2` 専用）。
//!
//! 起動時に単一の `XrSession<Vulkan>` を確立し、破棄せずに維持したまま、
//! 2D 平面ブラウザ（`CompositionLayerQuad`）と WebXR `immersive-vr`
//! （`CompositionLayerProjection`）を動的に切り替えて提示する。

use std::collections::HashMap;
use std::ffi::c_void;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ash::vk;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use euclid::{Angle, Point2D, Rect, RigidTransform3D, Rotation3D, Size2D, Transform3D, Vector3D};
use glow::{self as gl, HasContext, PixelUnpackData};
use log::{error, info, warn};
use openxr::{
    self, ActionSet, ActiveActionSet, CompositionLayerBase, CompositionLayerFlags,
    CompositionLayerProjection, CompositionLayerProjectionView, CompositionLayerQuad,
    EnvironmentBlendMode, Extent2Df, Extent2Di, FrameState, FrameStream, FrameWaiter, Instance,
    Posef, Quaternionf, ReferenceSpaceType, Session, SessionState, Space, SpaceLocationFlags,
    Swapchain, SwapchainCreateFlags, SwapchainCreateInfo, SwapchainSubImage, SwapchainUsageFlags,
    Vector3f, ViewConfigurationType, Vulkan,
};
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use webxr_api::util::ClipPlanes;
use webxr_api::{
    BaseSpace, ContextId, DeviceAPI, DiscoveryAPI, Error, Event, EventBuffer, Floor, Frame,
    GLContexts, InputId, InputSource, LayerGrandManager, LayerId, LayerInit, LayerManager,
    LayerManagerAPI, LeftEye, Native, Quitter, RightEye, SelectKind, Session as WebXrSession,
    SessionBuilder, SessionInit, SessionMode, SubImage, SubImages, ViewerPose, Viewports, Views,
    Visibility, WebGpuLayerExport, WebGpuLayerInit,
};

use super::graphics_egl::{
    self, DmaBufExport, EGLDisplay, EGLImageKHR, EGL_GL_TEXTURE_2D_KHR, EGL_IMAGE_PRESERVED_KHR,
    EGL_NONE, EGL_NO_IMAGE_KHR, EGL_TRUE,
};
use super::input::OpenXRInput;
use super::interaction_profiles::get_profiles_from_path;
use super::shell_vulkan::{ExportedOpaqueImage, ImportedDmaBufImage, VulkanContext};
use super::xdev::XDevTrackers;
use super::{
    AppInfo, CreatedInstance, HEIGHT, IDENTITY_POSE, VIEW_INIT, ViewInfo, create_stage_space,
    create_vulkan_instance, floor_transform, floor_update_event, image_rect, locate_floor_height,
    transform,
};
use crate::SurfmanGL;
use crate::gl_utils::GlClearer;

/// 2D ブラウザパネルの初期距離（メートル）。
const PANEL_DISTANCE_M: f32 = 1.6;
/// 2D ブラウザパネルの横幅（メートル）。
const PANEL_WIDTH_M: f32 = 1.8;
/// 左手 Y ボタン長押しで WebXR を強制離脱させるまでの時間。
const WEBXR_EXIT_HOLD_DURATION: Duration = Duration::from_millis(800);
/// `wait_image` の有限待ち時間（ナノ秒）。
const WAIT_TIMEOUT_NANOS: i64 = 500_000_000;
/// WebXR 待機中（フレーム要求停止時）にキープアライブフレームを打つ間隔。
const WEBXR_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(100);
/// 2D モードでサムスティックによるスクロール入力の倍率（px 相当）。
const THUMBSTICK_SCROLL_SCALE: f32 = 40.0;
/// 2D モードでサムスティックのデッドゾーン。
const THUMBSTICK_DEADZONE: f32 = 0.15;
/// 2D カーソル合成の半径（ピクセル）。
const CURSOR_RADIUS_PX: i32 = 7;
/// `XR_COPY_DIAG` の診断出力上限回数（モード切替ごと）。
const DIAG_LIMIT: u32 = 3;

/// 常駐 OpenXR シェルから embedder（winit 側）へ通知するイベント。
#[derive(Clone, Debug)]
pub enum OpenXrShellEvent {
    PointerMove { u: f32, v: f32 },
    PointerLeave,
    PointerButton { u: f32, v: f32, pressed: bool },
    Scroll { u: f32, v: f32, dx: f32, dy: f32 },
    ModeChanged { webxr_active: bool },
    SessionExited,
}

/// 2D ブラウザの最新フレーム（top-down RGBA8）。
struct BrowserFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// 2D カーソル状態。UV は `[0, 1]^2`（左上が `(0, 0)`）。
#[derive(Clone, Copy, Debug, PartialEq)]
struct QuadCursor {
    u: f32,
    v: f32,
    pressed: bool,
}

/// 常駐ホストスレッドへの制御コマンド。
enum HostCmd {
    AttachWebXr {
        is_webgpu: bool,
        reply: Sender<Result<AttachInfo, Error>>,
    },
    SetWebXrQuitter {
        quitter: Quitter,
    },
    CreateWebXrLayer {
        layer_id: LayerId,
        width: i32,
        height: i32,
        dmabuf: DmaBufExport,
        reply: Sender<Result<(), Error>>,
    },
    CreateWebGpuLayer {
        init: WebGpuLayerInit,
        reply: Sender<Result<WebGpuLayerExport, Error>>,
    },
    DestroyWebXrLayer {
        layer_id: LayerId,
        reply: Sender<()>,
    },
    BeginWebXrFrame {
        layer_ids: Vec<LayerId>,
        clip_planes: ClipPlanes,
        reply: Sender<Result<WebXrFrameData, FrameError>>,
    },
    EndWebXrFrame {
        layer_ids: Vec<LayerId>,
        reply: Sender<Result<(), Error>>,
    },
    DetachWebXr {
        reply: Sender<()>,
    },
    RequestExitWebXr,
    RecenterPanel,
    Shutdown {
        reply: Sender<()>,
    },
}

/// WebXR 開始時にデバイス／層管理側へ返す基本情報。
#[derive(Clone)]
struct AttachInfo {
    viewports: Viewports,
    primary_blend_mode: EnvironmentBlendMode,
    supports_mutable_fov: bool,
    initial_inputs: Vec<InputSource>,
    visibility: Visibility,
}

/// ホスト側の OpenXR イベントからデバイス側へ転送するイベント。
enum HostWebXrEvent {
    VisibilityChange(Visibility),
    UpdateInput(InputId, InputSource),
    ReferenceSpaceChanged(BaseSpace, RigidTransform3D<f32, webxr_api::ApiSpace, webxr_api::ApiSpace>),
}

/// WebXR 1 フレーム分のトラッキング・入力情報。
struct WebXrFrameData {
    viewer_transform: RigidTransform3D<f32, webxr_api::Viewer, Native>,
    views: Views,
    inputs: Vec<webxr_api::InputFrame>,
    predicted_display_time: f64,
    /// STAGE で測った、LOCAL の原点から床までの高さ（m）。測れなかったフレームは `None`。
    floor_height: Option<f32>,
    select_events: Vec<(InputId, SelectKind, webxr_api::SelectEvent)>,
    input_changed: (bool, bool),
    pending_events: Vec<HostWebXrEvent>,
    trackers: Vec<webxr_api::TrackerFrame>,
}

/// `BeginWebXrFrame` の失敗理由。
enum FrameError {
    ExitRequested,
    SessionLost,
}

/// embedder から常駐 OpenXR シェルを制御するハンドル。
#[derive(Clone)]
pub struct OpenXrShellHandle {
    shared: Arc<ShellShared>,
}

struct ShellShared {
    cmd_tx: Sender<HostCmd>,
    latest_frame: Mutex<Option<BrowserFrame>>,
    event_rx: Receiver<OpenXrShellEvent>,
    webxr_active: AtomicBool,
    alive: AtomicBool,
    supports_hands: AtomicBool,
    enable_webgpu: bool,
    vulkan_device_uuid: Mutex<Option<[u8; 16]>>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for ShellShared {
    fn drop(&mut self) {
        self.shutdown_internal();
    }
}

impl ShellShared {
    fn shutdown_internal(&self) {
        if self.alive.swap(false, Ordering::SeqCst) {
            let (tx, rx) = crossbeam_channel::bounded(1);
            if self.cmd_tx.send(HostCmd::Shutdown { reply: tx }).is_ok() {
                let _ = rx.recv_timeout(Duration::from_secs(3));
            }
        }
        if let Ok(mut guard) = self.join_handle.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

impl OpenXrShellHandle {
    /// 常駐 OpenXR ホストスレッドを起動し、`XrSession<Vulkan>` の開始まで同期で待つ。
    pub fn start(
        app_info: AppInfo,
        on_event: Box<dyn Fn() + Send + Sync>,
        enable_webgpu: bool,
    ) -> Result<Self, String> {
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let (init_tx, init_rx) = crossbeam_channel::bounded::<Result<(), String>>(1);

        let shared = Arc::new(ShellShared {
            cmd_tx,
            latest_frame: Mutex::new(None),
            event_rx,
            webxr_active: AtomicBool::new(false),
            alive: AtomicBool::new(true),
            supports_hands: AtomicBool::new(false),
            enable_webgpu,
            vulkan_device_uuid: Mutex::new(None),
            join_handle: Mutex::new(None),
        });

        let shared_for_thread = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("xrift-openxr-shell".to_string())
            .spawn(move || {
                host_thread_main(
                    app_info,
                    cmd_rx,
                    event_tx,
                    on_event,
                    shared_for_thread,
                    init_tx,
                );
            })
            .map_err(|e| format!("OpenXR シェルスレッドの起動に失敗: {e}"))?;

        match init_rx.recv() {
            Ok(Ok(())) => {
                *shared.join_handle.lock().unwrap() = Some(handle);
                Ok(Self { shared })
            },
            Ok(Err(err)) => {
                shared.alive.store(false, Ordering::SeqCst);
                let _ = handle.join();
                Err(err)
            },
            Err(_) => {
                shared.alive.store(false, Ordering::SeqCst);
                let _ = handle.join();
                Err("OpenXR シェルの初期化通知を受け取れない".into())
            },
        }
    }

    /// WebXR エンジンへ登録するディスカバリを返す。
    pub fn discovery(&self) -> OpenXrShellDiscovery {
        OpenXrShellDiscovery {
            shared: Arc::clone(&self.shared),
        }
    }

    /// 常駐シェルが確立した OpenXR 物理 GPU の Vulkan `deviceUUID` を返す。
    pub fn vulkan_device_uuid(&self) -> Option<[u8; 16]> {
        *self.shared.vulkan_device_uuid.lock().unwrap()
    }

    /// 2D ブラウザの最新描画フレーム（top-down RGBA8）を提出する。
    pub fn submit_browser_frame(&self, width: u32, height: u32, rgba: Vec<u8>) {
        if width == 0 || height == 0 {
            return;
        }
        let expected_len = (width as usize).saturating_mul(height as usize).saturating_mul(4);
        if rgba.len() != expected_len {
            warn!(
                "[xr-shell] 2D フレームのバイト数が一致しない: {}x{} len={}",
                width,
                height,
                rgba.len()
            );
            return;
        }
        if let Ok(mut slot) = self.shared.latest_frame.lock() {
            *slot = Some(BrowserFrame {
                width,
                height,
                rgba,
            });
        }
    }

    /// 現在 WebXR `immersive-vr` モードが有効か。
    pub fn is_webxr_active(&self) -> bool {
        self.shared.webxr_active.load(Ordering::Acquire)
    }

    /// ホストから届いたイベントを非ブロッキングで全件取り出す。
    pub fn poll_events(&self) -> Vec<OpenXrShellEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.shared.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// 実行中の WebXR セッションを終了させ、2D モードへ戻す。
    pub fn request_exit_webxr(&self) {
        let _ = self.shared.cmd_tx.send(HostCmd::RequestExitWebXr);
    }

    /// 2D ブラウザパネルを現在の HMD 正面へ再配置する。
    pub fn recenter_panel(&self) {
        let _ = self.shared.cmd_tx.send(HostCmd::RecenterPanel);
    }

    /// 常駐 OpenXR セッションを終了し、ホストスレッドを待機する（冪等）。
    pub fn shutdown(&self) {
        self.shared.shutdown_internal();
    }
}

/// 常駐 OpenXR シェルにぶら下がる WebXR ディスカバリ。
pub struct OpenXrShellDiscovery {
    shared: Arc<ShellShared>,
}

impl DiscoveryAPI<SurfmanGL> for OpenXrShellDiscovery {
    fn request_session(
        &mut self,
        mode: SessionMode,
        init: &SessionInit,
        xr: SessionBuilder<SurfmanGL>,
    ) -> Result<WebXrSession, Error> {
        if !self.supports_session(mode) {
            return Err(Error::NoMatchingDevice);
        }
        let mut supported_features = vec!["local-floor".into(), "bounded-floor".into()];
        if self.shared.supports_hands.load(Ordering::Acquire) {
            supported_features.push("hand-tracking".into());
        }
        if self.shared.enable_webgpu {
            supported_features.push("webgpu".into());
        }
        let granted_features = init.validate(mode, &supported_features)?;
        let shared = Arc::clone(&self.shared);
        xr.spawn(move |grand_manager| {
            OpenXrShellDevice::new(shared, granted_features, grand_manager)
        })
    }

    fn supports_session(&self, mode: SessionMode) -> bool {
        mode == SessionMode::ImmersiveVR && self.shared.alive.load(Ordering::Acquire)
    }
}

/// WebXR セッションスレッド側のデバイス実装。常駐ホストへ処理を委譲する。
struct OpenXrShellDevice {
    shared: Arc<ShellShared>,
    events: EventBuffer,
    layer_manager: LayerManager,
    webgpu_layers: HashMap<LayerId, WebGpuLayerInit>,
    attach_info: AttachInfo,
    granted_features: Vec<String>,
    clip_planes: ClipPlanes,
    detached: bool,
    /// LOCAL の原点から床までの高さ（m）。`local-floor` は LOCAL をこの分だけ下げたもの。
    floor_height: f32,
}

impl OpenXrShellDevice {
    fn new(
        shared: Arc<ShellShared>,
        granted_features: Vec<String>,
        grand_manager: LayerGrandManager<SurfmanGL>,
    ) -> Result<Self, Error> {
        let is_webgpu = granted_features.iter().any(|f| f == "webgpu");
        let (tx, rx) = crossbeam_channel::bounded(1);
        shared
            .cmd_tx
            .send(HostCmd::AttachWebXr {
                is_webgpu,
                reply: tx,
            })
            .map_err(|_| Error::CommunicationError)?;
        let attach_info = rx.recv().map_err(|_| Error::CommunicationError)??;

        let cmd_tx = shared.cmd_tx.clone();
        let viewports = attach_info.viewports.clone();
        let should_reverse_winding = !attach_info.supports_mutable_fov;
        let layer_manager = grand_manager.create_layer_manager(move |_contexts| {
            Ok(OpenXrShellLayerManager::new(
                cmd_tx,
                viewports,
                should_reverse_winding,
            ))
        })?;

        let mut events = EventBuffer::default();
        if !matches!(attach_info.visibility, Visibility::Visible) {
            events.callback(Event::VisibilityChange(attach_info.visibility));
        }

        Ok(Self {
            shared,
            events,
            layer_manager,
            webgpu_layers: HashMap::new(),
            attach_info,
            granted_features,
            clip_planes: ClipPlanes::default(),
            detached: false,
            floor_height: HEIGHT,
        })
    }

    /// 常駐ホストから WebXR モードを切り離す（冪等）。`XrSession` 自体は終了しない。
    fn detach(&mut self) {
        if self.detached {
            return;
        }
        self.detached = true;
        let (tx, rx) = crossbeam_channel::bounded(1);
        if self
            .shared
            .cmd_tx
            .send(HostCmd::DetachWebXr { reply: tx })
            .is_ok()
        {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
        self.events.callback(Event::SessionEnd);
    }
}

impl Drop for OpenXrShellDevice {
    fn drop(&mut self) {
        self.detach();
    }
}

impl DeviceAPI for OpenXrShellDevice {
    fn floor_transform(&self) -> Option<RigidTransform3D<f32, Native, Floor>> {
        Some(floor_transform(self.floor_height))
    }

    fn viewports(&self) -> Viewports {
        self.attach_info.viewports.clone()
    }

    fn create_layer(&mut self, context_id: ContextId, init: LayerInit) -> Result<LayerId, Error> {
        self.layer_manager.create_layer(context_id, init)
    }

    fn destroy_layer(&mut self, context_id: ContextId, layer_id: LayerId) {
        self.layer_manager.destroy_layer(context_id, layer_id)
    }

    fn create_webgpu_layer(&mut self, init: WebGpuLayerInit) -> Result<WebGpuLayerExport, Error> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.shared
            .cmd_tx
            .send(HostCmd::CreateWebGpuLayer { init, reply: tx })
            .map_err(|_| Error::CommunicationError)?;
        let export = rx.recv().map_err(|_| Error::CommunicationError)??;
        self.webgpu_layers.insert(export.layer_id, init);
        Ok(export)
    }

    fn destroy_webgpu_layer(&mut self, layer_id: LayerId) {
        self.webgpu_layers.remove(&layer_id);
        let (tx, rx) = crossbeam_channel::bounded(1);
        if self
            .shared
            .cmd_tx
            .send(HostCmd::DestroyWebXrLayer {
                layer_id,
                reply: tx,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    fn begin_animation_frame(&mut self, layers: &[(ContextId, LayerId)]) -> Option<Frame> {
        let layer_ids: Vec<LayerId> = layers.iter().map(|&(_, id)| id).collect();
        let (tx, rx) = crossbeam_channel::bounded(1);
        if self
            .shared
            .cmd_tx
            .send(HostCmd::BeginWebXrFrame {
                layer_ids,
                clip_planes: self.clip_planes,
                reply: tx,
            })
            .is_err()
        {
            self.detach();
            return None;
        }

        let frame_data = match rx.recv() {
            Ok(Ok(data)) => data,
            Ok(Err(FrameError::ExitRequested)) | Ok(Err(FrameError::SessionLost)) | Err(_) => {
                // `SessionThread` は `None` を返すと `quit()` を呼ばずに抜けるため、
                // ここで明示的に detach と `Event::SessionEnd` を確定させる。
                self.detach();
                return None;
            },
        };

        for ev in frame_data.pending_events {
            match ev {
                HostWebXrEvent::VisibilityChange(vis) => {
                    self.events.callback(Event::VisibilityChange(vis));
                },
                HostWebXrEvent::UpdateInput(id, src) => {
                    self.events.callback(Event::UpdateInput(id, src));
                },
                HostWebXrEvent::ReferenceSpaceChanged(space, tr) => {
                    self.events
                        .callback(Event::ReferenceSpaceChanged(space, tr));
                },
            }
        }

        let webgl_layers: Vec<(ContextId, LayerId)> = layers
            .iter()
            .copied()
            .filter(|&(_, id)| !self.webgpu_layers.contains_key(&id))
            .collect();
        let mut webgl_sub_images = if webgl_layers.is_empty() {
            Vec::new()
        } else {
            match self.layer_manager.begin_frame(&webgl_layers) {
                Ok(sub_images) => sub_images,
                Err(e) => {
                    error!("[xr-shell] LayerManager::begin_frame 失敗: {e:?}");
                    self.detach();
                    return None;
                },
            }
        };
        let mut webgl_iter = webgl_sub_images.drain(..);
        let mut sub_images = Vec::with_capacity(layers.len());
        for &(_, layer_id) in layers {
            if let Some(init) = self.webgpu_layers.get(&layer_id) {
                let view_sub_images = if init.array_layers >= 2 {
                    (0..2)
                        .map(|eye| SubImage {
                            color_texture: None,
                            depth_stencil_texture: None,
                            texture_array_index: Some(eye as u32),
                            viewport: Rect::new(
                                Point2D::zero(),
                                Size2D::new(init.width as i32, init.height as i32),
                            ),
                        })
                        .collect()
                } else {
                    let half_w = (init.width / 2).max(1) as i32;
                    let right_w = (init.width as i32 - half_w).max(1);
                    let h = init.height as i32;
                    vec![
                        SubImage {
                            color_texture: None,
                            depth_stencil_texture: None,
                            texture_array_index: None,
                            viewport: Rect::new(Point2D::zero(), Size2D::new(half_w, h)),
                        },
                        SubImage {
                            color_texture: None,
                            depth_stencil_texture: None,
                            texture_array_index: None,
                            viewport: Rect::new(Point2D::new(half_w, 0), Size2D::new(right_w, h)),
                        },
                    ]
                };
                sub_images.push(SubImages {
                    layer_id,
                    sub_image: None,
                    view_sub_images,
                });
            } else if let Some(si) = webgl_iter.next() {
                sub_images.push(si);
            }
        }

        let frame = Frame {
            pose: Some(ViewerPose {
                transform: frame_data.viewer_transform,
                views: frame_data.views,
            }),
            inputs: frame_data.inputs,
            events: floor_update_event(&mut self.floor_height, frame_data.floor_height)
                .into_iter()
                .collect(),
            sub_images,
            hit_test_results: vec![],
            predicted_display_time: frame_data.predicted_display_time,
            trackers: frame_data.trackers,
        };

        for (id, kind, select_ev) in frame_data.select_events {
            self.events
                .callback(Event::Select(id, kind, select_ev, frame.clone()));
        }
        if frame_data.input_changed.1 {
            self.events
                .callback(Event::InputChanged(InputId(1), frame.inputs[1].clone()));
        }
        if frame_data.input_changed.0 {
            self.events
                .callback(Event::InputChanged(InputId(0), frame.inputs[0].clone()));
        }

        Some(frame)
    }

    fn end_animation_frame(&mut self, layers: &[(ContextId, LayerId)]) {
        let webgl_layers: Vec<(ContextId, LayerId)> = layers
            .iter()
            .copied()
            .filter(|&(_, id)| !self.webgpu_layers.contains_key(&id))
            .collect();
        if !webgl_layers.is_empty() {
            if let Err(e) = self.layer_manager.end_frame(&webgl_layers) {
                error!("[xr-shell] LayerManager::end_frame 失敗: {e:?}");
            }
        }
        let layer_ids: Vec<LayerId> = layers.iter().map(|&(_, id)| id).collect();
        let (tx, rx) = crossbeam_channel::bounded(1);
        if self
            .shared
            .cmd_tx
            .send(HostCmd::EndWebXrFrame {
                layer_ids,
                reply: tx,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    fn initial_inputs(&self) -> Vec<InputSource> {
        self.attach_info.initial_inputs.clone()
    }

    fn set_event_dest(&mut self, dest: ProfileGenericCallback<Event>) {
        self.events.upgrade(dest);
    }

    fn quit(&mut self) {
        self.detach();
    }

    fn set_quitter(&mut self, quitter: Quitter) {
        let _ = self
            .shared
            .cmd_tx
            .send(HostCmd::SetWebXrQuitter { quitter });
    }

    fn update_clip_planes(&mut self, near: f32, far: f32) {
        self.clip_planes.update(near, far);
    }

    fn environment_blend_mode(&self) -> webxr_api::EnvironmentBlendMode {
        match self.attach_info.primary_blend_mode {
            EnvironmentBlendMode::OPAQUE => webxr_api::EnvironmentBlendMode::Opaque,
            EnvironmentBlendMode::ALPHA_BLEND => webxr_api::EnvironmentBlendMode::AlphaBlend,
            EnvironmentBlendMode::ADDITIVE => webxr_api::EnvironmentBlendMode::Additive,
            v => unimplemented!("unsupported blend mode: {:?}", v),
        }
    }

    fn granted_features(&self) -> &[String] {
        &self.granted_features
    }
}

/// WebGL スレッド上で動作するレイヤー管理。
struct ClientLayer {
    page_texture: gl::NativeTexture,
    depth_stencil_texture: Option<gl::NativeTexture>,
    egl_image: EGLImageKHR,
    display: EGLDisplay,
}

// SAFETY: `OpenXrShellLayerManager` は常に単一の WebGL スレッド上に閉じ込められており、
// `LayerManagerAPI` の全呼び出しはそのスレッドから来る。`EGLImageKHR` と `EGLDisplay` は
// 同一スレッド上で生成・破棄する。
unsafe impl Send for ClientLayer {}

struct OpenXrShellLayerManager {
    cmd_tx: Sender<HostCmd>,
    viewports: Viewports,
    layers: Vec<(ContextId, LayerId)>,
    client_layers: HashMap<LayerId, ClientLayer>,
    clearer: GlClearer,
}

impl OpenXrShellLayerManager {
    fn new(cmd_tx: Sender<HostCmd>, viewports: Viewports, should_reverse_winding: bool) -> Self {
        Self {
            cmd_tx,
            viewports,
            layers: Vec::new(),
            client_layers: HashMap::new(),
            clearer: GlClearer::new(should_reverse_winding),
        }
    }
}

impl LayerManagerAPI<SurfmanGL> for OpenXrShellLayerManager {
    fn create_layer(
        &mut self,
        contexts: &mut dyn GLContexts<SurfmanGL>,
        context_id: ContextId,
        init: LayerInit,
    ) -> Result<LayerId, Error> {
        let egl = graphics_egl::egl()?;
        let texture_size = init.texture_size(&self.viewports);
        let gl = contexts
            .bindings(context_id)
            .ok_or(Error::NoMatchingDevice)?;

        // SAFETY: `contexts.bindings(context_id)` が該当 WebGL コンテキストを current にする。
        let (display, source) =
            unsafe { ((egl.get_current_display)(), (egl.get_current_context)()) };
        if display.is_null() || source.is_null() {
            return Err(Error::BackendSpecific(
                "WebGL の文脈が current でない".into(),
            ));
        }

        // SAFETY: WebGL コンテキストが current であり、指定サイズの RGBA8 テクスチャを生成する。
        let page_texture =
            unsafe { graphics_egl::create_page_texture(gl, texture_size.width, texture_size.height)? };
        let attributes = [EGL_IMAGE_PRESERVED_KHR, EGL_TRUE, EGL_NONE];
        // SAFETY: `display` / `source` / `page_texture` は全て現行 WebGL コンテキストに属する有効値。
        let egl_image = unsafe {
            (egl.create_image_khr)(
                display,
                source,
                EGL_GL_TEXTURE_2D_KHR,
                page_texture.0.get() as usize as *mut c_void,
                attributes.as_ptr(),
            )
        };
        if egl_image == EGL_NO_IMAGE_KHR {
            let err = unsafe { (egl.get_error)() };
            // SAFETY: 生成失敗時は同コンテキスト上で `page_texture` を解放する。
            unsafe { gl.delete_texture(page_texture) };
            return Err(Error::BackendSpecific(format!(
                "eglCreateImageKHR(page texture) 0x{err:x}"
            )));
        }

        let dmabuf = match graphics_egl::export_dmabuf_from_egl_image(egl, display, egl_image) {
            Ok(dmabuf) => dmabuf,
            Err(e) => {
                // SAFETY: エクスポート失敗時はこのスレッドで作成した EGLImage とテクスチャを解放する。
                unsafe {
                    (egl.destroy_image_khr)(display, egl_image);
                    gl.delete_texture(page_texture);
                }
                return Err(e);
            },
        };

        let layer_id = LayerId::default();
        let (tx, rx) = crossbeam_channel::bounded(1);
        if self
            .cmd_tx
            .send(HostCmd::CreateWebXrLayer {
                layer_id,
                width: texture_size.width,
                height: texture_size.height,
                dmabuf,
                reply: tx,
            })
            .is_err()
        {
            // SAFETY: ホスト送信失敗時はこのスレッドで作成した EGLImage とテクスチャを解放する。
            unsafe {
                (egl.destroy_image_khr)(display, egl_image);
                gl.delete_texture(page_texture);
            }
            return Err(Error::CommunicationError);
        }

        match rx.recv() {
            Ok(Ok(())) => {},
            Ok(Err(e)) => {
                // SAFETY: ホスト側で層作成に失敗したため EGLImage とテクスチャを解放する。
                unsafe {
                    (egl.destroy_image_khr)(display, egl_image);
                    gl.delete_texture(page_texture);
                }
                return Err(e);
            },
            Err(_) => {
                // SAFETY: ホスト側が切断したため EGLImage とテクスチャを解放する。
                unsafe {
                    (egl.destroy_image_khr)(display, egl_image);
                    gl.delete_texture(page_texture);
                }
                return Err(Error::CommunicationError);
            },
        }

        let has_depth_stencil = match init {
            LayerInit::WebGLLayer { stencil, depth, .. } => stencil | depth,
            LayerInit::ProjectionLayer { stencil, depth, .. } => stencil | depth,
        };
        let depth_stencil_texture = if has_depth_stencil {
            let gl = contexts
                .bindings(context_id)
                .ok_or(Error::NoMatchingDevice)?;
            // SAFETY: WebGL コンテキストが current であり、深度ステンシル用テクスチャを作成する。
            unsafe {
                let tex = gl.create_texture().ok();
                gl.bind_texture(gl::TEXTURE_2D, tex);
                gl.tex_image_2d(
                    gl::TEXTURE_2D,
                    0,
                    gl::DEPTH24_STENCIL8 as _,
                    texture_size.width,
                    texture_size.height,
                    0,
                    gl::DEPTH_STENCIL,
                    gl::UNSIGNED_INT_24_8,
                    PixelUnpackData::Slice(None),
                );
                gl.bind_texture(gl::TEXTURE_2D, None);
                tex
            }
        } else {
            None
        };

        self.layers.push((context_id, layer_id));
        self.client_layers.insert(
            layer_id,
            ClientLayer {
                page_texture,
                depth_stencil_texture,
                egl_image,
                display,
            },
        );
        Ok(layer_id)
    }

    fn destroy_layer(
        &mut self,
        contexts: &mut dyn GLContexts<SurfmanGL>,
        context_id: ContextId,
        layer_id: LayerId,
    ) {
        self.clearer.destroy_layer(contexts, context_id, layer_id);
        self.layers.retain(|&ids| ids != (context_id, layer_id));
        let Some(layer) = self.client_layers.remove(&layer_id) else {
            return;
        };

        // 先にホスト側の `session_texture`・FBO・`Swapchain` を同期破棄してから、
        // WebGL スレッドで `EGLImageKHR` と `page_texture` を解放する。
        let (tx, rx) = crossbeam_channel::bounded(1);
        if self
            .cmd_tx
            .send(HostCmd::DestroyWebXrLayer {
                layer_id,
                reply: tx,
            })
            .is_ok()
        {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
        if let Ok(egl) = graphics_egl::egl() {
            // SAFETY: ホスト側の参照は上で同期解放済みであり、`layer.display` は有効。
            unsafe {
                (egl.destroy_image_khr)(layer.display, layer.egl_image);
            }
        }
        if let Some(gl) = contexts.bindings(context_id) {
            // SAFETY: `contexts.bindings` が該当コンテキストを current にする。
            unsafe {
                gl.delete_texture(layer.page_texture);
                if let Some(ds) = layer.depth_stencil_texture {
                    gl.delete_texture(ds);
                }
            }
        }
    }

    fn layers(&self) -> &[(ContextId, LayerId)] {
        &self.layers[..]
    }

    fn begin_frame(
        &mut self,
        contexts: &mut dyn GLContexts<SurfmanGL>,
        layers: &[(ContextId, LayerId)],
    ) -> Result<Vec<SubImages>, Error> {
        let viewports = &self.viewports;
        let clearer = &mut self.clearer;
        let client_layers = &self.client_layers;
        layers
            .iter()
            .map(|&(context_id, layer_id)| {
                let layer = client_layers.get(&layer_id).ok_or(Error::NoMatchingDevice)?;
                let color_texture = Some(layer.page_texture);
                let depth_stencil_texture = layer.depth_stencil_texture;
                let texture_size = Size2D::new(
                    viewports.viewports.iter().map(|v| v.origin.x + v.size.width).max().unwrap_or(0),
                    viewports.viewports.iter().map(|v| v.size.height).max().unwrap_or(0),
                );
                let sub_image = Some(SubImage {
                    color_texture: color_texture.map(|t| t.0),
                    depth_stencil_texture: depth_stencil_texture.map(|t| t.0),
                    texture_array_index: None,
                    viewport: Rect::new(Point2D::zero(), texture_size),
                });
                let view_sub_images = viewports
                    .viewports
                    .iter()
                    .map(|&viewport| SubImage {
                        color_texture: color_texture.map(|t| t.0),
                        depth_stencil_texture: depth_stencil_texture.map(|t| t.0),
                        texture_array_index: None,
                        viewport,
                    })
                    .collect();
                clearer.clear(
                    contexts,
                    context_id,
                    layer_id,
                    color_texture,
                    gl::TEXTURE_2D,
                    depth_stencil_texture,
                );
                Ok(SubImages {
                    layer_id,
                    sub_image,
                    view_sub_images,
                })
            })
            .collect()
    }

    fn end_frame(
        &mut self,
        contexts: &mut dyn GLContexts<SurfmanGL>,
        layers: &[(ContextId, LayerId)],
    ) -> Result<(), Error> {
        // 別コンテキストのホスト側から EGLImage 経由で読むため、WebGL の描画を先にフラッシュする。
        for &(context_id, _) in layers {
            if let Some(gl) = contexts.bindings(context_id) {
                // SAFETY: `contexts.bindings` が該当コンテキストを current にする。
                unsafe { gl.finish() };
            }
        }
        Ok(())
    }
}

/// WebXR レイヤーの描画ソース種別。
enum HostLayerSource {
    WebGlDmaBuf(ImportedDmaBufImage),
    WebGpuOpaqueFd(ExportedOpaqueImage),
}

/// ホストスレッド側の WebXR レイヤー資源。
struct HostWebXrLayer {
    swapchain: Swapchain<Vulkan>,
    images: Vec<u64>,
    format: vk::Format,
    source: HostLayerSource,
    width: i32,
    height: i32,
    acquired: Option<u32>,
    waited: bool,
}

impl HostWebXrLayer {
    fn destroy(mut self, vk: &VulkanContext) {
        if self.waited {
            let _ = self.swapchain.release_image();
            self.waited = false;
        }
        drop(self.swapchain);
        match self.source {
            HostLayerSource::WebGlDmaBuf(dmabuf) => dmabuf.destroy(vk),
            HostLayerSource::WebGpuOpaqueFd(exported) => exported.destroy(vk),
        }
    }
}

/// 2D パネル用スワップチェーン資源。
struct QuadSwapchain {
    swapchain: Swapchain<Vulkan>,
    images: Vec<u64>,
    format: vk::Format,
    width: u32,
    height: u32,
    has_image: bool,
}

/// WebXR 動作中のホスト側状態。
struct WebXrHostState {
    is_webgpu: bool,
    layers: HashMap<LayerId, HostWebXrLayer>,
    frame_in_progress: bool,
    current_frame_state: Option<FrameState>,
    last_frame_end: Instant,
    exit_hold_start: Option<Instant>,
    exit_requested: bool,
    quitter: Option<Quitter>,
    pending_events: Vec<HostWebXrEvent>,
    diag_count: u32,
}

impl WebXrHostState {
    fn new(is_webgpu: bool) -> Self {
        Self {
            is_webgpu,
            layers: HashMap::new(),
            frame_in_progress: false,
            current_frame_state: None,
            last_frame_end: Instant::now(),
            exit_hold_start: None,
            exit_requested: false,
            quitter: None,
            pending_events: Vec::new(),
            diag_count: 0,
        }
    }
}

enum ShellMode {
    Browser2D,
    WebXr(WebXrHostState),
}

struct OpenXrShellHost {
    // 2D / WebXR スワップチェーンと OpenXR 資源は `vk` より先に Drop する必要がある。
    quad_swapchain: Option<QuadSwapchain>,
    mode: ShellMode,
    left_hand: OpenXRInput,
    right_hand: OpenXRInput,
    /// 現在のインタラクションプロファイルに対応する WebXR の `profiles`。
    /// `InteractionProfileChanged` は常駐セッションの開始直後（2D モード中）に届くことが多いので、
    /// ここに覚えておき、後から始まる WebXR セッションの入力ソースにも付ける。
    input_profiles: Vec<String>,
    _action_set: ActionSet,
    viewer_space: Space,
    local_space: Space,
    /// `local-floor` の床を測るための STAGE。ランタイムが STAGE を持たないときは `None`。
    stage_space: Option<Space>,
    /// XR_MNDX_xdev_space のトラッカー（WiVRn の Generic Tracker など）。使えないランタイムでは `None`。
    xdev_trackers: Option<XDevTrackers<Vulkan>>,
    frame_stream: FrameStream<Vulkan>,
    frame_waiter: FrameWaiter,
    session: Session<Vulkan>,
    instance: Instance,
    vk: VulkanContext,
    left_view: ViewInfo<LeftEye>,
    right_view: ViewInfo<RightEye>,
    primary_blend_mode: EnvironmentBlendMode,
    supports_mutable_fov: bool,
    stopped: bool,
    session_state: SessionState,
    // 2D モード用状態
    last_browser_frame: Option<BrowserFrame>,
    panel_pose: Posef,
    panel_size: Extent2Df,
    panel_initialized: bool,
    recenter_requested: bool,
    last_cursor: Option<QuadCursor>,
    last_trigger_pressed: bool,
    last_squeeze_pressed: bool,
    diag_2d_count: u32,
    // 通信
    cmd_rx: Receiver<HostCmd>,
    event_tx: Sender<OpenXrShellEvent>,
    on_event: Box<dyn Fn() + Send + Sync>,
    shared: Arc<ShellShared>,
}

fn host_thread_main(
    app_info: AppInfo,
    cmd_rx: Receiver<HostCmd>,
    event_tx: Sender<OpenXrShellEvent>,
    on_event: Box<dyn Fn() + Send + Sync>,
    shared: Arc<ShellShared>,
    init_tx: Sender<Result<(), String>>,
) {
    let mut host = match OpenXrShellHost::initialize(
        app_info,
        cmd_rx,
        event_tx,
        on_event,
        Arc::clone(&shared),
    ) {
        Ok(host) => {
            let _ = init_tx.send(Ok(()));
            host
        },
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        },
    };

    host.run();
    drop(host);
}

impl OpenXrShellHost {
    fn initialize(
        app_info: AppInfo,
        cmd_rx: Receiver<HostCmd>,
        event_tx: Sender<OpenXrShellEvent>,
        on_event: Box<dyn Fn() + Send + Sync>,
        shared: Arc<ShellShared>,
    ) -> Result<Self, String> {
        let CreatedInstance {
            instance,
            supports_hands,
            system,
            supports_mutable_fov,
            supported_interaction_profiles,
            supports_xdev_space,
            ..
        } = create_vulkan_instance(true, &app_info)?;

        shared
            .supports_hands
            .store(supports_hands, Ordering::Release);

        let vk = VulkanContext::new(&instance, system)?;
        *shared.vulkan_device_uuid.lock().unwrap() = Some(vk.device_uuid);

        let info = vk.session_create_info();
        // SAFETY: `info` は上で構築した有効な Vulkan インスタンス・デバイス・キューを指す。
        let (session, frame_waiter, frame_stream) =
            unsafe { instance.create_session::<Vulkan>(system, &info) }
                .map_err(|e| format!("Instance::create_session (Vulkan) 失敗: {e:?}"))?;

        // ランタイムが READY になるまで最大 5 秒待つ（即時 begin 拒否対策）。
        let mut ready = false;
        let mut terminal: Option<SessionState> = None;
        let mut initial_state = SessionState::IDLE;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let mut buffer = openxr::EventDataBuffer::new();
            match instance.poll_event(&mut buffer) {
                Ok(Some(openxr::Event::SessionStateChanged(sc))) => {
                    initial_state = sc.state();
                    match sc.state() {
                        SessionState::READY
                        | SessionState::SYNCHRONIZED
                        | SessionState::VISIBLE
                        | SessionState::FOCUSED => {
                            ready = true;
                            break;
                        },
                        s @ (SessionState::STOPPING
                        | SessionState::EXITING
                        | SessionState::LOSS_PENDING) => {
                            terminal = Some(s);
                            break;
                        },
                        _ => {},
                    }
                },
                Ok(_) => {},
                Err(e) => return Err(format!("Instance::poll_event 失敗: {e:?}")),
            }
            thread::sleep(Duration::from_millis(5));
        }
        if let Some(state) = terminal {
            return Err(format!("READY 前に終端状態へ遷移した: {state:?}"));
        }
        if !ready {
            warn!("[xr-shell] OpenXR READY 待機がタイムアウトしたためそのまま begin を試みる");
        }

        session
            .begin(ViewConfigurationType::PRIMARY_STEREO)
            .map_err(|e| format!("Session::begin 失敗: {e:?}"))?;

        let local_space = session
            .create_reference_space(ReferenceSpaceType::LOCAL, IDENTITY_POSE)
            .map_err(|e| format!("create_reference_space(LOCAL) 失敗: {e:?}"))?;
        let viewer_space = session
            .create_reference_space(ReferenceSpaceType::VIEW, IDENTITY_POSE)
            .map_err(|e| format!("create_reference_space(VIEW) 失敗: {e:?}"))?;
        let stage_space = create_stage_space(&session);
        let xdev_trackers = if supports_xdev_space {
            XDevTrackers::new(&instance, &session)
        } else {
            None
        };

        let view_configs = instance
            .enumerate_view_configuration_views(system, ViewConfigurationType::PRIMARY_STEREO)
            .map_err(|e| format!("enumerate_view_configuration_views 失敗: {e:?}"))?;
        if view_configs.len() < 2 {
            return Err("PRIMARY_STEREO のビュー数が 2 未満".into());
        }
        let left_extent = Extent2Di {
            width: view_configs[0].recommended_image_rect_width as i32,
            height: view_configs[0].recommended_image_rect_height as i32,
        };
        let right_extent = Extent2Di {
            width: view_configs[1].recommended_image_rect_width as i32,
            height: view_configs[1].recommended_image_rect_height as i32,
        };
        let primary_blend_mode = instance
            .enumerate_environment_blend_modes(system, ViewConfigurationType::PRIMARY_STEREO)
            .map_err(|e| format!("enumerate_environment_blend_modes 失敗: {e:?}"))?[0];

        let (action_set, right_hand, left_hand) = OpenXRInput::setup_inputs(
            &instance,
            &session,
            supports_hands,
            supported_interaction_profiles,
        );

        info!(
            "[xr-shell] 常駐 OpenXR (Vulkan) セッションを開始した (view={}x{}, right={}x{})",
            left_extent.width, left_extent.height, right_extent.width, right_extent.height
        );

        Ok(Self {
            quad_swapchain: None,
            mode: ShellMode::Browser2D,
            left_hand,
            right_hand,
            input_profiles: Vec::new(),
            _action_set: action_set,
            viewer_space,
            local_space,
            stage_space,
            xdev_trackers,
            frame_stream,
            frame_waiter,
            session,
            instance,
            vk,
            left_view: ViewInfo {
                view: VIEW_INIT,
                extent: left_extent,
                cached_projection: Transform3D::identity(),
                zero_to_one: false,
            },
            right_view: ViewInfo {
                view: VIEW_INIT,
                extent: right_extent,
                cached_projection: Transform3D::identity(),
                zero_to_one: false,
            },
            primary_blend_mode,
            supports_mutable_fov,
            stopped: false,
            session_state: initial_state,
            last_browser_frame: None,
            panel_pose: Posef {
                orientation: Quaternionf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vector3f {
                    x: 0.0,
                    y: 0.0,
                    z: -PANEL_DISTANCE_M,
                },
            },
            panel_size: Extent2Df {
                width: PANEL_WIDTH_M,
                height: PANEL_WIDTH_M * (900.0 / 1280.0),
            },
            panel_initialized: false,
            recenter_requested: false,
            last_cursor: None,
            last_trigger_pressed: false,
            last_squeeze_pressed: false,
            diag_2d_count: 0,
            cmd_rx,
            event_tx,
            on_event,
            shared,
        })
    }

    fn emit_event(&self, ev: OpenXrShellEvent) {
        let _ = self.event_tx.send(ev);
        (self.on_event)();
    }

    fn viewports(&self) -> Viewports {
        let left_vp = Rect::new(
            Point2D::zero(),
            Size2D::new(self.left_view.extent.width, self.left_view.extent.height),
        );
        let right_vp = Rect::new(
            Point2D::new(self.left_view.extent.width, 0),
            Size2D::new(self.right_view.extent.width, self.right_view.extent.height),
        );
        Viewports {
            viewports: vec![left_vp, right_vp],
        }
    }

    fn current_visibility(&self) -> Visibility {
        match self.session_state {
            SessionState::VISIBLE => Visibility::VisibleBlurred,
            SessionState::STOPPING | SessionState::EXITING | SessionState::LOSS_PENDING => {
                Visibility::Hidden
            },
            _ => Visibility::Visible,
        }
    }

    fn run(&mut self) {
        loop {
            match self.mode {
                ShellMode::Browser2D => {
                    if !self.step_browser_2d() {
                        break;
                    }
                },
                ShellMode::WebXr(_) => {
                    if !self.step_webxr() {
                        break;
                    }
                },
            }
        }
        self.shutdown_session();
    }

    /// 2D ブラウザモードの 1 フレーム処理。終了要求・セッション喪失時は `false`。
    fn step_browser_2d(&mut self) -> bool {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                HostCmd::AttachWebXr { is_webgpu, reply } => {
                    let info = self.attach_webxr(is_webgpu);
                    let ok = info.is_ok();
                    let _ = reply.send(info);
                    if ok {
                        return true;
                    }
                },
                HostCmd::RecenterPanel => {
                    self.recenter_requested = true;
                },
                HostCmd::Shutdown { reply } => {
                    let _ = reply.send(());
                    return false;
                },
                HostCmd::DetachWebXr { reply } | HostCmd::DestroyWebXrLayer { reply, .. } => {
                    let _ = reply.send(());
                },
                HostCmd::CreateWebXrLayer { reply, .. } => {
                    let _ = reply.send(Err(Error::NoMatchingDevice));
                },
                HostCmd::CreateWebGpuLayer { reply, .. } => {
                    let _ = reply.send(Err(Error::NoMatchingDevice));
                },
                HostCmd::BeginWebXrFrame { reply, .. } => {
                    let _ = reply.send(Err(FrameError::ExitRequested));
                },
                HostCmd::EndWebXrFrame { reply, .. } => {
                    let _ = reply.send(Ok(()));
                },
                HostCmd::SetWebXrQuitter { .. } | HostCmd::RequestExitWebXr => {},
            }
        }

        if !self.poll_openxr_events() {
            self.shared.alive.store(false, Ordering::Release);
            self.emit_event(OpenXrShellEvent::SessionExited);
            return false;
        }
        if self.stopped {
            thread::sleep(Duration::from_millis(20));
            return true;
        }

        let frame_state = match self.frame_waiter.wait() {
            Ok(state) => state,
            Err(e) => {
                error!("[xr-shell] 2D FrameWaiter::wait 失敗: {e:?}");
                return false;
            },
        };
        if let Err(e) = self.frame_stream.begin() {
            error!("[xr-shell] 2D FrameStream::begin 失敗: {e:?}");
            return false;
        }

        let active_action_set = ActiveActionSet::new(&self._action_set);
        let _ = self.session.sync_actions(&[active_action_set]);

        if let Ok(viewer_loc) = self
            .viewer_space
            .locate(&self.local_space, frame_state.predicted_display_time)
        {
            let valid = viewer_loc
                .location_flags
                .intersects(SpaceLocationFlags::POSITION_VALID | SpaceLocationFlags::ORIENTATION_VALID);
            if valid && (!self.panel_initialized || self.recenter_requested) {
                self.panel_pose = panel_pose_in_front_of_viewer(&viewer_loc.pose, PANEL_DISTANCE_M);
                self.panel_initialized = true;
                self.recenter_requested = false;
            }
        }

        let new_cursor = self.process_2d_controller_input(&frame_state);
        let cursor_changed = new_cursor != self.last_cursor;
        if cursor_changed {
            self.last_cursor = new_cursor;
        }

        let latest_frame = self
            .shared
            .latest_frame
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());

        let frame_arrived = latest_frame.is_some();
        if let Some(frame) = latest_frame {
            self.panel_size = Extent2Df {
                width: PANEL_WIDTH_M,
                height: PANEL_WIDTH_M * (frame.height as f32 / frame.width as f32),
            };
            self.last_browser_frame = Some(frame);
        }
        let needs_upload = frame_arrived
            || cursor_changed
            || self.quad_swapchain.as_ref().is_none_or(|q| !q.has_image);
        if needs_upload {
            if let Some(frame) = self.last_browser_frame.take() {
                let res = self.upload_quad_frame(frame.width, frame.height, &frame.rgba, new_cursor);
                self.last_browser_frame = Some(frame);
                if let Err(e) = res {
                    error!("[xr-shell] 2D Quad アップロード失敗: {e}");
                }
            }
        }

        let end_res = if frame_state.should_render {
            if let Some(ref quad) = self.quad_swapchain {
                if quad.has_image {
                    let sub_rect = openxr::Rect2Di {
                        offset: openxr::Offset2Di { x: 0, y: 0 },
                        extent: Extent2Di {
                            width: quad.width as i32,
                            height: quad.height as i32,
                        },
                    };
                    let layer = CompositionLayerQuad::new()
                        .space(&self.local_space)
                        .eye_visibility(openxr::EyeVisibility::BOTH)
                        .layer_flags(CompositionLayerFlags::EMPTY)
                        .sub_image(
                            SwapchainSubImage::new()
                                .swapchain(&quad.swapchain)
                                .image_array_index(0)
                                .image_rect(sub_rect),
                        )
                        .pose(self.panel_pose)
                        .size(self.panel_size);
                    let base: &CompositionLayerBase<Vulkan> = &layer;
                    self.frame_stream.end(
                        frame_state.predicted_display_time,
                        self.primary_blend_mode,
                        &[base],
                    )
                } else {
                    self.frame_stream.end(
                        frame_state.predicted_display_time,
                        self.primary_blend_mode,
                        &[],
                    )
                }
            } else {
                self.frame_stream.end(
                    frame_state.predicted_display_time,
                    self.primary_blend_mode,
                    &[],
                )
            }
        } else {
            self.frame_stream.end(
                frame_state.predicted_display_time,
                self.primary_blend_mode,
                &[],
            )
        };

        if let Err(e) = end_res {
            error!("[xr-shell] 2D FrameStream::end 失敗: {e:?}");
        }
        true
    }

    fn process_2d_controller_input(&mut self, frame_state: &FrameState) -> Option<QuadCursor> {
        let right_aim = self.right_hand.aim_pose(frame_state, &self.local_space);
        let left_aim = self.left_hand.aim_pose(frame_state, &self.local_space);
        let (aim_pose, active_is_right) = match (right_aim, left_aim) {
            (Some(p), _) => (Some(p), true),
            (None, Some(p)) => (Some(p), false),
            (None, None) => (None, true),
        };

        let active_hand = if active_is_right {
            &self.right_hand
        } else {
            &self.left_hand
        };
        let trigger_pressed = active_hand.trigger_pressed(&self.session);
        let squeeze_pressed = self.right_hand.squeeze_pressed(&self.session)
            || self.left_hand.squeeze_pressed(&self.session);
        if squeeze_pressed && !self.last_squeeze_pressed {
            self.recenter_requested = true;
        }
        self.last_squeeze_pressed = squeeze_pressed;

        let hit = aim_pose.and_then(|pose| {
            let origin = pose.translation.to_untyped();
            let dir = pose
                .rotation
                .transform_vector3d(Vector3D::new(0.0, 0.0, -1.0))
                .to_untyped();
            intersect_ray_with_quad(origin, dir, &self.panel_pose, self.panel_size)
        });

        match hit {
            Some((u, v)) => {
                let moved = self
                    .last_cursor
                    .map_or(true, |prev| (prev.u - u).abs() > 1e-4 || (prev.v - v).abs() > 1e-4);
                if moved {
                    self.emit_event(OpenXrShellEvent::PointerMove { u, v });
                }
                if trigger_pressed != self.last_trigger_pressed {
                    self.emit_event(OpenXrShellEvent::PointerButton {
                        u,
                        v,
                        pressed: trigger_pressed,
                    });
                }
                let stick_y = active_hand.thumbstick_y(&self.session);
                if stick_y.abs() > THUMBSTICK_DEADZONE {
                    self.emit_event(OpenXrShellEvent::Scroll {
                        u,
                        v,
                        dx: 0.0,
                        dy: stick_y * THUMBSTICK_SCROLL_SCALE,
                    });
                }
                self.last_trigger_pressed = trigger_pressed;
                Some(QuadCursor {
                    u,
                    v,
                    pressed: trigger_pressed,
                })
            },
            None => {
                if self.last_cursor.is_some() {
                    self.emit_event(OpenXrShellEvent::PointerLeave);
                }
                if self.last_trigger_pressed && !trigger_pressed {
                    if let Some(prev) = self.last_cursor {
                        self.emit_event(OpenXrShellEvent::PointerButton {
                            u: prev.u,
                            v: prev.v,
                            pressed: false,
                        });
                    }
                }
                self.last_trigger_pressed = trigger_pressed;
                None
            },
        }
    }

    fn upload_quad_frame(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
        cursor: Option<QuadCursor>,
    ) -> Result<(), String> {
        let needs_recreate = self
            .quad_swapchain
            .as_ref()
            .is_none_or(|q| q.width != width || q.height != height);
        if needs_recreate {
            self.quad_swapchain = None;
            let formats = self
                .session
                .enumerate_swapchain_formats()
                .map_err(|e| format!("enumerate_swapchain_formats: {e:?}"))?;
            let format = VulkanContext::pick_swapchain_format(&formats)
                .map_err(|e| format!("{e:?}"))?;
            let mut usage_flags = SwapchainUsageFlags::COLOR_ATTACHMENT
                | SwapchainUsageFlags::TRANSFER_DST
                | SwapchainUsageFlags::SAMPLED;
            if graphics_egl::copy_diag_enabled() {
                usage_flags |= SwapchainUsageFlags::TRANSFER_SRC;
            }
            let swapchain = self
                .session
                .create_swapchain(&SwapchainCreateInfo {
                    create_flags: SwapchainCreateFlags::EMPTY,
                    usage_flags,
                    format: format.as_raw() as u32,
                    sample_count: 1,
                    width,
                    height,
                    face_count: 1,
                    array_size: 1,
                    mip_count: 1,
                })
                .map_err(|e| format!("create_swapchain(2D): {e:?}"))?;
            let images = swapchain
                .enumerate_images()
                .map_err(|e| format!("enumerate_images(2D): {e:?}"))?;
            info!(
                "[xr-shell] 2D Quad スワップチェーンを作成 ({width}x{height}, format={}, 画像 {} 枚)",
                format.as_raw(),
                images.len()
            );
            self.quad_swapchain = Some(QuadSwapchain {
                swapchain,
                images,
                format,
                width,
                height,
                has_image: false,
            });
        }

        let quad = self
            .quad_swapchain
            .as_mut()
            .expect("直上で作成したはず");
        let idx = quad
            .swapchain
            .acquire_image()
            .map_err(|e| format!("acquire_image(2D): {e:?}"))?;
        if let Err(e) = quad
            .swapchain
            .wait_image(openxr::Duration::from_nanos(WAIT_TIMEOUT_NANOS))
        {
            let _ = quad.swapchain.release_image();
            return Err(format!("wait_image(2D): {e:?}"));
        }

        let swapchain_image = *quad
            .images
            .get(idx as usize)
            .ok_or_else(|| format!("2D スワップチェーン画像範囲外: {idx}"))?;
        let quad_format = quad.format;

        let pixels = prepare_quad_pixels(rgba, width, height, cursor);
        if let Err(e) = self.vk.upload_rgba_to_swapchain_image(
            swapchain_image,
            quad_format,
            width,
            height,
            &pixels,
        ) {
            let _ = self
                .quad_swapchain
                .as_mut()
                .expect("存在")
                .swapchain
                .release_image();
            return Err(e);
        }

        if graphics_egl::copy_diag_enabled() && self.diag_2d_count < DIAG_LIMIT {
            self.diag_2d_count += 1;
            log_2d_texture_pixels(
                &mut self.vk,
                swapchain_image,
                quad_format,
                width as i32,
                height as i32,
            );
        }

        let quad = self.quad_swapchain.as_mut().expect("存在");
        quad.swapchain
            .release_image()
            .map_err(|e| format!("release_image(2D): {e:?}"))?;
        quad.has_image = true;
        Ok(())
    }

    fn attach_webxr(&mut self, is_webgpu: bool) -> Result<AttachInfo, Error> {
        if matches!(self.mode, ShellMode::WebXr(_)) {
            return Err(Error::NoMatchingDevice);
        }
        self.mode = ShellMode::WebXr(WebXrHostState::new(is_webgpu));
        self.shared.webxr_active.store(true, Ordering::Release);
        self.emit_event(OpenXrShellEvent::ModeChanged { webxr_active: true });
        info!("[xr-shell] モード切替: 2D -> WebXR (webgpu={is_webgpu})");
        Ok(AttachInfo {
            viewports: self.viewports(),
            primary_blend_mode: self.primary_blend_mode,
            supports_mutable_fov: self.supports_mutable_fov,
            initial_inputs: vec![
                self.input_source_with_profiles(&self.right_hand),
                self.input_source_with_profiles(&self.left_hand),
            ],
            visibility: self.current_visibility(),
        })
    }

    /// `profiles` を現在のインタラクションプロファイルで埋めた入力ソース。
    fn input_source_with_profiles(&self, hand: &OpenXRInput) -> InputSource {
        let mut source = hand.input_source();
        source.profiles.clone_from(&self.input_profiles);
        source
    }

    fn detach_webxr(&mut self) {
        let ShellMode::WebXr(mut webxr) = std::mem::replace(&mut self.mode, ShellMode::Browser2D)
        else {
            return;
        };
        if webxr.frame_in_progress {
            for (_, layer) in webxr.layers.iter_mut() {
                if layer.waited {
                    let _ = layer.swapchain.release_image();
                    layer.waited = false;
                }
                layer.acquired = None;
            }
            if let Some(fs) = webxr.current_frame_state.take() {
                let _ = self.frame_stream.end(
                    fs.predicted_display_time,
                    self.primary_blend_mode,
                    &[],
                );
            }
            webxr.frame_in_progress = false;
        }
        for (_, layer) in webxr.layers.drain() {
            layer.destroy(&self.vk);
        }
        self.diag_2d_count = 0;
        self.shared.webxr_active.store(false, Ordering::Release);
        self.emit_event(OpenXrShellEvent::ModeChanged {
            webxr_active: false,
        });
        info!("[xr-shell] モード切替: WebXR -> 2D");
    }

    /// WebXR モードのコマンド・イベント処理ループ 1 ステップ。ホスト終了時のみ `false`。
    fn step_webxr(&mut self) -> bool {
        match self.cmd_rx.recv_timeout(Duration::from_millis(16)) {
            Ok(cmd) => self.handle_webxr_cmd(cmd),
            Err(RecvTimeoutError::Timeout) => self.handle_webxr_idle_tick(),
            Err(RecvTimeoutError::Disconnected) => false,
        }
    }

    fn handle_webxr_cmd(&mut self, cmd: HostCmd) -> bool {
        match cmd {
            HostCmd::AttachWebXr { reply, .. } => {
                let _ = reply.send(Err(Error::NoMatchingDevice));
                true
            },
            HostCmd::SetWebXrQuitter { quitter } => {
                if let ShellMode::WebXr(ref mut webxr) = self.mode {
                    if webxr.exit_requested {
                        quitter.quit();
                    }
                    webxr.quitter = Some(quitter);
                }
                true
            },
            HostCmd::CreateWebXrLayer {
                layer_id,
                width,
                height,
                dmabuf,
                reply,
            } => {
                let res = self.create_webxr_layer(layer_id, width, height, dmabuf);
                let _ = reply.send(res);
                true
            },
            HostCmd::CreateWebGpuLayer { init, reply } => {
                let res = self.create_webgpu_layer(init);
                let _ = reply.send(res);
                true
            },
            HostCmd::DestroyWebXrLayer { layer_id, reply } => {
                if let ShellMode::WebXr(ref mut webxr) = self.mode {
                    if let Some(layer) = webxr.layers.remove(&layer_id) {
                        layer.destroy(&self.vk);
                    }
                }
                let _ = reply.send(());
                true
            },
            HostCmd::BeginWebXrFrame {
                layer_ids,
                clip_planes,
                reply,
            } => {
                let res = self.begin_webxr_frame(&layer_ids, clip_planes);
                let lost = matches!(res, Err(FrameError::SessionLost));
                let _ = reply.send(res);
                if lost {
                    self.detach_webxr();
                    self.shared.alive.store(false, Ordering::Release);
                    self.emit_event(OpenXrShellEvent::SessionExited);
                    return false;
                }
                true
            },
            HostCmd::EndWebXrFrame { layer_ids, reply } => {
                let res = self.end_webxr_frame(&layer_ids);
                let _ = reply.send(res);
                true
            },
            HostCmd::DetachWebXr { reply } => {
                self.detach_webxr();
                let _ = reply.send(());
                true
            },
            HostCmd::RequestExitWebXr => {
                if let ShellMode::WebXr(ref mut webxr) = self.mode {
                    webxr.exit_requested = true;
                    if let Some(ref quitter) = webxr.quitter {
                        quitter.quit();
                    }
                }
                true
            },
            HostCmd::RecenterPanel => {
                self.recenter_requested = true;
                true
            },
            HostCmd::Shutdown { reply } => {
                self.detach_webxr();
                let _ = reply.send(());
                false
            },
        }
    }

    fn handle_webxr_idle_tick(&mut self) -> bool {
        let should_keepalive = match self.mode {
            ShellMode::WebXr(ref webxr) => {
                !webxr.frame_in_progress && webxr.last_frame_end.elapsed() >= WEBXR_KEEPALIVE_INTERVAL
            },
            ShellMode::Browser2D => return true,
        };
        if !should_keepalive {
            return true;
        }
        if !self.poll_openxr_events() {
            self.detach_webxr();
            self.shared.alive.store(false, Ordering::Release);
            self.emit_event(OpenXrShellEvent::SessionExited);
            return false;
        }
        if self.stopped {
            return true;
        }

        // アイドル待機中でも左 Y 長押しによる強制離脱を検知する。
        let active_action_set = ActiveActionSet::new(&self._action_set);
        let _ = self.session.sync_actions(&[active_action_set]);
        let y_pressed = self.left_hand.secondary_button_pressed(&self.session);
        if let ShellMode::WebXr(ref mut webxr) = self.mode {
            if update_exit_hold(&mut webxr.exit_hold_start, y_pressed) {
                info!("[xr-shell] 左 Y 長押しにより WebXR 終了を要求した");
                webxr.exit_requested = true;
                if let Some(ref quitter) = webxr.quitter {
                    quitter.quit();
                }
            }
        }

        if let Ok(fs) = self.frame_waiter.wait() {
            if self.frame_stream.begin().is_ok() {
                let _ =
                    self.frame_stream
                        .end(fs.predicted_display_time, self.primary_blend_mode, &[]);
            }
        }
        if let ShellMode::WebXr(ref mut webxr) = self.mode {
            webxr.last_frame_end = Instant::now();
        }
        true
    }

    fn create_webxr_swapchain(
        &self,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> Result<(Swapchain<Vulkan>, Vec<u64>), Error> {
        let mut usage_flags = SwapchainUsageFlags::COLOR_ATTACHMENT
            | SwapchainUsageFlags::TRANSFER_DST
            | SwapchainUsageFlags::SAMPLED;
        if graphics_egl::copy_diag_enabled() {
            usage_flags |= SwapchainUsageFlags::TRANSFER_SRC;
        }
        let swapchain = self
            .session
            .create_swapchain(&SwapchainCreateInfo {
                create_flags: SwapchainCreateFlags::EMPTY,
                usage_flags,
                width,
                height,
                format: format.as_raw() as u32,
                sample_count: 1,
                face_count: 1,
                array_size: 1,
                mip_count: 1,
            })
            .map_err(|e| Error::BackendSpecific(format!("create_swapchain(WebXR): {e:?}")))?;
        let images = swapchain
            .enumerate_images()
            .map_err(|e| Error::BackendSpecific(format!("enumerate_images(WebXR): {e:?}")))?;
        Ok((swapchain, images))
    }

    fn create_webxr_layer(
        &mut self,
        layer_id: LayerId,
        width: i32,
        height: i32,
        dmabuf: DmaBufExport,
    ) -> Result<(), Error> {
        let formats = self
            .session
            .enumerate_swapchain_formats()
            .map_err(|e| Error::BackendSpecific(format!("enumerate_swapchain_formats: {e:?}")))?;
        let format = VulkanContext::pick_swapchain_format(&formats)?;
        let (swapchain, images) =
            self.create_webxr_swapchain(width as u32, height as u32, format)?;

        let imported = self
            .vk
            .import_dmabuf_image(dmabuf, width, height, format)?;

        let ShellMode::WebXr(ref mut webxr) = self.mode else {
            imported.destroy(&self.vk);
            return Err(Error::NoMatchingDevice);
        };
        info!(
            "[xr-shell] WebXR (WebGL DMA-BUF) レイヤーを作成 ({width}x{height}, format={}, スワップチェーン画像 {} 枚)",
            format.as_raw(),
            images.len()
        );
        webxr.layers.insert(
            layer_id,
            HostWebXrLayer {
                swapchain,
                images,
                format,
                source: HostLayerSource::WebGlDmaBuf(imported),
                width,
                height,
                acquired: None,
                waited: false,
            },
        );
        Ok(())
    }

    fn create_webgpu_layer(&mut self, init: WebGpuLayerInit) -> Result<WebGpuLayerExport, Error> {
        if !matches!(self.mode, ShellMode::WebXr(_)) {
            return Err(Error::NoMatchingDevice);
        }
        let formats = self
            .session
            .enumerate_swapchain_formats()
            .map_err(|e| Error::BackendSpecific(format!("enumerate_swapchain_formats: {e:?}")))?;
        let format = VulkanContext::pick_webgpu_swapchain_format(&formats, init.color_format)?;
        let swapchain_w = (self.left_view.extent.width + self.right_view.extent.width).max(1) as u32;
        let swapchain_h = self
            .left_view
            .extent
            .height
            .max(self.right_view.extent.height)
            .max(1) as u32;
        let (swapchain, images) = self.create_webxr_swapchain(swapchain_w, swapchain_h, format)?;

        let (exported, fd) = self.vk.create_exportable_opaque_image(
            init.width,
            init.height,
            init.array_layers,
            init.color_format,
            init.usage,
        )?;
        let allocation_size = exported.allocation_size;
        let memory_type_bits = exported.memory_type_bits;

        let ShellMode::WebXr(ref mut webxr) = self.mode else {
            use std::os::unix::io::{FromRawFd, OwnedFd};
            // SAFETY: 未所有の FD をここで閉じる。
            let _ = unsafe { OwnedFd::from_raw_fd(fd) };
            exported.destroy(&self.vk);
            return Err(Error::NoMatchingDevice);
        };

        let layer_id = LayerId::default();
        info!(
            "[xr-shell] WebXR (WebGPU OpaqueFD) レイヤーを作成 ({}x{}x{}, swapchain={}x{}, format={}, スワップチェーン画像 {} 枚)",
            init.width,
            init.height,
            init.array_layers,
            swapchain_w,
            swapchain_h,
            format.as_raw(),
            images.len()
        );
        webxr.layers.insert(
            layer_id,
            HostWebXrLayer {
                swapchain,
                images,
                format,
                source: HostLayerSource::WebGpuOpaqueFd(exported),
                width: swapchain_w as i32,
                height: swapchain_h as i32,
                acquired: None,
                waited: false,
            },
        );

        Ok(WebGpuLayerExport {
            layer_id,
            color_opaque_fd: fd,
            allocation_size,
            memory_type_bits,
            width: init.width,
            height: init.height,
            array_layers: init.array_layers,
        })
    }

    fn begin_webxr_frame(
        &mut self,
        layer_ids: &[LayerId],
        clip_planes: ClipPlanes,
    ) -> Result<WebXrFrameData, FrameError> {
        if !self.poll_openxr_events() {
            return Err(FrameError::SessionLost);
        }
        while self.stopped {
            match self.cmd_rx.try_recv() {
                Ok(HostCmd::RequestExitWebXr) => return Err(FrameError::ExitRequested),
                Ok(HostCmd::DetachWebXr { reply }) => {
                    let _ = reply.send(());
                    return Err(FrameError::ExitRequested);
                },
                Ok(HostCmd::Shutdown { reply }) => {
                    let _ = reply.send(());
                    return Err(FrameError::SessionLost);
                },
                _ => {},
            }
            thread::sleep(Duration::from_millis(50));
            if !self.poll_openxr_events() {
                return Err(FrameError::SessionLost);
            }
        }

        let frame_state = self
            .frame_waiter
            .wait()
            .map_err(|_| FrameError::SessionLost)?;
        self.frame_stream
            .begin()
            .map_err(|_| FrameError::SessionLost)?;

        let (_, mut views) = self
            .session
            .locate_views(
                ViewConfigurationType::PRIMARY_STEREO,
                frame_state.predicted_display_time,
                &self.local_space,
            )
            .map_err(|_| {
                let _ = self.frame_stream.end(
                    frame_state.predicted_display_time,
                    self.primary_blend_mode,
                    &[],
                );
                FrameError::SessionLost
            })?;
        if !self.supports_mutable_fov {
            views.iter_mut().for_each(|v| {
                std::mem::swap(&mut v.fov.angle_up, &mut v.fov.angle_down);
            });
        }
        let is_webgpu = matches!(self.mode, ShellMode::WebXr(ref webxr) if webxr.is_webgpu);
        self.left_view
            .set_view_with_depth_range(views[0], clip_planes, is_webgpu);
        self.right_view
            .set_view_with_depth_range(views[1], clip_planes, is_webgpu);

        let viewer_loc = self
            .viewer_space
            .locate(&self.local_space, frame_state.predicted_display_time)
            .map_err(|_| {
                let _ = self.frame_stream.end(
                    frame_state.predicted_display_time,
                    self.primary_blend_mode,
                    &[],
                );
                FrameError::SessionLost
            })?;
        let viewer_transform = transform(&viewer_loc.pose);

        let active_action_set = ActiveActionSet::new(&self._action_set);
        let _ = self.session.sync_actions(&[active_action_set]);

        let y_pressed = self.left_hand.secondary_button_pressed(&self.session);
        let right = self
            .right_hand
            .frame(&self.session, &frame_state, &self.local_space, &viewer_transform);
        let left = self
            .left_hand
            .frame(&self.session, &frame_state, &self.local_space, &viewer_transform);

        let ShellMode::WebXr(ref mut webxr) = self.mode else {
            let _ = self.frame_stream.end(
                frame_state.predicted_display_time,
                self.primary_blend_mode,
                &[],
            );
            return Err(FrameError::ExitRequested);
        };

        if update_exit_hold(&mut webxr.exit_hold_start, y_pressed) {
            info!("[xr-shell] 左 Y 長押しにより WebXR セッションを終了する");
            webxr.exit_requested = true;
        }
        if webxr.exit_requested {
            let _ = self.frame_stream.end(
                frame_state.predicted_display_time,
                self.primary_blend_mode,
                &[],
            );
            self.detach_webxr();
            return Err(FrameError::ExitRequested);
        }

        for &layer_id in layer_ids {
            if let Some(layer) = webxr.layers.get_mut(&layer_id) {
                if let Ok(idx) = layer.swapchain.acquire_image() {
                    if layer
                        .swapchain
                        .wait_image(openxr::Duration::from_nanos(WAIT_TIMEOUT_NANOS))
                        .is_ok()
                    {
                        layer.acquired = Some(idx);
                        layer.waited = true;
                    } else {
                        let _ = layer.swapchain.release_image();
                    }
                }
            }
        }

        webxr.frame_in_progress = true;
        webxr.current_frame_state = Some(frame_state);

        let mut select_events = Vec::new();
        if let Some(ev) = right.select {
            select_events.push((InputId(0), SelectKind::Select, ev));
        }
        if let Some(ev) = right.squeeze {
            select_events.push((InputId(0), SelectKind::Squeeze, ev));
        }
        if let Some(ev) = left.select {
            select_events.push((InputId(1), SelectKind::Select, ev));
        }
        if let Some(ev) = left.squeeze {
            select_events.push((InputId(1), SelectKind::Squeeze, ev));
        }

        let input_changed = (right.frame.input_changed, left.frame.input_changed);
        let pending_events = std::mem::take(&mut webxr.pending_events);
        let [left_aim, left_grip] = self.left_hand.pose_spaces();
        let [right_aim, right_grip] = self.right_hand.pose_spaces();
        let input_spaces = [&self.viewer_space, left_aim, left_grip, right_aim, right_grip];
        let trackers = self
            .xdev_trackers
            .as_mut()
            .map(|t| t.locate(&self.local_space, frame_state.predicted_display_time, &input_spaces))
            .unwrap_or_default();

        Ok(WebXrFrameData {
            viewer_transform,
            views: Views::Stereo(self.left_view.view(), self.right_view.view()),
            inputs: vec![right.frame, left.frame],
            predicted_display_time: frame_state.predicted_display_time.as_nanos() as f64,
            floor_height: self.stage_space.as_ref().and_then(|stage| {
                locate_floor_height(stage, &self.local_space, frame_state.predicted_display_time)
            }),
            select_events,
            input_changed,
            pending_events,
            trackers,
        })
    }

    fn end_webxr_frame(&mut self, layer_ids: &[LayerId]) -> Result<(), Error> {
        let diag_enabled = graphics_egl::copy_diag_enabled();
        let ShellMode::WebXr(ref mut webxr) = self.mode else {
            return Ok(());
        };
        if !webxr.frame_in_progress {
            return Ok(());
        }
        let Some(frame_state) = webxr.current_frame_state.take() else {
            webxr.frame_in_progress = false;
            return Ok(());
        };

        let left_extent = (
            self.left_view.extent.width.max(1) as u32,
            self.left_view.extent.height.max(1) as u32,
        );
        let right_extent = (
            self.right_view.extent.width.max(1) as u32,
            self.right_view.extent.height.max(1) as u32,
        );

        for &layer_id in layer_ids {
            let Some(layer) = webxr.layers.get_mut(&layer_id) else {
                continue;
            };
            let Some(idx) = layer.acquired.take() else {
                continue;
            };
            if let Some(&swapchain_image) = layer.images.get(idx as usize) {
                let copy_res = match &layer.source {
                    HostLayerSource::WebGlDmaBuf(dmabuf) => self.vk.blit_webgl_dmabuf_to_swapchain(
                        dmabuf,
                        swapchain_image,
                        layer.width,
                        layer.height,
                    ),
                    HostLayerSource::WebGpuOpaqueFd(exported) => {
                        self.vk.copy_webgpu_layer_to_swapchain(
                            exported,
                            swapchain_image,
                            layer.format,
                            left_extent,
                            right_extent,
                        )
                    },
                };
                if let Err(e) = copy_res {
                    error!("[xr-shell] WebXR スワップチェーン転送失敗: {e}");
                } else if diag_enabled && webxr.diag_count < DIAG_LIMIT {
                    webxr.diag_count += 1;
                    log_webxr_swapchain_pixels(
                        &mut self.vk,
                        swapchain_image,
                        layer.format,
                        layer.width,
                        layer.height,
                    );
                }
            }
            if layer.waited {
                let _ = layer.swapchain.release_image();
                layer.waited = false;
            }
        }

        let viewports = Rect::new(
            Point2D::zero(),
            Size2D::new(self.left_view.extent.width, self.left_view.extent.height),
        );
        let right_vp = Rect::new(
            Point2D::new(self.left_view.extent.width, 0),
            Size2D::new(self.right_view.extent.width, self.right_view.extent.height),
        );
        let mut l_fov = self.left_view.view.fov;
        let mut r_fov = self.right_view.view.fov;
        if cfg!(target_os = "windows") {
            std::mem::swap(&mut l_fov.angle_up, &mut r_fov.angle_down);
            std::mem::swap(&mut r_fov.angle_up, &mut l_fov.angle_down);
        }

        let primary_views: Vec<[CompositionLayerProjectionView<'_, Vulkan>; 2]> = layer_ids
            .iter()
            .filter_map(|id| {
                let layer = webxr.layers.get(id)?;
                Some([
                    CompositionLayerProjectionView::new()
                        .pose(self.left_view.view.pose)
                        .fov(l_fov)
                        .sub_image(
                            SwapchainSubImage::new()
                                .swapchain(&layer.swapchain)
                                .image_array_index(0)
                                .image_rect(image_rect(viewports)),
                        ),
                    CompositionLayerProjectionView::new()
                        .pose(self.right_view.view.pose)
                        .fov(r_fov)
                        .sub_image(
                            SwapchainSubImage::new()
                                .swapchain(&layer.swapchain)
                                .image_array_index(0)
                                .image_rect(image_rect(right_vp)),
                        ),
                ])
            })
            .collect();

        let primary_layers: Vec<CompositionLayerProjection<'_, Vulkan>> = primary_views
            .iter()
            .map(|views| {
                CompositionLayerProjection::new()
                    .space(&self.local_space)
                    .layer_flags(CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
                    .views(&views[..])
            })
            .collect();

        let base_layers: Vec<&CompositionLayerBase<'_, Vulkan>> =
            primary_layers.iter().map(|l| l.deref()).collect();

        let res = self
            .frame_stream
            .end(
                frame_state.predicted_display_time,
                self.primary_blend_mode,
                &base_layers[..],
            )
            .map_err(|e| Error::BackendSpecific(format!("FrameStream::end {e:?}")));

        webxr.frame_in_progress = false;
        webxr.last_frame_end = Instant::now();
        res
    }

    fn poll_openxr_events(&mut self) -> bool {
        use openxr::Event::*;
        loop {
            let mut buffer = openxr::EventDataBuffer::new();
            let event = match self.instance.poll_event(&mut buffer) {
                Ok(ev) => ev,
                Err(e) => {
                    error!("[xr-shell] OpenXR イベント取得失敗: {e:?}");
                    return false;
                },
            };
            match event {
                Some(SessionStateChanged(sc)) => {
                    self.session_state = sc.state();
                    match sc.state() {
                        SessionState::EXITING | SessionState::LOSS_PENDING => return false,
                        SessionState::STOPPING => {
                            if let ShellMode::WebXr(ref mut webxr) = self.mode {
                                webxr
                                    .pending_events
                                    .push(HostWebXrEvent::VisibilityChange(Visibility::Hidden));
                            }
                            if let Err(e) = self.session.end() {
                                error!("[xr-shell] STOPPING 時の session.end 失敗: {e:?}");
                            }
                            self.stopped = true;
                        },
                        SessionState::READY if self.stopped => {
                            if let Err(e) = self.session.begin(ViewConfigurationType::PRIMARY_STEREO)
                            {
                                error!("[xr-shell] READY 復帰時の session.begin 失敗: {e:?}");
                            }
                            self.stopped = false;
                            if let ShellMode::WebXr(ref mut webxr) = self.mode {
                                webxr
                                    .pending_events
                                    .push(HostWebXrEvent::VisibilityChange(Visibility::Visible));
                            }
                        },
                        SessionState::FOCUSED => {
                            if let ShellMode::WebXr(ref mut webxr) = self.mode {
                                webxr
                                    .pending_events
                                    .push(HostWebXrEvent::VisibilityChange(Visibility::Visible));
                            }
                        },
                        SessionState::VISIBLE => {
                            if let ShellMode::WebXr(ref mut webxr) = self.mode {
                                webxr.pending_events.push(HostWebXrEvent::VisibilityChange(
                                    Visibility::VisibleBlurred,
                                ));
                            }
                        },
                        _ => {},
                    }
                },
                Some(InstanceLossPending(_)) => return false,
                Some(InteractionProfileChanged(_)) => {
                    if let Ok(path) = self.instance.string_to_path("/user/hand/right") {
                        if let Ok(profile_path) = self.session.current_interaction_profile(path) {
                            if let Ok(profile) = self.instance.path_to_string(profile_path) {
                                self.input_profiles = get_profiles_from_path(profile.clone())
                                    .iter()
                                    .map(|s| s.to_string())
                                    .collect();
                                info!(
                                    "[xr-shell] インタラクションプロファイル: {profile} -> {:?}",
                                    self.input_profiles
                                );
                                let new_left = self.input_source_with_profiles(&self.left_hand);
                                let new_right = self.input_source_with_profiles(&self.right_hand);
                                if let ShellMode::WebXr(ref mut webxr) = self.mode {
                                    webxr.pending_events.push(HostWebXrEvent::UpdateInput(
                                        new_left.id,
                                        new_left,
                                    ));
                                    webxr.pending_events.push(HostWebXrEvent::UpdateInput(
                                        new_right.id,
                                        new_right,
                                    ));
                                }
                            }
                        }
                    }
                },
                Some(ReferenceSpaceChangePending(e)) => {
                    let base_space = match e.reference_space_type() {
                        ReferenceSpaceType::VIEW => Some(BaseSpace::Viewer),
                        ReferenceSpaceType::LOCAL => Some(BaseSpace::Local),
                        ReferenceSpaceType::LOCAL_FLOOR => Some(BaseSpace::Floor),
                        ReferenceSpaceType::STAGE => Some(BaseSpace::BoundedFloor),
                        _ => None,
                    };
                    if let Some(base_space) = base_space {
                        let tr = transform(&e.pose_in_previous_space());
                        if let ShellMode::WebXr(ref mut webxr) = self.mode {
                            webxr
                                .pending_events
                                .push(HostWebXrEvent::ReferenceSpaceChanged(base_space, tr));
                        }
                    }
                },
                Some(_) => {},
                None => break,
            }
        }
        true
    }

    fn shutdown_session(&mut self) {
        self.detach_webxr();
        self.quad_swapchain = None;
        if self.session.request_exit().is_ok() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let mut buffer = openxr::EventDataBuffer::new();
                match self.instance.poll_event(&mut buffer) {
                    Ok(Some(openxr::Event::SessionStateChanged(sc))) => match sc.state() {
                        SessionState::EXITING | SessionState::LOSS_PENDING => break,
                        SessionState::STOPPING => {
                            let _ = self.session.end();
                        },
                        _ => {},
                    },
                    Ok(_) => {},
                    Err(_) => break,
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        self.shared.alive.store(false, Ordering::Release);
        info!("[xr-shell] 常駐 OpenXR セッションを終了した");
    }
}

/// 左 Y ボタン等の継続押下で終了閾値に達したか更新・判定する。
fn update_exit_hold(hold_start: &mut Option<Instant>, pressed: bool) -> bool {
    if pressed {
        let start = hold_start.get_or_insert_with(Instant::now);
        if start.elapsed() >= WEBXR_EXIT_HOLD_DURATION {
            *hold_start = None;
            return true;
        }
    } else {
        *hold_start = None;
    }
    false
}

/// ビューアの水平向きを保ったまま前方 `distance` メートルへパネル姿勢を配置する。
fn panel_pose_in_front_of_viewer(viewer_pose: &Posef, distance: f32) -> Posef {
    let viewer_rot = Rotation3D::<f32, euclid::UnknownUnit, euclid::UnknownUnit>::quaternion(
        viewer_pose.orientation.x,
        viewer_pose.orientation.y,
        viewer_pose.orientation.z,
        viewer_pose.orientation.w,
    );
    let forward = viewer_rot.transform_vector3d(Vector3D::<f32, euclid::UnknownUnit>::new(
        0.0, 0.0, -1.0,
    ));
    let horiz = Vector3D::<f32, euclid::UnknownUnit>::new(forward.x, 0.0, forward.z);
    let dir = if horiz.length() > 1e-4 {
        horiz.normalize()
    } else {
        Vector3D::<f32, euclid::UnknownUnit>::new(0.0, 0.0, -1.0)
    };
    let yaw = f32::atan2(-dir.x, -dir.z);
    let panel_rot = Rotation3D::<f32, euclid::UnknownUnit, euclid::UnknownUnit>::around_y(
        Angle::radians(yaw),
    );
    Posef {
        orientation: Quaternionf {
            x: panel_rot.i,
            y: panel_rot.j,
            z: panel_rot.k,
            w: panel_rot.r,
        },
        position: Vector3f {
            x: viewer_pose.position.x + dir.x * distance,
            y: viewer_pose.position.y,
            z: viewer_pose.position.z + dir.z * distance,
        },
    }
}

/// レイと Quad パネルの交点から正規化座標 `(u, v) ∈ [0, 1]^2` を求める。
///
/// `u=0` が左端、`u=1` が右端、`v=0` が上端、`v=1` が下端。背面からのヒットや枠外は `None`。
fn intersect_ray_with_quad(
    ray_origin: Vector3D<f32, euclid::UnknownUnit>,
    ray_dir: Vector3D<f32, euclid::UnknownUnit>,
    quad_pose: &Posef,
    quad_size: Extent2Df,
) -> Option<(f32, f32)> {
    if quad_size.width <= 0.0 || quad_size.height <= 0.0 {
        return None;
    }
    let quad_pos = Vector3D::new(
        quad_pose.position.x,
        quad_pose.position.y,
        quad_pose.position.z,
    );
    let quad_rot = Rotation3D::<f32, euclid::UnknownUnit, euclid::UnknownUnit>::quaternion(
        quad_pose.orientation.x,
        quad_pose.orientation.y,
        quad_pose.orientation.z,
        quad_pose.orientation.w,
    );
    let inv_rot = quad_rot.inverse();
    let local_origin = inv_rot.transform_vector3d(ray_origin - quad_pos);
    let local_dir = inv_rot.transform_vector3d(ray_dir);

    // パネル表面の法線は +Z 向きなので、正面から当たるレイは local_dir.z < 0。
    if local_dir.z >= -1e-5 {
        return None;
    }
    let t = -local_origin.z / local_dir.z;
    if t <= 0.0 {
        return None;
    }
    let lx = local_origin.x + t * local_dir.x;
    let ly = local_origin.y + t * local_dir.y;
    let u = lx / quad_size.width + 0.5;
    let v = 0.5 - ly / quad_size.height;
    if (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) {
        Some((u, v))
    } else {
        None
    }
}

/// top-down RGBA8 画像を必要ならカーソルを重ねて返す（OpenXR Vulkan は top-down）。
fn prepare_quad_pixels(
    rgba: &[u8],
    width: u32,
    height: u32,
    cursor: Option<QuadCursor>,
) -> Vec<u8> {
    let w = width as usize;
    let mut out = rgba.to_vec();

    if let Some(cursor) = cursor {
        let cx = ((cursor.u.clamp(0.0, 1.0) * width as f32) as i32).clamp(0, width as i32 - 1);
        let cy = ((cursor.v.clamp(0.0, 1.0) * height as f32) as i32).clamp(0, height as i32 - 1);
        let outer_r2 = CURSOR_RADIUS_PX * CURSOR_RADIUS_PX;
        let inner_r2 = (CURSOR_RADIUS_PX - 2) * (CURSOR_RADIUS_PX - 2);
        let fill_color = if cursor.pressed {
            [120u8, 255, 120, 255]
        } else {
            [255u8, 255, 255, 255]
        };
        let border_color = [220u8, 40, 40, 255];

        let min_y = (cy - CURSOR_RADIUS_PX).max(0);
        let max_y = (cy + CURSOR_RADIUS_PX).min(height as i32 - 1);
        let min_x = (cx - CURSOR_RADIUS_PX).max(0);
        let max_x = (cx + CURSOR_RADIUS_PX).min(width as i32 - 1);
        for py in min_y..=max_y {
            let dy = py - cy;
            for px in min_x..=max_x {
                let dx = px - cx;
                let d2 = dx * dx + dy * dy;
                if d2 <= outer_r2 {
                    let off = (py as usize * w + px as usize) * 4;
                    let color = if d2 <= inner_r2 {
                        fill_color
                    } else {
                        border_color
                    };
                    out[off..off + 4].copy_from_slice(&color);
                }
            }
        }
    }
    out
}

/// 2D Quad スワップチェーンテクスチャの上端・中央・下端画素をログに出す（`XR_COPY_DIAG` 用）。
fn log_2d_texture_pixels(
    vk: &mut VulkanContext,
    swapchain_image: u64,
    format: vk::Format,
    width: i32,
    height: i32,
) {
    let cx = (width / 2).clamp(0, width - 1);
    let points = [
        (cx, 4.clamp(0, height - 1)),
        (cx, (height / 2).clamp(0, height - 1)),
        (cx, (height - 4).clamp(0, height - 1)),
    ];
    match vk.readback_three_pixels(swapchain_image, format, points) {
        Ok([top, center, bottom]) => info!(
            "[xr-shell-diag] mode=2d {width}x{height} top={top:?} center={center:?} bottom={bottom:?}"
        ),
        Err(e) => warn!("[xr-shell-diag] mode=2d 読み戻し失敗: {e}"),
    }
}

/// WebXR スワップチェーン画像の左端・中央・右端画素をログに出す（`XR_COPY_DIAG` 用）。
fn log_webxr_swapchain_pixels(
    vk: &mut VulkanContext,
    swapchain_image: u64,
    format: vk::Format,
    width: i32,
    height: i32,
) {
    let y = (height / 2).clamp(0, height - 1);
    let points = [
        (2.clamp(0, width - 1), y),
        ((width / 2).clamp(0, width - 1), y),
        ((width - 3).clamp(0, width - 1), y),
    ];
    match vk.readback_three_pixels(swapchain_image, format, points) {
        Ok([left, center, right]) => info!(
            "[xr-shell-diag] mode=webxr {width}x{height} left={left:?} center={center:?} right={right:?}"
        ),
        Err(e) => warn!("[xr-shell-diag] mode=webxr 読み戻し失敗: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn ray_hits_quad_center_and_corners() {
        let pose = Posef {
            orientation: Quaternionf {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 1.0,
            },
            position: Vector3f {
                x: 0.0,
                y: 0.0,
                z: -2.0,
            },
        };
        let size = Extent2Df {
            width: 2.0,
            height: 1.0,
        };
        let (u, v) = intersect_ray_with_quad(
            Vector3D::zero(),
            Vector3D::new(0.0, 0.0, -1.0),
            &pose,
            size,
        )
        .expect("正面中心に当たるはず");
        assert!(approx_eq(u, 0.5) && approx_eq(v, 0.5));

        // 左上コーナー付近 (lx = -0.9, ly = +0.45, z = -2.0)
        let (u, v) = intersect_ray_with_quad(
            Vector3D::zero(),
            Vector3D::new(-0.9, 0.45, -2.0).normalize(),
            &pose,
            size,
        )
        .expect("左上付近に当たるはず");
        assert!(approx_eq(u, 0.05) && approx_eq(v, 0.05));

        // 枠外は None
        assert!(
            intersect_ray_with_quad(
                Vector3D::zero(),
                Vector3D::new(1.5, 0.0, -2.0).normalize(),
                &pose,
                size,
            )
            .is_none()
        );

        // 逆向きレイは None
        assert!(
            intersect_ray_with_quad(
                Vector3D::zero(),
                Vector3D::new(0.0, 0.0, 1.0),
                &pose,
                size,
            )
            .is_none()
        );
    }

    #[test]
    fn ray_hits_rotated_quad_placed_in_front_of_viewer() {
        // 右 (+X) を向いたビューアの前方 1.6m にパネルを配置する。
        let rot_right = Rotation3D::<f32, euclid::UnknownUnit, euclid::UnknownUnit>::around_y(
            Angle::radians(-std::f32::consts::FRAC_PI_2),
        );
        let viewer_pose = Posef {
            orientation: Quaternionf {
                x: rot_right.i,
                y: rot_right.j,
                z: rot_right.k,
                w: rot_right.r,
            },
            position: Vector3f {
                x: 1.0,
                y: 1.5,
                z: 2.0,
            },
        };
        let panel_pose = panel_pose_in_front_of_viewer(&viewer_pose, 1.6);
        let size = Extent2Df {
            width: 1.8,
            height: 1.0,
        };
        let (u, v) = intersect_ray_with_quad(
            Vector3D::new(1.0, 1.5, 2.0),
            Vector3D::new(1.0, 0.0, 0.0),
            &panel_pose,
            size,
        )
        .expect("回転後パネル中心に当たるはず");
        assert!(approx_eq(u, 0.5) && approx_eq(v, 0.5));
    }

    #[test]
    fn prepare_quad_pixels_top_down_and_draws_cursor_safely() {
        // top-down 4x4: 上2行が赤、下2行が青。
        let w = 4u32;
        let h = 4u32;
        let mut src = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for _x in 0..w {
                if y < 2 {
                    src.extend_from_slice(&[255, 0, 0, 255]);
                } else {
                    src.extend_from_slice(&[0, 0, 255, 255]);
                }
            }
        }
        let no_cursor = prepare_quad_pixels(&src, w, h, None);
        // Vulkan top-down では先頭行 (y=0) が赤、末尾行 (y=3) が青のまま維持される。
        assert_eq!(&no_cursor[0..4], &[255, 0, 0, 255]);
        let last_row_off = (3 * w as usize) * 4;
        assert_eq!(&no_cursor[last_row_off..last_row_off + 4], &[0, 0, 255, 255]);

        // カーソルを左上角 (0, 0) 付近に置いても範囲外アクセスせず描画される。
        let with_cursor = prepare_quad_pixels(
            &src,
            w,
            h,
            Some(QuadCursor {
                u: 0.0,
                v: 0.0,
                pressed: true,
            }),
        );
        assert_eq!(with_cursor.len(), src.len());
        // v=0 は top-down の y=0, u=0 は x=0。中心色 [120, 255, 120, 255] が書かれている。
        assert_eq!(&with_cursor[0..4], &[120, 255, 120, 255]);
    }
}
