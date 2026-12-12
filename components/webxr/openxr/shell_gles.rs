/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! 常駐 OpenXR シェル（Android / `XR_KHR_opengl_es_enable` 専用）。
//!
//! Linux の [`super::shell`] と同じ公開 API（[`OpenXrShellHandle`] /
//! [`OpenXrShellDiscovery`] / [`OpenXrShellEvent`]）を持つが、提示は Vulkan
//! DMA-BUF の代わりに GLES スワップチェーンへ直接行う。起動時に単一の
//! `XrSession<OpenGlEs>` を確立し、破棄せずに維持したまま、2D 平面ブラウザ
//! （`CompositionLayerQuad`、CPU フレームの `texSubImage2D` 転送）と WebXR
//! `immersive-vr`（`CompositionLayerProjection`、WebGL がスワップチェーン
//! 画像へ直接描く Import 経路）を動的に切り替えて提示する。
//!
//! ADR: Linux 版 `shell.rs` と公開型を共有せず、本モジュールに同名の型を
//! 置く。Linux 版のハンドルは Vulkan 固有の状態（`deviceUUID` 等）と一体で
//! あり、共通化すると両経路の変更が互いに波及する。ホスト処理も Vulkan と
//! GLES では転送手段が根本的に異なるため、実装は分ける。

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::ops::Deref;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use euclid::{Angle, Point2D, Rect, RigidTransform3D, Rotation3D, Size2D, Transform3D, Vector3D};
use glow::{self as gl, HasContext, PixelPackData, PixelUnpackData};
use log::{error, info, warn};
use openxr::{
    self, ActionSet, ActiveActionSet, CompositionLayerBase, CompositionLayerFlags,
    CompositionLayerProjection, CompositionLayerProjectionView, CompositionLayerQuad,
    EnvironmentBlendMode, Extent2Df, Extent2Di, FrameState, FrameStream, FrameWaiter, Instance,
    OpenGlEs, Posef, Quaternionf, ReferenceSpaceType, Session, SessionState, Space,
    SpaceLocationFlags, Swapchain, SwapchainCreateFlags, SwapchainCreateInfo, SwapchainSubImage,
    SwapchainUsageFlags, Vector3f, ViewConfigurationType,
};
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use webxr_api::util::ClipPlanes;
use webxr_api::{
    BaseSpace, ContextId, DeviceAPI, DiscoveryAPI, Error, Event, EventBuffer, Floor, Frame,
    GLContexts, InputId, InputSource, LayerGrandManager, LayerId, LayerInit, LayerManager,
    LayerManagerAPI, LeftEye, Native, Quitter, RightEye, SelectKind, Session as WebXrSession,
    SessionBuilder, SessionInit, SessionMode, SubImage, SubImages, ViewerPose, Viewports, Views,
    Visibility,
};

use super::graphics::{GraphicsProvider, GraphicsProviderMethods};
use super::graphics_egl;
use super::input::OpenXRInput;
use super::interaction_profiles::get_profiles_from_path;
use super::{
    AppInfo, CreatedInstance, HEIGHT, IDENTITY_POSE, VIEW_INIT, ViewInfo, create_instance,
    create_stage_space, floor_transform, floor_update_event, image_rect, locate_floor_height,
    transform,
};
use crate::SurfmanGL;
use crate::gl_utils::GlClearer;

/// 2D ブラウザパネルの初期距離（メートル）。正面に固定され、リセンターで追随する。
const PANEL_DISTANCE_M: f32 = 1.5;
/// 2D ブラウザパネルの横幅（メートル）。高さはフレームのアスペクトから決まる。
const PANEL_WIDTH_M: f32 = 1.6;
/// 2D Quad スワップチェーンへ転送する最大幅（ピクセル）。
///
/// vr バリアントのウィンドウは非常に大きいことがある（4128x2208 など）。
/// CPU からの `texSubImage2D` 転送帯域を抑えるため、Quad 転送前に間引く。
/// パネルのアスペクトは元のフレームと変えない。
const MAX_QUAD_WIDTH: u32 = 1280;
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
/// `hand_support` の公開状態を切り替えるまでの連続フレーム数。
///
/// VISIBLE 遷移や瞬断で `frame.hand` がちらつくときに
/// `inputsourceschange` が往復しないよう、同じ観測が続いたときだけ切り替える。
const HAND_SUPPORT_SWITCH_FRAMES: u8 = 5;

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
        reply: Sender<Result<AttachInfo, Error>>,
    },
    SetWebXrQuitter {
        quitter: Quitter,
    },
    CreateWebXrLayer {
        layer_id: LayerId,
        width: i32,
        height: i32,
        /// スワップチェーンは WebGL スレッド（クライアント側）で作る。
        ///
        /// Meta のランタイムはスワップチェーン画像を生成時の current 文脈に
        /// 作るため、ホストスレッドで作ると WebGL 文脈から参照できなくなる
        /// （実機で確認: WebGL 側の FBO が不完全になり描画が入らない）。
        /// M2 の通常セッションと同じく、生成は WebGL 文脈で呼び出し側で行い、
        /// 取得・解放・提出だけをホストスレッドで行う。
        swapchain: Arc<Mutex<Swapchain<OpenGlEs>>>,
        images: Vec<u32>,
        reply: Sender<Result<(), Error>>,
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
    /// スワップチェーン生成を WebGL スレッドで行うためのセッション共有参照。
    session: Arc<Session<OpenGlEs>>,
}

/// ホスト側の OpenXR イベントからデバイス側へ転送するイベント。
enum HostWebXrEvent {
    VisibilityChange(Visibility),
    UpdateInput(InputId, InputSource),
    ReferenceSpaceChanged(
        BaseSpace,
        RigidTransform3D<f32, webxr_api::ApiSpace, webxr_api::ApiSpace>,
    ),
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
    /// 取得済みスワップチェーン画像の GL テクスチャ名（層ごと）。
    /// WebGL スレッドはこの名前をそのまま描画先として使う（Import 経路）。
    acquired_textures: Vec<(LayerId, u32)>,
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
    /// 常駐 OpenXR ホストスレッドを起動し、`XrSession<OpenGlEs>` の開始まで同期で待つ。
    ///
    /// `enable_webgpu` は Linux 版と同じ呼び出し側に合わせた引数だが、Android の
    /// GLES シェルは WebGPU レイヤーを提供しないため値によらず常時無効として扱う。
    pub fn start(
        app_info: AppInfo,
        on_event: Box<dyn Fn() + Send + Sync>,
        _enable_webgpu: bool,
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
            join_handle: Mutex::new(None),
        });

        let shared_for_thread = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("xrift-openxr-shell-gles".to_string())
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

    /// Vulkan `deviceUUID`。GLES シェルには無いため Linux 版との API 互換として
    /// 常時 `None` を返す。
    pub fn vulkan_device_uuid(&self) -> Option<[u8; 16]> {
        None
    }

    /// 2D ブラウザの最新描画フレーム（top-down RGBA8）を提出する。
    pub fn submit_browser_frame(&self, width: u32, height: u32, rgba: Vec<u8>) {
        if width == 0 || height == 0 {
            return;
        }
        let expected_len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if rgba.len() != expected_len {
            warn!(
                "[xr-shell-gles] 2D フレームのバイト数が一致しない: {}x{} len={}",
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
    attach_info: AttachInfo,
    granted_features: Vec<String>,
    clip_planes: ClipPlanes,
    detached: bool,
    /// LOCAL の原点から床までの高さ（m）。`local-floor` は LOCAL をこの分だけ下げたもの。
    floor_height: f32,
    /// ホストが取得したスワップチェーン画像名を層管理へ渡す共有箱。
    acquired_textures: Arc<Mutex<HashMap<LayerId, u32>>>,
}

impl OpenXrShellDevice {
    fn new(
        shared: Arc<ShellShared>,
        granted_features: Vec<String>,
        grand_manager: LayerGrandManager<SurfmanGL>,
    ) -> Result<Self, Error> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        shared
            .cmd_tx
            .send(HostCmd::AttachWebXr { reply: tx })
            .map_err(|_| Error::CommunicationError)?;
        let attach_info = rx.recv().map_err(|_| Error::CommunicationError)??;

        let acquired_textures = Arc::new(Mutex::new(HashMap::new()));
        let cmd_tx = shared.cmd_tx.clone();
        let acquired_for_manager = Arc::clone(&acquired_textures);
        let viewports = attach_info.viewports.clone();
        let session_for_manager = Arc::clone(&attach_info.session);
        let should_reverse_winding = !attach_info.supports_mutable_fov;
        let layer_manager = grand_manager.create_layer_manager(move |_contexts| {
            Ok(OpenXrShellLayerManager::new(
                cmd_tx,
                viewports,
                should_reverse_winding,
                acquired_for_manager,
                session_for_manager,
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
            attach_info,
            granted_features,
            clip_planes: ClipPlanes::default(),
            detached: false,
            floor_height: HEIGHT,
            acquired_textures,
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

        // ホストが取得したスワップチェーン画像名を層管理へ渡す。
        // 層管理は `begin_frame` でこの名前を描画先として使う。
        if let Ok(mut acquired) = self.acquired_textures.lock() {
            acquired.clear();
            acquired.extend(frame_data.acquired_textures.iter().copied());
        }

        let sub_images = match self.layer_manager.begin_frame(layers) {
            Ok(sub_images) => sub_images,
            Err(e) => {
                error!("[xr-shell-gles] LayerManager::begin_frame 失敗: {e:?}");
                self.detach();
                return None;
            },
        };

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
            trackers: vec![],
        };

        for (id, kind, select_ev) in frame_data.select_events {
            self.events
                .callback(Event::Select(id, kind, select_ev, frame.clone()));
        }
        if frame_data.input_changed.1 && frame.inputs.len() > 1 {
            self.events
                .callback(Event::InputChanged(InputId(1), frame.inputs[1].clone()));
        }
        if frame_data.input_changed.0 && !frame.inputs.is_empty() {
            self.events
                .callback(Event::InputChanged(InputId(0), frame.inputs[0].clone()));
        }

        Some(frame)
    }

    fn end_animation_frame(&mut self, layers: &[(ContextId, LayerId)]) {
        if let Err(e) = self.layer_manager.end_frame(layers) {
            error!("[xr-shell-gles] LayerManager::end_frame 失敗: {e:?}");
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
///
/// スワップチェーン画像の GL テクスチャ名はホストがフレーム開始時に取得して
/// 渡す。ページはその名前へ直接描く（Android の Import 経路と同じ）。
struct OpenXrShellLayerManager {
    cmd_tx: Sender<HostCmd>,
    viewports: Viewports,
    layers: Vec<(ContextId, LayerId)>,
    layer_sizes: HashMap<LayerId, Size2D<i32, webxr_api::Viewport>>,
    depth_textures: HashMap<LayerId, Option<gl::NativeTexture>>,
    acquired_textures: Arc<Mutex<HashMap<LayerId, u32>>>,
    clearer: GlClearer,
    /// スワップチェーン生成用セッション（WebGL スレッドで生成するため共有する）。
    session: Arc<Session<OpenGlEs>>,
    /// 診断読み戻しの回数（WebGL 文脈から見えるかを見る）。
    diag_count: u32,
}

impl OpenXrShellLayerManager {
    fn new(
        cmd_tx: Sender<HostCmd>,
        viewports: Viewports,
        should_reverse_winding: bool,
        acquired_textures: Arc<Mutex<HashMap<LayerId, u32>>>,
        session: Arc<Session<OpenGlEs>>,
    ) -> Self {
        Self {
            cmd_tx,
            viewports,
            layers: Vec::new(),
            layer_sizes: HashMap::new(),
            depth_textures: HashMap::new(),
            acquired_textures,
            clearer: GlClearer::new(should_reverse_winding),
            session,
            diag_count: 0,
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
        let texture_size = init.texture_size(&self.viewports);
        // スワップチェーンは WebGL 文脈が current の間に作る（モジュール冒頭の ADR 参照）。
        // `bindings` の呼び出しが該当コンテキストを current にする。
        let _ = contexts
            .bindings(context_id)
            .ok_or(Error::NoMatchingDevice)?;
        let (swapchain, images, format) = create_gles_swapchain(
            &self.session,
            texture_size.width as u32,
            texture_size.height as u32,
        )
        .map_err(Error::BackendSpecific)?;
        info!(
            "[xr-shell-gles] WebXR スワップチェーンを作成 ({}x{}, format={format:#x}, 画像 {} 枚)",
            texture_size.width,
            texture_size.height,
            images.len()
        );
        let swapchain = Arc::new(Mutex::new(swapchain));
        let layer_id = LayerId::default();
        let (tx, rx) = crossbeam_channel::bounded(1);
        if self
            .cmd_tx
            .send(HostCmd::CreateWebXrLayer {
                layer_id,
                width: texture_size.width,
                height: texture_size.height,
                swapchain,
                images,
                reply: tx,
            })
            .is_err()
        {
            return Err(Error::CommunicationError);
        }
        match rx.recv() {
            Ok(Ok(())) => {},
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(Error::CommunicationError),
        }

        let has_depth_stencil = match init {
            LayerInit::WebGLLayer { stencil, depth, .. } => stencil | depth,
            LayerInit::ProjectionLayer { stencil, depth, .. } => stencil | depth,
        };
        let depth_texture = if has_depth_stencil {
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
        self.layer_sizes.insert(layer_id, texture_size);
        self.depth_textures.insert(layer_id, depth_texture);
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
        self.layer_sizes.remove(&layer_id);
        let depth_texture = self.depth_textures.remove(&layer_id).flatten();
        if let Ok(mut acquired) = self.acquired_textures.lock() {
            acquired.remove(&layer_id);
        }
        // 先にホスト側のスワップチェーンを同期破棄してから深度テクスチャを解放する。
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
        if let (Some(tex), Some(gl)) = (depth_texture, contexts.bindings(context_id)) {
            // SAFETY: `contexts.bindings` が該当コンテキストを current にする。
            unsafe { gl.delete_texture(tex) };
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
        let acquired = self.acquired_textures.lock().unwrap().clone();
        let viewports = &self.viewports;
        let clearer = &mut self.clearer;
        layers
            .iter()
            .map(|&(context_id, layer_id)| {
                let texture_size = self
                    .layer_sizes
                    .get(&layer_id)
                    .copied()
                    .ok_or(Error::NoMatchingDevice)?;
                let name = acquired.get(&layer_id).copied().ok_or_else(|| {
                    error!("[xr-shell-gles] 取得済みスワップチェーン画像が無い: {layer_id:?}");
                    Error::NoMatchingDevice
                })?;
                let color_texture = NonZeroU32::new(name).map(gl::NativeTexture);
                let depth_texture = self.depth_textures.get(&layer_id).copied().flatten();
                let sub_image = Some(SubImage {
                    color_texture: color_texture.map(|t| t.0),
                    depth_stencil_texture: depth_texture.map(|t| t.0),
                    texture_array_index: None,
                    viewport: Rect::new(Point2D::zero(), texture_size),
                });
                let view_sub_images = viewports
                    .viewports
                    .iter()
                    .map(|&viewport| SubImage {
                        color_texture: color_texture.map(|t| t.0),
                        depth_stencil_texture: depth_texture.map(|t| t.0),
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
                    depth_texture,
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
        // 別コンテキストのランタイムが読む前に WebGL の描画を確定させる。
        let mut seen: Vec<ContextId> = Vec::new();
        for &(context_id, _) in layers {
            if seen.contains(&context_id) {
                continue;
            }
            seen.push(context_id);
            if let Some(gl) = contexts.bindings(context_id) {
                // SAFETY: `contexts.bindings` が該当コンテキストを current にする。
                unsafe { gl.finish() };
            }
        }
        // 診断: WebGL 文脈から取得画像の中央を読めるか（ホスト側診断と対にする）。
        self.diag_count += 1;
        if matches!(self.diag_count, 1 | 10 | 60 | 300) {
            let acquired = self.acquired_textures.lock().unwrap().clone();
            for &(context_id, layer_id) in layers {
                let Some(gl) = contexts.bindings(context_id) else {
                    continue;
                };
                let Some(&name) = acquired.get(&layer_id) else {
                    continue;
                };
                let Some(size) = self.layer_sizes.get(&layer_id).copied() else {
                    continue;
                };
                let points = [(size.width / 4, size.height / 2)];
                match read_texture_points(gl, name, &points) {
                    Some(px) => {
                        if let Some(px) = px.first() {
                            info!(
                                "[xr-shell-gles-diag] client mode=webxr frame={} tex={} center={:?}",
                                self.diag_count, name, px
                            );
                        }
                    },
                    None => {
                        warn!(
                            "[xr-shell-gles-diag] client mode=webxr frame={} tex={} size={}x{} 読み戻し失敗 (FBO 不完全の疑い)",
                            self.diag_count, name, size.width, size.height
                        );
                    },
                }
            }
        }
        Ok(())
    }
}

/// ホストスレッド側の WebXR レイヤー資源。
struct HostWebXrLayer {
    /// 生成は WebGL スレッドで行い、取得・解放・提出は本スレッドでロックして行う。
    swapchain: Arc<Mutex<Swapchain<OpenGlEs>>>,
    images: Vec<u32>,
    width: i32,
    height: i32,
    acquired: Option<u32>,
    waited: bool,
}

/// 2D パネル用スワップチェーン資源。
struct QuadSwapchain {
    swapchain: Swapchain<OpenGlEs>,
    images: Vec<u32>,
    format: u32,
    width: u32,
    height: u32,
    has_image: bool,
}

/// WebXR 動作中のホスト側状態。
struct WebXrHostState {
    layers: HashMap<LayerId, HostWebXrLayer>,
    frame_in_progress: bool,
    current_frame_state: Option<FrameState>,
    last_frame_end: Instant,
    exit_hold_start: Option<Instant>,
    exit_requested: bool,
    quitter: Option<Quitter>,
    pending_events: Vec<HostWebXrEvent>,
}

impl WebXrHostState {
    fn new() -> Self {
        Self {
            layers: HashMap::new(),
            frame_in_progress: false,
            current_frame_state: None,
            last_frame_end: Instant::now(),
            exit_hold_start: None,
            exit_requested: false,
            quitter: None,
            pending_events: Vec::new(),
        }
    }
}

enum ShellMode {
    Browser2D,
    WebXr(WebXrHostState),
}

struct OpenXrShellHost {
    // 2D / WebXR スワップチェーンと OpenXR セッションは `session_ctx` より先に
    // Drop する必要がある（セッションが参照する GL 文脈を先に解放しないため）。
    quad_swapchain: Option<QuadSwapchain>,
    mode: ShellMode,
    left_hand: OpenXRInput,
    right_hand: OpenXRInput,
    /// 現在のインタラクションプロファイルに対応する WebXR の `profiles`。
    /// `InteractionProfileChanged` は常駐セッションの開始直後（2D モード中）に届くことが多いので、
    /// ここに覚えておき、後から始まる WebXR セッションの入力ソースにも付ける。
    input_profiles: Vec<String>,
    /// 現在ページへ `hand_support` を公開しているか（左右別）。初期値は `false`。
    ///
    /// ハンドトラッカが存在するだけでは公開せず、実際にハンドのフレームが
    /// 得られているときだけ `true` にする。コントローラ使用中は `false` のままとなり、
    /// ページ側が grip へフォールバックできる。
    left_hand_support: bool,
    right_hand_support: bool,
    /// 公開状態と異なる観測が連続したフレーム数（ヒステリシス用、左右別）。
    left_hand_support_streak: u8,
    right_hand_support_streak: u8,
    _action_set: ActionSet,
    viewer_space: Space,
    local_space: Space,
    /// `local-floor` の床を測るための STAGE。ランタイムが STAGE を持たないときは `None`。
    stage_space: Option<Space>,
    frame_stream: FrameStream<OpenGlEs>,
    frame_waiter: FrameWaiter,
    /// WebGL スレッドでのスワップチェーン生成と共有するため `Arc` で持つ。
    session: Arc<Session<OpenGlEs>>,
    instance: Instance,
    /// セッション用の GL 文脈。生成・使用・破棄はすべて本ホストスレッドで行う。
    session_ctx: graphics_egl::EglSession,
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
    /// 2D Quad のアップロード回数（診断の読み戻し間引きに使う）。
    quad_upload_count: u64,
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
            ..
        } = create_instance(true, false, false, &app_info)?;

        shared
            .supports_hands
            .store(supports_hands, Ordering::Release);

        // ADR: セッション用の文脈は本ホストスレッド専用に作る。`graphics_gles` の
        // 通常セッション生成（WebGL スレッドで `session_device()` から作る）と
        // 同じ `create_session_context` を使い、WebGL とは別の surfman デバイスで
        // 同じ EGLDisplay の文脈を得る。2D Quad 転送はこの文脈で行い、WebXR の
        // Import 経路がスワップチェーン画像を参照できることは M2 と同じ前提である。
        let connection = surfman::Connection::new()
            .map_err(|e| format!("surfman Connection の生成に失敗: {e:?}"))?;
        let adapter = connection
            .create_adapter()
            .map_err(|e| format!("surfman Adapter の生成に失敗: {e:?}"))?;
        let device = connection
            .create_device(&adapter)
            .map_err(|e| format!("surfman Device の生成に失敗: {e:?}"))?;
        let device = Rc::new(device);
        let egl = graphics_egl::egl().map_err(|e| format!("EGL 関数の読み込みに失敗: {e:?}"))?;
        let session_ctx = graphics_egl::create_session_context(egl, device)
            .map_err(|e| format!("セッション用 GL 文脈の生成に失敗: {e:?}"))?;

        match instance.graphics_requirements::<OpenGlEs>(system) {
            Ok(req) => info!(
                "[xr-shell-gles] OpenXR の GLES 要件: {}..{}",
                req.min_api_version_supported, req.max_api_version_supported
            ),
            Err(e) => warn!("[xr-shell-gles] OpenXR の GLES 要件を取れない: {e:?}"),
        }
        let display = session_ctx.display();
        let context = session_ctx.egl_context();
        let config = graphics_egl::query_config(egl, display, context)
            .map_err(|e| format!("EGLConfig の取得に失敗: {e:?}"))?;
        let info = openxr::opengles::SessionCreateInfo::Android {
            display,
            config,
            context,
        };
        // SAFETY: 表示・設定・文脈はこのスレッドで作ったセッション用のものであり、
        // `session_ctx` がホストの生存期間中ずっと保持する。
        let (session, frame_waiter, frame_stream) =
            unsafe { instance.create_session::<OpenGlEs>(system, &info) }
                .map_err(|e| format!("Instance::create_session (GLES) 失敗: {e:?}"))?;
        let session = Arc::new(session);
        // ホストスレッドではこの文脈だけを使うため、以降は current にし続ける。
        session_ctx
            .make_current()
            .map_err(|e| format!("セッション文脈を current にできない: {e:?}"))?;
        info!(
            "[xr-shell-gles] OpenXR のセッションを GLES で作った (display={display:p} config={config:p} context={context:p})"
        );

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
                    info!("[xr-shell-gles] セッション状態: {:?}", sc.state());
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
            warn!("[xr-shell-gles] OpenXR READY 待機がタイムアウトしたためそのまま begin を試みる");
        }

        session
            .begin(ViewConfigurationType::PRIMARY_STEREO)
            .map_err(|e| format!("Session::begin 失敗: {e:?}"))?;
        info!("[xr-shell-gles] OpenXR セッションを開始した");

        let local_space = session
            .create_reference_space(ReferenceSpaceType::LOCAL, IDENTITY_POSE)
            .map_err(|e| format!("create_reference_space(LOCAL) 失敗: {e:?}"))?;
        let viewer_space = session
            .create_reference_space(ReferenceSpaceType::VIEW, IDENTITY_POSE)
            .map_err(|e| format!("create_reference_space(VIEW) 失敗: {e:?}"))?;
        let stage_space = create_stage_space(&session);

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
            "[xr-shell-gles] 常駐 OpenXR (GLES) セッションを開始した (view={}x{}, right={}x{}, hands={})",
            left_extent.width,
            left_extent.height,
            right_extent.width,
            right_extent.height,
            supports_hands
        );

        Ok(Self {
            quad_swapchain: None,
            mode: ShellMode::Browser2D,
            left_hand,
            right_hand,
            input_profiles: Vec::new(),
            left_hand_support: false,
            right_hand_support: false,
            left_hand_support_streak: 0,
            right_hand_support_streak: 0,
            _action_set: action_set,
            viewer_space,
            local_space,
            stage_space,
            frame_stream,
            frame_waiter,
            session,
            instance,
            session_ctx,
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
            quad_upload_count: 0,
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
                HostCmd::AttachWebXr { reply } => {
                    let info = self.attach_webxr();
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
                error!("[xr-shell-gles] 2D FrameWaiter::wait 失敗: {e:?}");
                return false;
            },
        };
        if let Err(e) = self.frame_stream.begin() {
            error!("[xr-shell-gles] 2D FrameStream::begin 失敗: {e:?}");
            return false;
        }

        let active_action_set = ActiveActionSet::new(&self._action_set);
        let _ = self.session.sync_actions(&[active_action_set]);

        if let Ok(viewer_loc) = self
            .viewer_space
            .locate(&self.local_space, frame_state.predicted_display_time)
        {
            let valid = viewer_loc.location_flags.intersects(
                SpaceLocationFlags::POSITION_VALID | SpaceLocationFlags::ORIENTATION_VALID,
            );
            if valid && (!self.panel_initialized || self.recenter_requested) {
                self.panel_pose = panel_pose_in_front_of_viewer(&viewer_loc.pose, PANEL_DISTANCE_M);
                self.panel_initialized = true;
                self.recenter_requested = false;
                info!(
                    "[xr-shell-gles] 2D パネルを配置: pos=({}, {:.2}, {}) size={:.2}x{:.2}",
                    self.panel_pose.position.x,
                    self.panel_pose.position.y,
                    self.panel_pose.position.z,
                    self.panel_size.width,
                    self.panel_size.height
                );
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
                let res =
                    self.upload_quad_frame(frame.width, frame.height, &frame.rgba, new_cursor);
                self.last_browser_frame = Some(frame);
                if let Err(e) = res {
                    error!("[xr-shell-gles] 2D Quad アップロード失敗: {e}");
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
                    let base: &CompositionLayerBase<OpenGlEs> = &layer;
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
            error!("[xr-shell-gles] 2D FrameStream::end 失敗: {e:?}");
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
                let moved = self.last_cursor.map_or(true, |prev| {
                    (prev.u - u).abs() > 1e-4 || (prev.v - v).abs() > 1e-4
                });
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
        // 大きすぎるフレームは転送前に間引く（アスペクトは保つ）。
        let (top_down, out_w, out_h) = downscale_to_max_width(rgba, width, height, MAX_QUAD_WIDTH);
        let pixels = prepare_quad_pixels(&top_down, out_w, out_h, cursor);

        let needs_recreate = self
            .quad_swapchain
            .as_ref()
            .is_none_or(|q| q.width != out_w || q.height != out_h);
        if needs_recreate {
            self.quad_swapchain = None;
            let formats = self
                .session
                .enumerate_swapchain_formats()
                .map_err(|e| format!("enumerate_swapchain_formats: {e:?}"))?;
            let format = GraphicsProvider::pick_format(&formats);
            let swapchain = self
                .session
                .create_swapchain(&SwapchainCreateInfo {
                    create_flags: SwapchainCreateFlags::EMPTY,
                    usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT
                        | SwapchainUsageFlags::SAMPLED,
                    format,
                    sample_count: 1,
                    width: out_w,
                    height: out_h,
                    face_count: 1,
                    array_size: 1,
                    mip_count: 1,
                })
                .map_err(|e| format!("create_swapchain(2D): {e:?}"))?;
            let images = swapchain
                .enumerate_images()
                .map_err(|e| format!("enumerate_images(2D): {e:?}"))?;
            info!(
                "[xr-shell-gles] 2D Quad スワップチェーンを作成 (元のフレーム {width}x{height} → 転送 {out_w}x{out_h}, format={format:#x}, 画像 {} 枚)",
                images.len()
            );
            self.quad_swapchain = Some(QuadSwapchain {
                swapchain,
                images,
                format,
                width: out_w,
                height: out_h,
                has_image: false,
            });
            self.quad_upload_count = 0;
        }

        self.quad_upload_count += 1;
        // 初回（画面未描画のことがある）と、描画が安定した時点の両方を読む。
        let diag = matches!(self.quad_upload_count, 1 | 30 | 120);
        let gl = self.session_ctx.gl().clone();
        let upload_result = {
            let quad = self.quad_swapchain.as_mut().expect("直上で作成したはず");
            upload_pixels_to_swapchain(quad, &gl, &pixels, out_w, out_h, diag)
        };
        match upload_result {
            Ok(()) => {
                self.quad_swapchain
                    .as_mut()
                    .expect("直上で作成したはず")
                    .has_image = true;
                Ok(())
            },
            Err(e) => {
                // ADR: 失敗したスワップチェーンは破棄して作り直す。openxr クレートの
                // `waited` 状態は失敗した `release_image` では戻らず、そのままでは
                // 次回の `wait_image` が panic する。セッションの一時停止・再開直後に
                // ランタイムが取得状態を失うことが実機で確認されているため、
                // エラー時は状態を保持せず次回転送で再作成する。
                warn!("[xr-shell-gles] 2D Quad スワップチェーンを破棄して作り直す: {e}");
                self.quad_swapchain = None;
                Err(e)
            },
        }
    }

    fn attach_webxr(&mut self) -> Result<AttachInfo, Error> {
        if matches!(self.mode, ShellMode::WebXr(_)) {
            return Err(Error::NoMatchingDevice);
        }
        self.mode = ShellMode::WebXr(WebXrHostState::new());
        self.shared.webxr_active.store(true, Ordering::Release);
        self.emit_event(OpenXrShellEvent::ModeChanged { webxr_active: true });
        info!("[xr-shell-gles] モード切替: 2D -> WebXR");
        Ok(AttachInfo {
            viewports: self.viewports(),
            primary_blend_mode: self.primary_blend_mode,
            supports_mutable_fov: self.supports_mutable_fov,
            initial_inputs: vec![
                self.input_source_with_profiles(&self.right_hand, self.right_hand_support),
                self.input_source_with_profiles(&self.left_hand, self.left_hand_support),
            ],
            visibility: self.current_visibility(),
            session: Arc::clone(&self.session),
        })
    }

    /// `profiles` を現在のインタラクションプロファイルで埋めた入力ソース。
    fn input_source_with_profiles(
        &self,
        hand: &OpenXRInput,
        supports_hand: bool,
    ) -> InputSource {
        let mut source = hand.input_source_with_hand_support(supports_hand);
        source.profiles.clone_from(&self.input_profiles);
        source
    }

    fn detach_webxr(&mut self) {
        let ShellMode::WebXr(mut webxr) = std::mem::replace(&mut self.mode, ShellMode::Browser2D)
        else {
            return;
        };
        if webxr.frame_in_progress {
            for layer in webxr.layers.values_mut() {
                if layer.waited {
                    let _ = layer
                        .swapchain
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .release_image();
                    layer.waited = false;
                }
                layer.acquired = None;
            }
            if let Some(fs) = webxr.current_frame_state.take() {
                let _ =
                    self.frame_stream
                        .end(fs.predicted_display_time, self.primary_blend_mode, &[]);
            }
            webxr.frame_in_progress = false;
        }
        // スワップチェーンはここで Drop され、ホスト側資源が先に解放される。
        drop(webxr.layers);
        self.quad_upload_count = 0;
        self.shared.webxr_active.store(false, Ordering::Release);
        self.emit_event(OpenXrShellEvent::ModeChanged {
            webxr_active: false,
        });
        info!("[xr-shell-gles] モード切替: WebXR -> 2D");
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
            HostCmd::AttachWebXr { reply } => {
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
                swapchain,
                images,
                reply,
            } => {
                let res = self.create_webxr_layer(layer_id, width, height, swapchain, images);
                let _ = reply.send(res);
                true
            },
            HostCmd::DestroyWebXrLayer { layer_id, reply } => {
                if let ShellMode::WebXr(ref mut webxr) = self.mode {
                    // スワップチェーンの Drop がホスト側資源の解放になる。
                    webxr.layers.remove(&layer_id);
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
                !webxr.frame_in_progress
                    && webxr.last_frame_end.elapsed() >= WEBXR_KEEPALIVE_INTERVAL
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
                info!("[xr-shell-gles] 左 Y 長押しにより WebXR 終了を要求した");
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

    fn create_webxr_layer(
        &mut self,
        layer_id: LayerId,
        width: i32,
        height: i32,
        swapchain: Arc<Mutex<Swapchain<OpenGlEs>>>,
        images: Vec<u32>,
    ) -> Result<(), Error> {
        // スワップチェーン自体は WebGL スレッドで生成済みであり、ここでは登録だけを行う
        // （生成を本スレッドで行うと画像が本スレッドの文脈に作られてしまうため）。
        let ShellMode::WebXr(ref mut webxr) = self.mode else {
            return Err(Error::NoMatchingDevice);
        };
        info!(
            "[xr-shell-gles] WebXR レイヤーを登録 ({width}x{height}, スワップチェーン画像 {} 枚)",
            images.len()
        );
        webxr.layers.insert(
            layer_id,
            HostWebXrLayer {
                swapchain,
                images,
                width,
                height,
                acquired: None,
                waited: false,
            },
        );
        Ok(())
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
        self.left_view
            .set_view_with_depth_range(views[0], clip_planes, false);
        self.right_view
            .set_view_with_depth_range(views[1], clip_planes, false);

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
        let right = self.right_hand.frame(
            &self.session,
            &frame_state,
            &self.local_space,
            &viewer_transform,
        );
        let left = self.left_hand.frame(
            &self.session,
            &frame_state,
            &self.local_space,
            &viewer_transform,
        );

        // 実際にハンドのフレームが得られているときだけ `hand_support` を公開する。
        // コントローラ使用中は `frame.hand` が常に `None` なので公開状態は
        // `false` のままとなり、ページ側は grip へフォールバックできる。
        // 更新後の入力ソースは `self.mode` を借りる前に計算する（borrowck 対策）。
        let right_hand_changed = update_hand_support(
            &mut self.right_hand_support,
            &mut self.right_hand_support_streak,
            right.frame.hand.is_some(),
        );
        let left_hand_changed = update_hand_support(
            &mut self.left_hand_support,
            &mut self.left_hand_support_streak,
            left.frame.hand.is_some(),
        );
        let updated_right_source = right_hand_changed.then(|| {
            self.input_source_with_profiles(&self.right_hand, self.right_hand_support)
        });
        let updated_left_source = left_hand_changed.then(|| {
            self.input_source_with_profiles(&self.left_hand, self.left_hand_support)
        });
        if right_hand_changed || left_hand_changed {
            info!(
                "[xr-shell-gles] hand_support を更新: right={} left={}",
                self.right_hand_support, self.left_hand_support
            );
        }

        let ShellMode::WebXr(ref mut webxr) = self.mode else {
            let _ = self.frame_stream.end(
                frame_state.predicted_display_time,
                self.primary_blend_mode,
                &[],
            );
            return Err(FrameError::ExitRequested);
        };

        if update_exit_hold(&mut webxr.exit_hold_start, y_pressed) {
            info!("[xr-shell-gles] 左 Y 長押しにより WebXR セッションを終了する");
            webxr.exit_requested = true;
        }
        if webxr.exit_requested {
            let _ = self.frame_stream.end(
                frame_state.predicted_display_time,
                self.primary_blend_mode,
                &[],
            );
            // 所有している `webxr` 借用を解いてから detach する。
            drop(webxr);
            self.detach_webxr();
            return Err(FrameError::ExitRequested);
        }

        if let Some(source) = updated_right_source {
            webxr
                .pending_events
                .push(HostWebXrEvent::UpdateInput(InputId(0), source));
        }
        if let Some(source) = updated_left_source {
            webxr
                .pending_events
                .push(HostWebXrEvent::UpdateInput(InputId(1), source));
        }

        let mut acquired_textures = Vec::new();
        let mut drop_layers: Vec<LayerId> = Vec::new();
        for &layer_id in layer_ids {
            let Some(layer) = webxr.layers.get_mut(&layer_id) else {
                continue;
            };
            match acquire_layer_image(layer) {
                Some(name) => acquired_textures.push((layer_id, name)),
                None => {
                    // 取得に失敗した層は落とす。本スレッドでスワップチェーンを
                    // 作り直すと画像が本スレッドの文脈に作られてしまうため再作成はしない。
                    // 層が無いままではデバイス側が切り離して 2D モードへ戻る。
                    warn!(
                        "[xr-shell-gles] WebXR スワップチェーン画像を取得できないため層を落とす: {layer_id:?}"
                    );
                    drop_layers.push(layer_id);
                },
            }
        }
        for layer_id in drop_layers {
            webxr.layers.remove(&layer_id);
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
            acquired_textures,
        })
    }

    fn end_webxr_frame(&mut self, layer_ids: &[LayerId]) -> Result<(), Error> {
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

        // 解放に失敗した層はそのままでは次回の取得が panic するため落とし、
        // このフレームの提出からも外す。本スレッドではスワップチェーンを作り直さない
        // （画像が本スレッドの文脈に作られてしまうため）。
        let mut usable_layers: Vec<LayerId> = Vec::new();
        let mut drop_layers: Vec<LayerId> = Vec::new();
        for &layer_id in layer_ids {
            let Some(layer) = webxr.layers.get_mut(&layer_id) else {
                continue;
            };
            let mut released = true;
            if layer.waited {
                released = layer
                    .swapchain
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .release_image()
                    .is_ok();
                layer.waited = false;
            }
            layer.acquired = None;
            if released {
                usable_layers.push(layer_id);
            } else {
                warn!(
                    "[xr-shell-gles] WebXR スワップチェーン画像の解放に失敗したため層を落とす: {layer_id:?}"
                );
                drop_layers.push(layer_id);
            }
        }
        for layer_id in drop_layers {
            webxr.layers.remove(&layer_id);
        }

        let left_vp = Rect::new(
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

        // 提出層のスワップチェーンは `xrEndFrame` までロックして保持する。
        let mut swapchain_guards = Vec::new();
        for &layer_id in &usable_layers {
            if let Some(layer) = webxr.layers.get(&layer_id) {
                swapchain_guards.push(layer.swapchain.lock().unwrap_or_else(|e| e.into_inner()));
            }
        }
        let primary_views: Vec<[CompositionLayerProjectionView<'_, OpenGlEs>; 2]> = usable_layers
            .iter()
            .zip(swapchain_guards.iter())
            .map(|(_id, swapchain)| {
                [
                    CompositionLayerProjectionView::new()
                        .pose(self.left_view.view.pose)
                        .fov(l_fov)
                        .sub_image(
                            SwapchainSubImage::new()
                                .swapchain(&**swapchain)
                                .image_array_index(0)
                                .image_rect(image_rect(left_vp)),
                        ),
                    CompositionLayerProjectionView::new()
                        .pose(self.right_view.view.pose)
                        .fov(r_fov)
                        .sub_image(
                            SwapchainSubImage::new()
                                .swapchain(&**swapchain)
                                .image_array_index(0)
                                .image_rect(image_rect(right_vp)),
                        ),
                ]
            })
            .collect();

        let primary_layers: Vec<CompositionLayerProjection<'_, OpenGlEs>> = primary_views
            .iter()
            .map(|views| {
                CompositionLayerProjection::new()
                    .space(&self.local_space)
                    .layer_flags(CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
                    .views(&views[..])
            })
            .collect();

        let base_layers: Vec<&CompositionLayerBase<OpenGlEs>> =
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
                    error!("[xr-shell-gles] OpenXR イベント取得失敗: {e:?}");
                    return false;
                },
            };
            match event {
                Some(SessionStateChanged(sc)) => {
                    self.session_state = sc.state();
                    info!("[xr-shell-gles] セッション状態: {:?}", sc.state());
                    match sc.state() {
                        SessionState::EXITING | SessionState::LOSS_PENDING => return false,
                        SessionState::STOPPING => {
                            // 一時停止でランタイム側のスワップチェーン取得状態が
                            // 失われることがあるため、2D Quad は破棄して次回再作成する。
                            self.quad_swapchain = None;
                            if let ShellMode::WebXr(ref mut webxr) = self.mode {
                                webxr
                                    .pending_events
                                    .push(HostWebXrEvent::VisibilityChange(Visibility::Hidden));
                            }
                            if let Err(e) = self.session.end() {
                                error!("[xr-shell-gles] STOPPING 時の session.end 失敗: {e:?}");
                            }
                            self.stopped = true;
                        },
                        SessionState::READY if self.stopped => {
                            if let Err(e) =
                                self.session.begin(ViewConfigurationType::PRIMARY_STEREO)
                            {
                                error!("[xr-shell-gles] READY 復帰時の session.begin 失敗: {e:?}");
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
                                    "[xr-shell-gles] インタラクションプロファイル: {profile} -> {:?}",
                                    self.input_profiles
                                );
                                let new_left = self.input_source_with_profiles(
                                    &self.left_hand,
                                    self.left_hand_support,
                                );
                                let new_right = self.input_source_with_profiles(
                                    &self.right_hand,
                                    self.right_hand_support,
                                );
                                if let ShellMode::WebXr(ref mut webxr) = self.mode {
                                    webxr
                                        .pending_events
                                        .push(HostWebXrEvent::UpdateInput(new_left.id, new_left));
                                    webxr
                                        .pending_events
                                        .push(HostWebXrEvent::UpdateInput(new_right.id, new_right));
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
        info!("[xr-shell-gles] 常駐 OpenXR セッションを終了した");
    }
}

/// `hand_support` の公開状態を、観測が連続したときだけ切り替える。
///
/// 観測が現在の公開状態と一致した場合は連続回数を戻す。
/// 一致しない観測が [`HAND_SUPPORT_SWITCH_FRAMES`] フレーム続いた場合にだけ
/// 公開状態を切り替え、`true`（切り替えた）を返す。
fn update_hand_support(current: &mut bool, streak: &mut u8, observed: bool) -> bool {
    if observed == *current {
        *streak = 0;
        return false;
    }
    *streak = streak.saturating_add(1);
    if *streak < HAND_SUPPORT_SWITCH_FRAMES {
        return false;
    }
    *current = observed;
    *streak = 0;
    true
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
    let forward =
        viewer_rot.transform_vector3d(Vector3D::<f32, euclid::UnknownUnit>::new(0.0, 0.0, -1.0));
    let horiz = Vector3D::<f32, euclid::UnknownUnit>::new(forward.x, 0.0, forward.z);
    let dir = if horiz.length() > 1e-4 {
        horiz.normalize()
    } else {
        Vector3D::<f32, euclid::UnknownUnit>::new(0.0, 0.0, -1.0)
    };
    let yaw = f32::atan2(-dir.x, -dir.z);
    let panel_rot =
        Rotation3D::<f32, euclid::UnknownUnit, euclid::UnknownUnit>::around_y(Angle::radians(yaw));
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

/// 幅が上限を超えるフレームを上限幅へ間引く（最近傍、アスペクト保持）。
/// 上限以下なら複製せず元の寸法のまま返す。
fn downscale_to_max_width(
    rgba: &[u8],
    width: u32,
    height: u32,
    max_width: u32,
) -> (Vec<u8>, u32, u32) {
    if width <= max_width || width == 0 || height == 0 {
        return (rgba.to_vec(), width, height);
    }
    let scale = width as f32 / max_width as f32;
    let out_w = max_width;
    let out_h = ((height as f32 / scale).round() as u32).max(1);
    let src_stride = width as usize * 4;
    let mut out = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
    for y in 0..out_h {
        let src_y = (((y as f32 + 0.5) * scale) as u32).min(height - 1) as usize;
        let src_row = &rgba[src_y * src_stride..(src_y + 1) * src_stride];
        let dst_row =
            &mut out[(y as usize * out_w as usize) * 4..((y + 1) as usize * out_w as usize) * 4];
        for x in 0..out_w {
            let src_x = (((x as f32 + 0.5) * scale) as u32).min(width - 1) as usize;
            dst_row[(x as usize) * 4..(x as usize) * 4 + 4]
                .copy_from_slice(&src_row[src_x * 4..src_x * 4 + 4]);
        }
    }
    (out, out_w, out_h)
}

/// top-down RGBA8 画像にカーソルを重ね、GL 転送用に行を反転して返す。
///
/// GL テクスチャの原点は左下であり、先頭行がテクスチャ下端になる。
/// top-down の先頭行（ページ上端）をテクスチャ上端へ置くため行順を反転する。
fn prepare_quad_pixels(
    rgba: &[u8],
    width: u32,
    height: u32,
    cursor: Option<QuadCursor>,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut top_down = rgba.to_vec();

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
                    top_down[off..off + 4].copy_from_slice(&color);
                }
            }
        }
    }

    // 行を反転して GL の左下原点に合わせる。
    let stride = w * 4;
    let mut out = vec![0u8; top_down.len()];
    for y in 0..h {
        let src = (h - 1 - y) * stride;
        let dst = y * stride;
        out[dst..dst + stride].copy_from_slice(&top_down[src..src + stride]);
    }
    out
}

/// GLES スワップチェーンを 1 枚作る（形式は通常の選択規則で決める）。
fn create_gles_swapchain(
    session: &Session<OpenGlEs>,
    width: u32,
    height: u32,
) -> Result<(Swapchain<OpenGlEs>, Vec<u32>, u32), String> {
    let formats = session
        .enumerate_swapchain_formats()
        .map_err(|e| format!("enumerate_swapchain_formats: {e:?}"))?;
    let format = GraphicsProvider::pick_format(&formats);
    let swapchain = session
        .create_swapchain(&SwapchainCreateInfo {
            create_flags: SwapchainCreateFlags::EMPTY,
            usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT | SwapchainUsageFlags::SAMPLED,
            format,
            sample_count: 1,
            width,
            height,
            face_count: 1,
            array_size: 1,
            mip_count: 1,
        })
        .map_err(|e| format!("create_swapchain: {e:?}"))?;
    let images = swapchain
        .enumerate_images()
        .map_err(|e| format!("enumerate_images: {e:?}"))?;
    Ok((swapchain, images, format))
}

/// 2D 用スワップチェーン画像へ CPU 画像を転送して提出可能な状態にする。
///
/// 失敗した場合は呼び出し側がスワップチェーンを破棄する前提であり、
/// 本関数は失敗状態の後片付けとして `release_image` を呼ばない場面がある。
/// `wait_image` がエラーのときに `release_image` を呼ぶと openxr クレートの
/// 前提条件で panic するため、待てなかった場合はそのままエラーで返す。
fn upload_pixels_to_swapchain(
    quad: &mut QuadSwapchain,
    gl: &gl::Context,
    pixels: &[u8],
    width: u32,
    height: u32,
    diag: bool,
) -> Result<(), String> {
    let idx = quad
        .swapchain
        .acquire_image()
        .map_err(|e| format!("acquire_image(2D): {e:?}"))?;
    quad.swapchain
        .wait_image(openxr::Duration::from_nanos(WAIT_TIMEOUT_NANOS))
        .map_err(|e| format!("wait_image(2D): {e:?}"))?;
    let texture_name = *quad
        .images
        .get(idx as usize)
        .ok_or_else(|| format!("2D スワップチェーン画像範囲外: {idx}"))?;

    // セッション用文脈で CPU 画像をスワップチェーン画像へ転送する。
    // `pixels` は GL の原点（左下）に合わせて行を反転済みである。
    let gl_error = unsafe {
        gl.bind_texture(
            gl::TEXTURE_2D,
            NonZeroU32::new(texture_name).map(gl::NativeTexture),
        );
        gl.tex_sub_image_2d(
            gl::TEXTURE_2D,
            0,
            0,
            0,
            width as i32,
            height as i32,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            PixelUnpackData::Slice(Some(pixels)),
        );
        let error = gl.get_error();
        gl.bind_texture(gl::TEXTURE_2D, None);
        error
    };
    if gl_error != gl::NO_ERROR {
        let _ = quad.swapchain.release_image();
        return Err(format!("texSubImage2D(2D) 0x{gl_error:x}"));
    }
    // ランタイムが合成する前に転送を確定させる。
    // ADR: 2D フレームの転送頻度はページの再描画に限られるため、正確さを
    // 優先して `glFinish` で完了を待つ。常時 90fps の経路ではない。
    unsafe { gl.finish() };

    if diag {
        log_quad_pixels(gl, texture_name, width as i32, height as i32);
    }
    quad.swapchain
        .release_image()
        .map_err(|e| format!("release_image(2D): {e:?}"))
}

/// WebXR 層のスワップチェーン画像を 1 枚取得する。
///
/// `wait_image` に失敗した場合は `release_image` を呼ばず `None` を返し、
/// 呼び出し側がスワップチェーンを作り直す（失敗状態で解放を試みると panic する）。
fn acquire_layer_image(layer: &mut HostWebXrLayer) -> Option<u32> {
    let mut swapchain = layer.swapchain.lock().unwrap_or_else(|e| e.into_inner());
    let idx = swapchain.acquire_image().ok()?;
    swapchain
        .wait_image(openxr::Duration::from_nanos(WAIT_TIMEOUT_NANOS))
        .ok()?;
    drop(swapchain);
    layer.acquired = Some(idx);
    layer.waited = true;
    layer.images.get(idx as usize).copied()
}

/// GL テクスチャの指定画素を読み戻す（診断専用）。文脈は current であること。
fn read_texture_points(
    gl: &gl::Context,
    texture_name: u32,
    points: &[(i32, i32)],
) -> Option<Vec<[u8; 4]>> {
    unsafe {
        let framebuffer = gl.create_framebuffer().ok()?;
        gl.bind_framebuffer(gl::FRAMEBUFFER, Some(framebuffer));
        gl.framebuffer_texture_2d(
            gl::FRAMEBUFFER,
            gl::COLOR_ATTACHMENT0,
            gl::TEXTURE_2D,
            NonZeroU32::new(texture_name).map(gl::NativeTexture),
            0,
        );
        let status = gl.check_framebuffer_status(gl::FRAMEBUFFER);
        let mut pixels = Vec::with_capacity(points.len());
        if status == gl::FRAMEBUFFER_COMPLETE {
            for &(x, y) in points {
                let mut pixel = [0u8; 4];
                gl.read_pixels(
                    x,
                    y,
                    1,
                    1,
                    gl::RGBA,
                    gl::UNSIGNED_BYTE,
                    PixelPackData::Slice(Some(&mut pixel)),
                );
                pixels.push(pixel);
            }
        }
        gl.bind_framebuffer(gl::FRAMEBUFFER, None);
        gl.delete_framebuffer(framebuffer);
        if status == gl::FRAMEBUFFER_COMPLETE {
            Some(pixels)
        } else {
            None
        }
    }
}

/// 2D Quad テクスチャの上端・中央・下端（ページ座標）の画素をログに出す。
///
/// GL テクスチャの y=0 は下端（ページ下端）であるため、読み戻し位置は
/// ページ座標へ読み替えて記録する。
fn log_quad_pixels(gl: &gl::Context, texture_name: u32, width: i32, height: i32) {
    let max_x = (width - 1).max(0);
    let max_y = (height - 1).max(0);
    let inset_x = (width / 20).clamp(1, max_x);
    let inset_y = (height / 20).clamp(1, max_y);
    // GL y は下端原点。ページの左上は GL (小x, 大y)、右上は (大x, 大y) である。
    let points = [
        (inset_x, max_y - inset_y),                                  // ページ左上
        (max_x - inset_x, max_y - inset_y),                          // ページ右上
        (inset_x, inset_y),                                          // ページ左下
        (max_x - inset_x, inset_y),                                  // ページ右下
        ((width / 2).clamp(0, max_x), (height / 2).clamp(0, max_y)), // 中央
    ];
    match read_texture_points(gl, texture_name, &points) {
        Some(px) if px.len() == 5 => info!(
            "[xr-shell-gles-diag] mode=2d {width}x{height} tl={:?} tr={:?} bl={:?} br={:?} center={:?}",
            px[0], px[1], px[2], px[3], px[4]
        ),
        _ => warn!("[xr-shell-gles-diag] mode=2d 読み戻し失敗"),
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
        let (u, v) =
            intersect_ray_with_quad(Vector3D::zero(), Vector3D::new(0.0, 0.0, -1.0), &pose, size)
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
            intersect_ray_with_quad(Vector3D::zero(), Vector3D::new(0.0, 0.0, 1.0), &pose, size,)
                .is_none()
        );
    }

    #[test]
    fn downscale_keeps_aspect_and_caps_width() {
        // 2560x1440 を上限 1280 へ間引くと 1280x720 になり、行も保たれる。
        let (w, h) = (2560usize, 1440usize);
        let mut rgba = vec![0u8; w * h * 4];
        // 左上が赤、右下が青になるよう塗る。
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                if x < w / 2 && y < h / 2 {
                    rgba[off] = 255;
                } else {
                    rgba[off + 2] = 255;
                }
                rgba[off + 3] = 255;
            }
        }
        let (out, out_w, out_h) = downscale_to_max_width(&rgba, w as u32, h as u32, 1280);
        assert_eq!((out_w, out_h), (1280, 720));
        assert_eq!(out.len(), 1280 * 720 * 4);
        // 左上画素は赤のまま。
        assert_eq!(&out[0..4], &[255, 0, 0, 255]);
        // 右下画素は青のまま。
        let last = out.len() - 4;
        assert_eq!(&out[last..], &[0, 0, 255, 255]);
    }

    #[test]
    fn downscale_leaves_small_frames_untouched() {
        let rgba = vec![7u8; 800 * 600 * 4];
        let (out, out_w, out_h) = downscale_to_max_width(&rgba, 800, 600, 1280);
        assert_eq!((out_w, out_h), (800, 600));
        assert_eq!(out, rgba);
    }

    #[test]
    fn prepare_quad_pixels_flips_rows_for_gl() {
        // 2x2: top-down の先頭行(赤)を GL 上端へ置くため行反転される。
        let top_down: Vec<u8> = vec![
            255, 0, 0, 255, 255, 0, 0, 255, // 上行: 赤
            0, 0, 255, 255, 0, 0, 255, 255, // 下行: 青
        ];
        let out = prepare_quad_pixels(&top_down, 2, 2, None);
        // GL 先頭行（下端）は青、上行（最終行）は赤になる。
        assert_eq!(&out[0..4], &[0, 0, 255, 255]);
        assert_eq!(&out[8..12], &[255, 0, 0, 255]);
    }
}
