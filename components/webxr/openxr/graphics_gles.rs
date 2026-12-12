/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Android の OpenXR グラフィックス層。`XR_KHR_opengl_es_enable` で GLES を渡す。
//!
//! セッションはページの WebGL コンテキストより先に作られるため、WebGL スレッドで
//! current なコンテキストは存在しない。そこで同じ surfman デバイス（同じ接続）に
//! セッション用のコンテキストを作り、それをランタイムへ渡す。
//! ページは取得したスワップチェーン画像へ直接描く（`present.rs` の Import 経路）。

use euclid::{Size2D, UnknownUnit};
use log::{info, warn};
use openxr::{ExtensionSet, FrameStream, FrameWaiter, Instance, Session, SystemId};
use surfman::{
    Context as SurfmanContext, Device as SurfmanDevice, Error as SurfmanError, SurfaceTexture,
};
use webxr_api::{Error, GLContexts};

use crate::SurfmanGL;
use crate::openxr::graphics::{GraphicsProvider, GraphicsProviderMethods};

pub type Backend = openxr::OpenGlEs;

/// `GL_RGBA8`
const GL_RGBA8: u32 = 0x8058;
/// `GL_SRGB8_ALPHA8`
const GL_SRGB8_ALPHA8: u32 = 0x8C43;

impl GraphicsProviderMethods<openxr::OpenGlEs> for GraphicsProvider {
    fn enable_graphics_extensions(exts: &mut ExtensionSet, _supported: &ExtensionSet) {
        // Android では GLES と Android 向けインスタンス生成の両方が必要。
        // 対応の確認は `create_instance_inner` で行う。
        exts.khr_opengl_es_enable = true;
        exts.khr_android_create_instance = true;
    }

    fn pick_format(formats: &[u32]) -> u32 {
        info!("Available formats: {formats:?}");
        // WebGL の描画は線形の RGBA8 なので、変換の要らない RGBA8 を優先する。
        // 次点は SRGB8_ALPHA8、どちらも無ければ先頭の形式に倒して警告する。
        for preferred in [GL_RGBA8, GL_SRGB8_ALPHA8] {
            if formats.contains(&preferred) {
                return preferred;
            }
        }
        let fallback = formats.first().copied().unwrap_or(GL_RGBA8);
        warn!("希望するスワップチェーン形式が無いため {fallback:#x} に倒す: {formats:?}");
        fallback
    }

    fn create_session(
        instance: &Instance,
        system: SystemId,
        contexts: &mut dyn GLContexts<SurfmanGL>,
    ) -> Result<(Session<openxr::OpenGlEs>, FrameWaiter, FrameStream<openxr::OpenGlEs>), Error> {
        let egl = super::graphics_egl::egl()?;
        let device = contexts.session_device().ok_or(Error::NoMatchingDevice)?;

        // 前のセッションの文脈を先に片付ける。
        super::graphics_egl::set_thread_session(None);

        // ADR: セッション生成時点ではページの WebGL コンテキストがまだ存在せず、
        // current なコンテキストも無い。そのため WebGL と同じデバイスにセッション用の
        // コンテキストを作って渡す（EGL 経路と同じ作り方）。
        let session_context = super::graphics_egl::create_session_context(egl, device)?;
        match instance.graphics_requirements::<openxr::OpenGlEs>(system) {
            Ok(req) => info!(
                "OpenXR の GLES 要件: {}..{}",
                req.min_api_version_supported, req.max_api_version_supported
            ),
            Err(e) => warn!("OpenXR の GLES 要件を取れない: {e:?}"),
        }
        let display = session_context.display();
        let context = session_context.egl_context();
        let config = super::graphics_egl::query_config(egl, display, context)?;
        let info = openxr::opengles::SessionCreateInfo::Android {
            display,
            config,
            context,
        };
        // セッションの生存期間中は文脈を保持する。失敗したら破棄する。
        super::graphics_egl::set_thread_session(Some(session_context));
        // SAFETY: 表示・設定・文脈はこのスレッドで作ったセッション用のものであり、
        // `set_thread_session` で保持している間は有効である。
        let result = unsafe { instance.create_session::<openxr::OpenGlEs>(system, &info) };
        let result = result.map_err(|e| {
            super::graphics_egl::set_thread_session(None);
            Error::BackendSpecific(format!("Instance::create_session (GLES/Android) {e:?}"))
        })?;
        info!(
            "OpenXR のセッションを GLES で作った (display={display:p} config={config:p} context={context:p})"
        );
        Ok(result)
    }

    fn surface_texture_from_swapchain_texture(
        _image: u32,
        _device: &SurfmanDevice,
        _context: &mut SurfmanContext,
        _size: &Size2D<i32, UnknownUnit>,
    ) -> Result<SurfaceTexture, SurfmanError> {
        // Android ではスワップチェーン画像を直接描くため、面テクスチャ化はしない。
        Err(SurfmanError::Unimplemented)
    }
}
