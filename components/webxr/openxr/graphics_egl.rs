/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Windows 以外の OpenXR グラフィックス層。`XR_MNDX_egl_enable`（Monado）で EGL を渡す。
//!
//! 流れ:
//!
//! 1. セッション生成（WebGL スレッド）で、WebGL と同じ surfman デバイスにセッション用の
//!    GL コンテキストを 1 つ作り、その EGLDisplay / EGLConfig / EGLContext をランタイムへ渡す。
//!    スワップチェーンの GL テクスチャはこのコンテキストの共有グループに作られる。
//! 2. 層の生成時に、WebGL の文脈に層と同じ大きさのテクスチャ（ページの描画先）を作り、
//!    `eglCreateImageKHR` で EGLImage にして、セッション用の文脈へ取り込む。
//! 3. 提出前に、WebGL の描画を `glFinish` で終わらせてから、セッション用の文脈で
//!    取り込んだテクスチャをスワップチェーン画像へ `glBlitFramebuffer` で写す。
//!
//! スワップチェーン画像の側から EGLImage を作る向きは使えない。Monado のスワップチェーン
//! テクスチャは外部メモリ（EGLImage など）から作られており、`eglCreateImageKHR` が
//! `EGL_BAD_ACCESS` を返す。同じ EGLDisplay 上なら、共有グループが違っても EGLImage で
//! 同じ実体を指せる。surfman も Linux の面共有に同じ仕組みを使っている。

use std::cell::RefCell;
use std::ffi::{CStr, c_int, c_void};
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::ptr;
use std::rc::Rc;
use std::sync::OnceLock;

use euclid::{Size2D, UnknownUnit};
use glow::{self as gl, HasContext};
use log::{info, warn};
use openxr::sys::Handle as _;
use openxr::{
    ExtensionSet, FrameStream, FrameWaiter, Graphics, Instance, Session, Swapchain, SystemId, sys,
};
use surfman::{
    Context as SurfmanContext, ContextAttributeFlags, ContextAttributes, Device as SurfmanDevice,
    Error as SurfmanError, GLApi, GLVersion, SurfaceTexture,
};
use webxr_api::{Error, GLContexts};

use crate::SurfmanGL;
use crate::openxr::graphics::{GraphicsProvider, GraphicsProviderMethods};

pub type Backend = Egl;

/// `GL_RGBA8`
const GL_RGBA8: u32 = 0x8058;
/// `GL_SRGB8_ALPHA8`
const GL_SRGB8_ALPHA8: u32 = 0x8C43;

pub(super) type EGLDisplay = *mut c_void;
pub(super) type EGLContext = *mut c_void;
type EGLSurface = *mut c_void;
type EGLConfig = *mut c_void;
pub(super) type EGLImageKHR = *mut c_void;
type EGLint = i32;
type EGLBoolean = u32;

pub(super) const EGL_NONE: EGLint = 0x3038;
pub(super) const EGL_TRUE: EGLint = 1;
const EGL_CONFIG_ID: EGLint = 0x3028;
const EGL_DRAW: EGLint = 0x3059;
const EGL_READ: EGLint = 0x305A;
pub(super) const EGL_GL_TEXTURE_2D_KHR: u32 = 0x30B1;
pub(super) const EGL_IMAGE_PRESERVED_KHR: EGLint = 0x30D2;
pub(super) const EGL_NO_IMAGE_KHR: EGLImageKHR = ptr::null_mut();

/// 使う EGL 関数。libEGL は実行時に読み込み、プロセス終了まで保持する。
pub(super) struct EglFns {
    pub(super) get_proc_address: sys::platform::EglGetProcAddressMNDX,
    pub(super) get_current_display: unsafe extern "C" fn() -> EGLDisplay,
    pub(super) get_current_context: unsafe extern "C" fn() -> EGLContext,
    get_current_surface: unsafe extern "C" fn(EGLint) -> EGLSurface,
    make_current:
        unsafe extern "C" fn(EGLDisplay, EGLSurface, EGLSurface, EGLContext) -> EGLBoolean,
    query_context: unsafe extern "C" fn(EGLDisplay, EGLContext, EGLint, *mut EGLint) -> EGLBoolean,
    choose_config: unsafe extern "C" fn(
        EGLDisplay,
        *const EGLint,
        *mut EGLConfig,
        EGLint,
        *mut EGLint,
    ) -> EGLBoolean,
    pub(super) get_error: unsafe extern "C" fn() -> EGLint,
    pub(super) create_image_khr: unsafe extern "C" fn(
        EGLDisplay,
        EGLContext,
        u32,
        *mut c_void,
        *const EGLint,
    ) -> EGLImageKHR,
    pub(super) destroy_image_khr: unsafe extern "C" fn(EGLDisplay, EGLImageKHR) -> EGLBoolean,
    image_target_texture_2d_oes: unsafe extern "C" fn(u32, *mut c_void),
    export_dmabuf_image_query_mesa: Option<
        unsafe extern "C" fn(EGLDisplay, EGLImageKHR, *mut c_int, *mut c_int, *mut u64) -> EGLBoolean,
    >,
    export_dmabuf_image_mesa: Option<
        unsafe extern "C" fn(
            EGLDisplay,
            EGLImageKHR,
            *mut c_int,
            *mut EGLint,
            *mut EGLint,
        ) -> EGLBoolean,
    >,
}

unsafe impl Send for EglFns {}
unsafe impl Sync for EglFns {}

pub(super) fn egl() -> Result<&'static EglFns, Error> {
    static FNS: OnceLock<Result<EglFns, String>> = OnceLock::new();
    FNS.get_or_init(|| unsafe { load_egl() })
        .as_ref()
        .map_err(|e| Error::BackendSpecific(e.clone()))
}

unsafe fn load_egl() -> Result<EglFns, String> {
    unsafe {
        // Android の libEGL は `libEGL.so` であり `.so.1` は存在しないため先に試す。
        #[cfg(target_os = "android")]
        let library = libloading::Library::new("libEGL.so").or_else(|first| {
            libloading::Library::new("libEGL.so.1")
                .map_err(|second| format!("libEGL.so を読み込めない: {first} / {second}"))
        })?;
        #[cfg(not(target_os = "android"))]
        let library = libloading::Library::new("libEGL.so.1")
            .map_err(|e| format!("libEGL.so.1 を読み込めない: {e}"))?;
        // 関数ポインタをプロセス終了まで使うので、ライブラリは解放しない。
        let library: &'static libloading::Library = Box::leak(Box::new(library));

        macro_rules! core {
            ($name:literal) => {
                *library
                    .get(concat!($name, "\0").as_bytes())
                    .map_err(|e| format!("{} が無い: {e}", $name))?
            };
        }
        let get_proc_address: sys::platform::EglGetProcAddressMNDX = core!("eglGetProcAddress");
        let ext = |name: &CStr| -> Result<unsafe extern "system" fn(), String> {
            get_proc_address(name.as_ptr())
                .ok_or_else(|| format!("{} が無い", name.to_string_lossy()))
        };
        Ok(EglFns {
            get_proc_address,
            get_current_display: core!("eglGetCurrentDisplay"),
            get_current_context: core!("eglGetCurrentContext"),
            get_current_surface: core!("eglGetCurrentSurface"),
            make_current: core!("eglMakeCurrent"),
            query_context: core!("eglQueryContext"),
            choose_config: core!("eglChooseConfig"),
            get_error: core!("eglGetError"),
            create_image_khr: std::mem::transmute(ext(c"eglCreateImageKHR")?),
            destroy_image_khr: std::mem::transmute(ext(c"eglDestroyImageKHR")?),
            image_target_texture_2d_oes: std::mem::transmute(ext(
                c"glEGLImageTargetTexture2DOES",
            )?),
            export_dmabuf_image_query_mesa: get_proc_address(
                c"eglExportDMABUFImageQueryMESA".as_ptr(),
            )
            .map(|f| std::mem::transmute(f)),
            export_dmabuf_image_mesa: get_proc_address(c"eglExportDMABUFImageMESA".as_ptr())
                .map(|f| std::mem::transmute(f)),
        })
    }
}

/// `EGLImageKHR` からエクスポートした単一プレーン DMA-BUF の情報。
pub(super) struct DmaBufExport {
    pub(super) fd: OwnedFd,
    pub(super) fourcc: i32,
    pub(super) modifier: u64,
    pub(super) stride: u32,
    pub(super) offset: u32,
}

/// `EGLImageKHR` を単一プレーンの DMA-BUF としてエクスポートする。
pub(super) fn export_dmabuf_from_egl_image(
    egl: &EglFns,
    display: EGLDisplay,
    image: EGLImageKHR,
) -> Result<DmaBufExport, Error> {
    let query_fn = egl.export_dmabuf_image_query_mesa.ok_or_else(|| {
        Error::BackendSpecific("eglExportDMABUFImageQueryMESA が無い".into())
    })?;
    let export_fn = egl
        .export_dmabuf_image_mesa
        .ok_or_else(|| Error::BackendSpecific("eglExportDMABUFImageMESA が無い".into()))?;

    let mut fourcc: c_int = 0;
    let mut num_planes: c_int = 0;
    let mut modifier: u64 = 0;
    // SAFETY: `display` と `image` は呼び出し側で有効な EGLDisplay / EGLImageKHR であり、
    // 各出力ポインタは有効なスタック変数を指す。
    let ok = unsafe { query_fn(display, image, &mut fourcc, &mut num_planes, &mut modifier) };
    if ok == 0 {
        let err = unsafe { (egl.get_error)() };
        return Err(Error::BackendSpecific(format!(
            "eglExportDMABUFImageQueryMESA 失敗: 0x{err:x}"
        )));
    }
    if num_planes != 1 {
        return Err(Error::BackendSpecific(format!(
            "DMA-BUF のプレーン数が 1 ではない: num_planes={num_planes} fourcc=0x{fourcc:x} modifier=0x{modifier:x}"
        )));
    }

    let mut fd_raw: c_int = -1;
    let mut stride: EGLint = 0;
    let mut offset: EGLint = 0;
    // SAFETY: `num_planes == 1` を確認済みなので各配列先頭への書き込みは 1 要素に収まる。
    let ok = unsafe { export_fn(display, image, &mut fd_raw, &mut stride, &mut offset) };
    if ok == 0 || fd_raw < 0 {
        let err = unsafe { (egl.get_error)() };
        return Err(Error::BackendSpecific(format!(
            "eglExportDMABUFImageMESA 失敗: err=0x{err:x} fd={fd_raw}"
        )));
    }
    // SAFETY: `eglExportDMABUFImageMESA` が成功して返した新規 FD の所有権を引き取る。
    let fd = unsafe { OwnedFd::from_raw_fd(fd_raw) };
    if stride <= 0 || offset < 0 {
        return Err(Error::BackendSpecific(format!(
            "DMA-BUF のレイアウト値が不正: stride={stride} offset={offset}"
        )));
    }
    Ok(DmaBufExport {
        fd,
        fourcc,
        modifier,
        stride: stride as u32,
        offset: offset as u32,
    })
}

/// 呼び出し時点のスレッドの current な EGL 状態。WebGL スレッドは current な文脈を
/// 自前で覚えているため、こちらで切り替えたら必ず元へ戻す。
struct SavedCurrent {
    display: EGLDisplay,
    draw: EGLSurface,
    read: EGLSurface,
    context: EGLContext,
}

impl SavedCurrent {
    fn capture(egl: &EglFns) -> Self {
        unsafe {
            SavedCurrent {
                display: (egl.get_current_display)(),
                draw: (egl.get_current_surface)(EGL_DRAW),
                read: (egl.get_current_surface)(EGL_READ),
                context: (egl.get_current_context)(),
            }
        }
    }

    fn restore(&self, egl: &EglFns, fallback_display: EGLDisplay) {
        // 何も current でなかった場合は、current を外して元の状態へ戻す。
        let display = if self.display.is_null() {
            fallback_display
        } else {
            self.display
        };
        if display.is_null() {
            return;
        }
        unsafe {
            if (egl.make_current)(display, self.draw, self.read, self.context) == 0 {
                warn!(
                    "eglMakeCurrent で元の文脈へ戻せない: 0x{:x}",
                    (egl.get_error)()
                );
            }
        }
    }
}

/// セッション用の GL コンテキスト。WebGL スレッドまたは常駐ホストスレッドで作り、同じスレッドで破棄する。
pub(super) struct EglSession {
    device: Rc<SurfmanDevice>,
    context: Option<SurfmanContext>,
    display: EGLDisplay,
    egl_context: EGLContext,
    api: GLApi,
    /// セッション用の文脈で使う GL 関数。EGL では関数ポインタが文脈に依らない。
    gl: Rc<gl::Context>,
}

#[expect(dead_code)]
impl EglSession {
    pub(super) fn display(&self) -> EGLDisplay {
        self.display
    }

    pub(super) fn egl_context(&self) -> EGLContext {
        self.egl_context
    }

    pub(super) fn api(&self) -> GLApi {
        self.api
    }

    pub(super) fn gl(&self) -> &Rc<gl::Context> {
        &self.gl
    }

    /// このセッション用 GL コンテキストを呼び出しスレッドで current にする。
    pub(super) fn make_current(&self) -> Result<(), Error> {
        let egl = egl()?;
        // SAFETY: self.display と self.egl_context は create_session_context で
        // 初期化済みであり、Drop までは有効。
        let ok = unsafe {
            (egl.make_current)(self.display, EGL_NO_SURFACE, EGL_NO_SURFACE, self.egl_context)
        };
        if ok == 0 {
            let err = unsafe { (egl.get_error)() };
            return Err(Error::BackendSpecific(format!(
                "eglMakeCurrent(セッション文脈) 0x{err:x}"
            )));
        }
        Ok(())
    }
}

impl Drop for EglSession {
    fn drop(&mut self) {
        let Some(mut context) = self.context.take() else {
            return;
        };
        let saved = egl().ok().map(|egl| (egl, SavedCurrent::capture(egl)));
        if let Err(e) = self.device.destroy_context(&mut context) {
            warn!("セッション用の GL コンテキストを破棄できない: {e:?}");
        }
        if let Some((egl, saved)) = saved {
            if saved.context != self.egl_context {
                saved.restore(egl, self.display);
            }
        }
    }
}

thread_local! {
    /// 今のセッションの GL コンテキスト。新しいセッションを作るときに置き換える。
    static SESSION: RefCell<Option<EglSession>> = const { RefCell::new(None) };
}

/// 呼び出しスレッドの `SESSION` スロットを設定または解放する。
///
/// `Egl::enumerate_swapchain_images` が `SESSION` から `GLApi` を参照するため、
/// 常駐ホストスレッドでも `XrSession` の生存期間中だけ保持させる。
#[expect(dead_code)]
pub(super) fn set_thread_session(session: Option<EglSession>) {
    SESSION.with_borrow_mut(|slot| {
        *slot = session;
    });
}

/// `XR_MNDX_egl_enable` 用の [`Graphics`] 実装。スワップチェーン画像は GL テクスチャ名。
pub enum Egl {}

pub struct EglSessionCreateInfo {
    pub(super) get_proc_address: sys::platform::EglGetProcAddressMNDX,
    pub(super) display: EGLDisplay,
    pub(super) config: EGLConfig,
    pub(super) context: EGLContext,
}

fn cvt(result: sys::Result) -> openxr::Result<sys::Result> {
    if result.into_raw() >= 0 {
        Ok(result)
    } else {
        Err(result)
    }
}

// Android では `Backend` が GLES のため、この実装は使わない。
#[cfg(not(target_os = "android"))]
impl Graphics for Egl {
    type Requirements = ();
    type SessionCreateInfo = EglSessionCreateInfo;
    type Format = u32;
    type SwapchainImage = u32;

    fn raise_format(x: i64) -> u32 {
        x as _
    }

    fn lower_format(x: u32) -> i64 {
        x.into()
    }

    fn requirements(_instance: &Instance, _system: SystemId) -> openxr::Result<()> {
        Ok(())
    }

    unsafe fn create_session(
        instance: &Instance,
        system: SystemId,
        info: &EglSessionCreateInfo,
    ) -> openxr::Result<sys::Session> {
        let binding = sys::GraphicsBindingEGLMNDX {
            ty: sys::GraphicsBindingEGLMNDX::TYPE,
            next: ptr::null(),
            get_proc_address: Some(info.get_proc_address),
            display: info.display,
            config: info.config,
            context: info.context,
        };
        let create_info = sys::SessionCreateInfo {
            ty: sys::SessionCreateInfo::TYPE,
            next: &binding as *const _ as *const _,
            create_flags: Default::default(),
            system_id: system,
        };
        let mut out = sys::Session::NULL;
        unsafe {
            cvt((instance.fp().create_session)(
                instance.as_raw(),
                &create_info,
                &mut out,
            ))?;
        }
        Ok(out)
    }

    fn enumerate_swapchain_images(swapchain: &Swapchain<Self>) -> openxr::Result<Vec<u32>> {
        // GL と GLES の画像構造体は型 ID だけが違い、並びは同じ。
        let ty = SESSION.with_borrow(|session| match session.as_ref().map(|s| s.api) {
            Some(GLApi::GLES) => sys::SwapchainImageOpenGLESKHR::TYPE,
            _ => sys::SwapchainImageOpenGLKHR::TYPE,
        });
        let empty = sys::SwapchainImageOpenGLKHR {
            ty,
            next: ptr::null_mut(),
            image: 0,
        };
        let enumerate = swapchain.instance().fp().enumerate_swapchain_images;
        unsafe {
            let mut count = 0;
            cvt(enumerate(
                swapchain.as_raw(),
                0,
                &mut count,
                ptr::null_mut(),
            ))?;
            let mut images = vec![empty; count as usize];
            cvt(enumerate(
                swapchain.as_raw(),
                count,
                &mut count,
                images.as_mut_ptr() as *mut sys::SwapchainImageBaseHeader,
            ))?;
            images.truncate(count as usize);
            Ok(images.into_iter().map(|image| image.image).collect())
        }
    }
}

// Android では `Backend` が GLES のため、この実装は使わない。
#[cfg(not(target_os = "android"))]
impl GraphicsProviderMethods<Egl> for GraphicsProvider {
    fn enable_graphics_extensions(exts: &mut ExtensionSet, supported: &ExtensionSet) {
        exts.mndx_egl_enable = true;
        // MNDX でも GL / GLES の要件取得を求めるランタイムがあるため、あれば有効にする。
        exts.khr_opengl_enable = supported.khr_opengl_enable;
        exts.khr_opengl_es_enable = supported.khr_opengl_es_enable;
    }

    fn pick_format(formats: &[u32]) -> u32 {
        info!("Available formats: {:?}", formats);
        // WebGL の描画は線形の RGBA8 なので、変換の要らない RGBA8 を優先する。
        for preferred in [GL_RGBA8, GL_SRGB8_ALPHA8] {
            if formats.contains(&preferred) {
                return preferred;
            }
        }
        panic!("No formats supported amongst {:?}", formats);
    }

    fn create_session(
        instance: &Instance,
        system: SystemId,
        contexts: &mut dyn GLContexts<SurfmanGL>,
    ) -> Result<(Session<Egl>, FrameWaiter, FrameStream<Egl>), Error> {
        let egl = egl()?;
        let device = contexts.session_device().ok_or(Error::NoMatchingDevice)?;

        // 前のセッションの文脈を先に片付ける。
        SESSION.with_borrow_mut(|session| session.take());

        let session = create_session_context(egl, device)?;
        request_graphics_requirements(instance, system, session.api);

        let info = EglSessionCreateInfo {
            get_proc_address: egl.get_proc_address,
            display: session.display,
            config: query_config(egl, session.display, session.egl_context)?,
            context: session.egl_context,
        };
        let api = session.api;
        SESSION.with_borrow_mut(|slot| *slot = Some(session));

        let result = unsafe { instance.create_session::<Egl>(system, &info) };
        let result = result.map_err(|e| {
            SESSION.with_borrow_mut(|slot| slot.take());
            Error::BackendSpecific(format!("Instance::create_session (EGL) {:?}", e))
        })?;
        info!("OpenXR のセッションを EGL で作った (api={api:?})");
        Ok(result)
    }

    fn surface_texture_from_swapchain_texture(
        _image: u32,
        _device: &SurfmanDevice,
        _context: &mut SurfmanContext,
        _size: &Size2D<i32, UnknownUnit>,
    ) -> Result<SurfaceTexture, SurfmanError> {
        // EGL では import 経路を使わず、`import_swapchain_images` で取り込む。
        Err(SurfmanError::Unimplemented)
    }
}

/// WebGL と同じデバイスにセッション用の文脈を作り、生の EGL ハンドルを取る。
pub(super) fn create_session_context(
    egl: &EglFns,
    device: Rc<SurfmanDevice>,
) -> Result<EglSession, Error> {
    let api = device.gl_api();
    let version = match api {
        GLApi::GL => GLVersion::new(3, 2),
        GLApi::GLES => GLVersion::new(3, 0),
    };
    let attributes = ContextAttributes {
        version,
        flags: ContextAttributeFlags::empty(),
    };
    let failed = |what: &str, e: SurfmanError| {
        Error::BackendSpecific(format!("セッション用の GL 文脈: {what} {e:?}"))
    };
    let descriptor = device
        .create_context_descriptor(&attributes)
        .map_err(|e| failed("create_context_descriptor", e))?;

    let saved = SavedCurrent::capture(egl);
    let mut context = device
        .create_context(&descriptor, None)
        .map_err(|e| failed("create_context", e))?;
    let handles = device.make_context_current(&context).map(|()| unsafe {
        let gl = gl::Context::from_loader_function_cstr(|name| {
            (egl.get_proc_address)(name.as_ptr()).map_or(ptr::null(), |f| f as *const c_void)
        });
        (
            (egl.get_current_display)(),
            (egl.get_current_context)(),
            Rc::new(gl),
        )
    });
    saved.restore(egl, ptr::null_mut());

    let (display, egl_context, gl) = match handles {
        Ok(handles) => handles,
        Err(e) => {
            let _ = device.destroy_context(&mut context);
            return Err(failed("make_context_current", e));
        },
    };
    Ok(EglSession {
        device,
        context: Some(context),
        display,
        egl_context,
        api,
        gl,
    })
}

/// ランタイムは文脈の EGLConfig を求める。surfman は公開しないので、構成 ID から引き直す。
pub(super) fn query_config(
    egl: &EglFns,
    display: EGLDisplay,
    context: EGLContext,
) -> Result<EGLConfig, Error> {
    unsafe {
        let mut config_id: EGLint = 0;
        if (egl.query_context)(display, context, EGL_CONFIG_ID, &mut config_id) == 0 {
            return Err(Error::BackendSpecific(format!(
                "eglQueryContext(EGL_CONFIG_ID) 0x{:x}",
                (egl.get_error)()
            )));
        }
        let attributes = [EGL_CONFIG_ID, config_id, EGL_NONE];
        let mut config: EGLConfig = ptr::null_mut();
        let mut count: EGLint = 0;
        if (egl.choose_config)(display, attributes.as_ptr(), &mut config, 1, &mut count) == 0 ||
            count < 1
        {
            return Err(Error::BackendSpecific(format!(
                "eglChooseConfig(EGL_CONFIG_ID={config_id}) 0x{:x}",
                (egl.get_error)()
            )));
        }
        Ok(config)
    }
}

/// GL / GLES の要件取得。仕様上セッション生成の前に呼ぶ必要があるランタイムがある。
pub(super) fn request_graphics_requirements(instance: &Instance, system: SystemId, api: GLApi) {
    let result = match api {
        GLApi::GL if instance.exts().khr_opengl_enable.is_some() => instance
            .graphics_requirements::<openxr::OpenGL>(system)
            .map(|r| (r.min_api_version_supported, r.max_api_version_supported)),
        GLApi::GLES if instance.exts().khr_opengl_es_enable.is_some() => instance
            .graphics_requirements::<openxr::OpenGlEs>(system)
            .map(|r| (r.min_api_version_supported, r.max_api_version_supported)),
        _ => return,
    };
    match result {
        Ok((min, max)) => info!("OpenXR の GL 要件 ({api:?}): {min}..{max}"),
        Err(e) => warn!("OpenXR の GL 要件を取れない ({api:?}): {e:?}"),
    }
}


const EGL_NO_SURFACE: EGLSurface = ptr::null_mut();

/// セッション用の文脈を current にして `f` を呼び、元の文脈へ戻す。
fn with_session_current<R>(f: impl FnOnce(&gl::Context) -> R) -> Result<R, Error> {
    let egl = egl()?;
    let (display, context, gl) = SESSION
        .with_borrow(|session| {
            session
                .as_ref()
                .map(|s| (s.display, s.egl_context, s.gl.clone()))
        })
        .ok_or_else(|| Error::BackendSpecific("EGL のセッション文脈が無い".into()))?;
    let saved = SavedCurrent::capture(egl);
    unsafe {
        if (egl.make_current)(display, EGL_NO_SURFACE, EGL_NO_SURFACE, context) == 0 {
            return Err(Error::BackendSpecific(format!(
                "eglMakeCurrent(セッション文脈) 0x{:x}",
                (egl.get_error)()
            )));
        }
    }
    let result = f(&gl);
    saved.restore(egl, display);
    Ok(result)
}

/// 1 層ぶりのコピー資源。
///
/// ページは WebGL の文脈の `page_texture` へ描き、提出前にセッション用の文脈で
/// `session_texture`（同じ実体の EGLImage）からスワップチェーン画像へ写す。
pub(super) struct CopyLayer {
    /// WebGL の文脈のテクスチャ。ページの描画先。
    page_texture: gl::NativeTexture,
    image: EGLImageKHR,
    display: EGLDisplay,
    /// セッション用の文脈のテクスチャ。`page_texture` と同じ実体。
    session_texture: gl::NativeTexture,
    /// セッション用の文脈の読み出し用 FBO（`session_texture`）。
    read_framebuffer: gl::NativeFramebuffer,
    /// セッション用の文脈の書き込み用 FBO。スワップチェーン画像ごとに 1 つ。
    draw_framebuffers: Vec<gl::NativeFramebuffer>,
    width: i32,
    height: i32,
    /// 今のフレームで取得したスワップチェーン画像の番号。
    pub(super) acquired: Option<u32>,
}

impl CopyLayer {
    /// ページの描画先テクスチャ（WebGL の文脈）を返す。
    pub(super) fn page_texture(&self) -> gl::NativeTexture {
        self.page_texture
    }
}

/// 層のコピー資源を作る。`webgl` は WebGL の文脈で、current になっていること。
pub(super) fn create_copy_layer(
    webgl: &gl::Context,
    images: &[u32],
    width: i32,
    height: i32,
) -> Result<CopyLayer, Error> {
    let egl = egl()?;
    let (display, source) = unsafe { ((egl.get_current_display)(), (egl.get_current_context)()) };
    if display.is_null() || source.is_null() {
        return Err(Error::BackendSpecific(
            "WebGL の文脈が current でない".into(),
        ));
    }

    let page_texture = unsafe { create_page_texture(webgl, width, height)? };
    let attributes = [EGL_IMAGE_PRESERVED_KHR, EGL_TRUE, EGL_NONE];
    let image = unsafe {
        (egl.create_image_khr)(
            display,
            source,
            EGL_GL_TEXTURE_2D_KHR,
            page_texture.0.get() as usize as *mut c_void,
            attributes.as_ptr(),
        )
    };
    if image == EGL_NO_IMAGE_KHR {
        let error = unsafe { (egl.get_error)() };
        unsafe { webgl.delete_texture(page_texture) };
        return Err(Error::BackendSpecific(format!(
            "eglCreateImageKHR(page texture) 0x{error:x}"
        )));
    }

    let session_side = with_session_current(|gl| unsafe {
        create_session_side(egl, gl, image, images)
    })
    .and_then(|result| result);
    let (session_texture, read_framebuffer, draw_framebuffers) = match session_side {
        Ok(objects) => objects,
        Err(e) => {
            unsafe {
                (egl.destroy_image_khr)(display, image);
                webgl.delete_texture(page_texture);
            }
            return Err(e);
        },
    };
    info!(
        "EGL コピー層を作った ({width}x{height}, スワップチェーン画像 {} 枚)",
        images.len()
    );
    Ok(CopyLayer {
        page_texture,
        image,
        display,
        session_texture,
        read_framebuffer,
        draw_framebuffers,
        width,
        height,
        acquired: None,
    })
}

pub(super) unsafe fn create_page_texture(
    gl: &gl::Context,
    width: i32,
    height: i32,
) -> Result<gl::NativeTexture, Error> {
    unsafe {
        let texture = gl
            .create_texture()
            .map_err(|e| Error::BackendSpecific(format!("glGenTextures {e}")))?;
        let previous = gl.get_parameter_texture(gl::TEXTURE_BINDING_2D);
        let unpack = gl.get_parameter_buffer(gl::PIXEL_UNPACK_BUFFER_BINDING);
        if unpack.is_some() {
            gl.bind_buffer(gl::PIXEL_UNPACK_BUFFER, None);
        }
        gl.bind_texture(gl::TEXTURE_2D, Some(texture));
        // EGLImage の元は完全なテクスチャである必要がある。ミップマップを要らなくする。
        gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::LINEAR as i32);
        gl.tex_parameter_i32(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::LINEAR as i32);
        gl.tex_image_2d(
            gl::TEXTURE_2D,
            0,
            gl::RGBA8 as i32,
            width,
            height,
            0,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            gl::PixelUnpackData::Slice(None),
        );
        gl.bind_texture(gl::TEXTURE_2D, previous);
        if unpack.is_some() {
            gl.bind_buffer(gl::PIXEL_UNPACK_BUFFER, unpack);
        }
        let error = gl.get_error();
        if error != gl::NO_ERROR {
            gl.delete_texture(texture);
            return Err(Error::BackendSpecific(format!(
                "page texture の確保 0x{error:x}"
            )));
        }
        Ok(texture)
    }
}

/// セッション用の文脈の側（取り込みテクスチャと FBO）を作る。文脈は current であること。
pub(super) unsafe fn create_session_side(
    egl: &EglFns,
    gl: &gl::Context,
    image: EGLImageKHR,
    images: &[u32],
) -> Result<(gl::NativeTexture, gl::NativeFramebuffer, Vec<gl::NativeFramebuffer>), Error> {
    unsafe {
        let fail = |what: &str| Error::BackendSpecific(format!("セッション文脈: {what}"));
        let texture = gl.create_texture().map_err(|_| fail("glGenTextures"))?;
        gl.bind_texture(gl::TEXTURE_2D, Some(texture));
        (egl.image_target_texture_2d_oes)(gl::TEXTURE_2D, image);
        gl.bind_texture(gl::TEXTURE_2D, None);
        let error = gl.get_error();
        if error != gl::NO_ERROR {
            gl.delete_texture(texture);
            return Err(fail(&format!("glEGLImageTargetTexture2DOES 0x{error:x}")));
        }

        let attach = |target: u32, texture: gl::NativeTexture| -> Result<gl::NativeFramebuffer, Error> {
            let framebuffer = gl
                .create_framebuffer()
                .map_err(|_| fail("glGenFramebuffers"))?;
            gl.bind_framebuffer(target, Some(framebuffer));
            gl.framebuffer_texture_2d(
                target,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                Some(texture),
                0,
            );
            let status = gl.check_framebuffer_status(target);
            gl.bind_framebuffer(target, None);
            if status != gl::FRAMEBUFFER_COMPLETE {
                gl.delete_framebuffer(framebuffer);
                return Err(fail(&format!("FBO が不完全 0x{status:x}")));
            }
            Ok(framebuffer)
        };

        let mut framebuffers = Vec::new();
        let result = (|| {
            let read = attach(gl::READ_FRAMEBUFFER, texture)?;
            framebuffers.push(read);
            let mut draws = Vec::with_capacity(images.len());
            for &name in images {
                let texture = gl::NativeTexture(
                    std::num::NonZeroU32::new(name).ok_or_else(|| fail("スワップチェーン画像の名前が 0"))?,
                );
                let draw = attach(gl::DRAW_FRAMEBUFFER, texture)?;
                framebuffers.push(draw);
                draws.push(draw);
            }
            Ok((read, draws))
        })();
        match result {
            Ok((read, draws)) => Ok((texture, read, draws)),
            Err(e) => {
                for framebuffer in framebuffers {
                    gl.delete_framebuffer(framebuffer);
                }
                gl.delete_texture(texture);
                Err(e)
            },
        }
    }
}

/// 取得済みのスワップチェーン画像へページの描画を写す。`webgl` は WebGL の文脈。
pub(super) fn copy_to_swapchain(webgl: &gl::Context, layer: &mut CopyLayer) -> Result<(), Error> {
    let Some(index) = layer.acquired.take() else {
        return Ok(());
    };
    let draw = *layer
        .draw_framebuffers
        .get(index as usize)
        .ok_or_else(|| Error::BackendSpecific(format!("スワップチェーン画像 {index} が無い")))?;
    // 別文脈から読むので、WebGL の描画を先に終わらせる。
    unsafe { webgl.finish() };
    let (read, width, height) = (layer.read_framebuffer, layer.width, layer.height);
    with_session_current(|gl| unsafe {
        gl.bind_framebuffer(gl::READ_FRAMEBUFFER, Some(read));
        gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(draw));
        gl.disable(gl::SCISSOR_TEST);
        gl.blit_framebuffer(
            0,
            0,
            width,
            height,
            0,
            0,
            width,
            height,
            gl::COLOR_BUFFER_BIT,
            gl::NEAREST,
        );
        gl.bind_framebuffer(gl::READ_FRAMEBUFFER, None);
        gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, None);
        // ランタイムが読む前に写し終える。
        gl.finish();
        if copy_diag_enabled() {
            log_swapchain_pixels(gl, draw, width, height, index);
        }
        gl.get_error()
    })
    .and_then(|error| {
        if error == gl::NO_ERROR {
            Ok(())
        } else {
            Err(Error::BackendSpecific(format!("glBlitFramebuffer 0x{error:x}")))
        }
    })
}

/// 層のコピー資源を破棄する。`webgl` は WebGL の文脈で current であること。
pub(super) fn destroy_copy_layer(webgl: &gl::Context, layer: CopyLayer) {
    let _ = with_session_current(|gl| unsafe {
        gl.delete_framebuffer(layer.read_framebuffer);
        for framebuffer in &layer.draw_framebuffers {
            gl.delete_framebuffer(*framebuffer);
        }
        gl.delete_texture(layer.session_texture);
    });
    if let Ok(egl) = egl() {
        unsafe { (egl.destroy_image_khr)(layer.display, layer.image) };
    }
    unsafe { webgl.delete_texture(layer.page_texture) };
}

/// `XR_COPY_DIAG` が `1` / `on` / `true` なら、写した直後のスワップチェーン画像を読み戻す。
pub(super) fn copy_diag_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("XR_COPY_DIAG")
            .map(|v| matches!(v.as_str(), "1" | "on" | "true"))
            .unwrap_or(false)
    })
}

/// スワップチェーン画像の左端・中央・右端の画素をログに出す。最初の数回だけ。
unsafe fn log_swapchain_pixels(
    gl: &gl::Context,
    framebuffer: gl::NativeFramebuffer,
    width: i32,
    height: i32,
    index: u32,
) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNT: AtomicU32 = AtomicU32::new(0);
    if COUNT.fetch_add(1, Ordering::Relaxed) >= 5 {
        return;
    }
    let y = height / 2;
    let read = |x: i32| -> [u8; 4] {
        let mut pixel = [0u8; 4];
        unsafe {
            gl.read_pixels(
                x,
                y,
                1,
                1,
                gl::RGBA,
                gl::UNSIGNED_BYTE,
                gl::PixelPackData::Slice(Some(&mut pixel)),
            );
        }
        pixel
    };
    unsafe { gl.bind_framebuffer(gl::READ_FRAMEBUFFER, Some(framebuffer)) };
    let left = read(2);
    let center = read(width / 2);
    let right = read(width - 3);
    unsafe { gl.bind_framebuffer(gl::READ_FRAMEBUFFER, None) };
    info!(
        "[xr-copy-diag] image={index} {width}x{height} left={left:?} center={center:?} right={right:?}"
    );
}
