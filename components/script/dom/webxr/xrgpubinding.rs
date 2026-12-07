/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use log::warn;
use script_bindings::codegen::GenericBindings::WebGPUBinding::{
    GPUDeviceMethods, GPUTextureFormat, GPUTextureUsageConstants,
};
use script_bindings::interfaces::XRGPUBindingHelpers;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};
use servo_config::pref;
use webgpu_traits::{
    Extent3d, TextureDescriptor, TextureDimension, TextureFormat, TextureUsages, WebGPURequest,
    WebGPUTexture,
};
use webxr_api::{WebGpuLayerInit, WebGpuTextureFormat};

use crate::dom::bindings::codegen::Bindings::WebGPUBinding::{
    GPUExtent3D, GPUExtent3DDict, GPUObjectDescriptorBase, GPUTextureDescriptor,
    GPUTextureDimension,
};
use crate::dom::bindings::codegen::Bindings::XRGPUBindingBinding::{
    XRGPUBindingMethods, XRGPUProjectionLayerInit,
};
use crate::dom::bindings::codegen::Bindings::XRProjectionLayerBinding::XRProjectionLayerMethods;
use crate::dom::bindings::codegen::Bindings::XRWebGLBindingBinding::{XRLayerLayout, XRTextureType};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::USVString;
use crate::dom::types::{GPUDevice, GPUTexture};
use crate::dom::window::Window;
use crate::dom::xrgpusubimage::XRGPUSubImage;
use crate::dom::xrprojectionlayer::XRProjectionLayer;
use crate::dom::xrsession::XRSession;
use crate::dom::xrview::XRView;
use crate::dom::xrviewport::XRViewport;

#[dom_struct]
pub(crate) struct XRGPUBinding {
    reflector_: Reflector,
    session: Dom<XRSession>,
    device: Dom<GPUDevice>,
}

impl XRGPUBinding {
    pub(crate) fn is_enabled(_cx: &mut JSContext, _global: HandleObject) -> bool {
        pref!(dom_webxr_enabled) && pref!(dom_webgpu_enabled)
    }

    fn new_inherited(session: &XRSession, device: &GPUDevice) -> XRGPUBinding {
        XRGPUBinding {
            reflector_: Reflector::new(),
            session: Dom::from_ref(session),
            device: Dom::from_ref(device),
        }
    }

    fn new(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        session: &XRSession,
        device: &GPUDevice,
    ) -> DomRoot<XRGPUBinding> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(XRGPUBinding::new_inherited(session, device)),
            global,
            proto,
        )
    }
}

impl XRGPUBindingHelpers for XRGPUBinding {
    fn is_enabled(cx: &mut JSContext, global: HandleObject) -> bool {
        Self::is_enabled(cx, global)
    }
}

fn map_color_format(
    format: GPUTextureFormat,
) -> Option<(WebGpuTextureFormat, TextureFormat)> {
    match format {
        GPUTextureFormat::Rgba8unorm => {
            Some((WebGpuTextureFormat::Rgba8Unorm, TextureFormat::Rgba8Unorm))
        },
        GPUTextureFormat::Rgba8unorm_srgb => Some((
            WebGpuTextureFormat::Rgba8UnormSrgb,
            TextureFormat::Rgba8UnormSrgb,
        )),
        GPUTextureFormat::Bgra8unorm => {
            Some((WebGpuTextureFormat::Bgra8Unorm, TextureFormat::Bgra8Unorm))
        },
        GPUTextureFormat::Bgra8unorm_srgb => Some((
            WebGpuTextureFormat::Bgra8UnormSrgb,
            TextureFormat::Bgra8UnormSrgb,
        )),
        _ => None,
    }
}

impl XRGPUBindingMethods<crate::DomTypeHolder> for XRGPUBinding {
    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpubinding-xrgpubinding>
    fn Constructor(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        session: &XRSession,
        device: &GPUDevice,
    ) -> Fallible<DomRoot<XRGPUBinding>> {
        if session.is_ended() {
            return Err(Error::InvalidState(None));
        }
        if !session.is_immersive() {
            return Err(Error::InvalidState(None));
        }
        if !session.has_webgpu_feature() {
            return Err(Error::NotSupported(None));
        }
        if !device.is_valid() {
            return Err(Error::InvalidState(None));
        }
        Ok(XRGPUBinding::new(cx, global, proto, session, device))
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpubinding-nativeprojectionscalefactor>
    fn NativeProjectionScaleFactor(&self) -> Finite<f64> {
        Finite::wrap(1.0)
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpubinding-getpreferredcolorformat>
    fn GetPreferredColorFormat(&self) -> GPUTextureFormat {
        #[cfg(target_os = "android")]
        {
            GPUTextureFormat::Rgba8unorm
        }
        #[cfg(not(target_os = "android"))]
        {
            GPUTextureFormat::Bgra8unorm
        }
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpubinding-createprojectionlayer>
    fn CreateProjectionLayer(
        &self,
        cx: &mut JSContext,
        init: &XRGPUProjectionLayerInit,
    ) -> Fallible<DomRoot<XRProjectionLayer>> {
        if self.session.is_ended() || !self.device.is_valid() {
            return Err(Error::InvalidState(None));
        }
        let scale = *init.scaleFactor;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(Error::Type(c"scaleFactor は正の有限数である必要があります".to_owned()));
        }
        if init.textureUsage == 0 {
            return Err(Error::Type(c"textureUsage は 0 以外に指定してください".to_owned()));
        }
        let (webxr_format, wgpu_format) = map_color_format(init.colorFormat)
            .ok_or(Error::NotSupported(None))?;

        let (base_eye_w, base_eye_h, view_count) = self.session.with_session(|s| {
            let vps = s.viewports();
            if vps.is_empty() {
                (1024u32, 1024u32, 2u32)
            } else {
                let first = vps[0].size;
                (first.width.max(1) as u32, first.height.max(1) as u32, vps.len() as u32)
            }
        });
        let eye_w = ((base_eye_w as f64) * scale).round().max(1.0) as u32;
        let eye_h = ((base_eye_h as f64) * scale).round().max(1.0) as u32;

        let (tex_w, tex_h, array_layers, layout) = match init.textureType {
            XRTextureType::Texture_array => {
                let layers = view_count.max(1);
                let layout = if layers >= 2 {
                    XRLayerLayout::Stereo
                } else {
                    XRLayerLayout::Mono
                };
                (eye_w, eye_h, layers, layout)
            },
            XRTextureType::Texture => {
                let layers = view_count.max(1);
                let layout = if layers >= 2 {
                    XRLayerLayout::Stereo_left_right
                } else {
                    XRLayerLayout::Mono
                };
                (eye_w.saturating_mul(layers), eye_h, 1, layout)
            },
        };

        let effective_usage = init.textureUsage | GPUTextureUsageConstants::RENDER_ATTACHMENT;
        let layer_init = WebGpuLayerInit {
            width: tex_w,
            height: tex_h,
            array_layers,
            color_format: webxr_format,
            usage: effective_usage,
        };
        let mut export = self
            .session
            .create_webgpu_layer(layer_init)
            .map_err(|e| {
                warn!("create_webgpu_layer 失敗: {e:?}");
                Error::Operation(None)
            })?;

        let texture_id = self.global().wgpu_id_hub().create_texture_id();
        let size = Extent3d {
            width: export.width,
            height: export.height,
            depth_or_array_layers: export.array_layers,
        };
        let core_usage =
            TextureUsages::from_bits_retain(effective_usage) | TextureUsages::COPY_SRC | TextureUsages::RENDER_ATTACHMENT;
        let core_desc = TextureDescriptor {
            label: Some(Cow::Borrowed("XRProjectionLayer.color")),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: wgpu_format,
            usage: core_usage,
            view_formats: Vec::new(),
        };

        let Some((sender, receiver)) = servo_base::generic_channel::channel() else {
            export.close_untransferred_fd();
            self.session.destroy_webgpu_layer(export.layer_id);
            return Err(Error::Operation(None));
        };

        if let Err(e) = self.device.channel().0.send(WebGPURequest::ImportXrExternalTexture {
            device_id: self.device.id().0,
            texture_id,
            descriptor: core_desc,
            opaque_fd: export.color_opaque_fd,
            allocation_size: export.allocation_size,
            memory_type_bits: export.memory_type_bits,
            sender,
        }) {
            warn!("ImportXrExternalTexture 送信失敗: {e}");
            export.close_untransferred_fd();
            self.session.destroy_webgpu_layer(export.layer_id);
            return Err(Error::Operation(None));
        }

        match receiver.recv() {
            Ok(Ok(())) => {},
            Ok(Err(e)) => {
                warn!("ImportXrExternalTexture 失敗: {e}");
                self.session.destroy_webgpu_layer(export.layer_id);
                return Err(Error::Operation(None));
            },
            Err(e) => {
                warn!("ImportXrExternalTexture 応答受信失敗: {e}");
                self.session.destroy_webgpu_layer(export.layer_id);
                return Err(Error::Operation(None));
            },
        }

        let color_texture = GPUTexture::new_external(
            cx,
            &self.global(),
            WebGPUTexture(texture_id),
            &self.device,
            self.device.channel(),
            size,
            1,
            1,
            GPUTextureDimension::_2d,
            init.colorFormat,
            core_usage.bits(),
            USVString::from(String::from("XRProjectionLayer.color")),
        );

        let depth_stencil_texture = if let Some(depth_format) = init.depthStencilFormat {
            let depth_desc = GPUTextureDescriptor {
                size: GPUExtent3D::GPUExtent3DDict(GPUExtent3DDict {
                    width: export.width,
                    height: export.height,
                    depthOrArrayLayers: export.array_layers,
                }),
                mipLevelCount: 1,
                sampleCount: 1,
                dimension: GPUTextureDimension::_2d,
                format: depth_format,
                usage: GPUTextureUsageConstants::RENDER_ATTACHMENT,
                viewFormats: Vec::new(),
                parent: GPUObjectDescriptorBase {
                    label: USVString::from(String::from("XRProjectionLayer.depthStencil")),
                },
            };
            match self.device.CreateTexture(cx, &depth_desc) {
                Ok(tex) => Some(tex),
                Err(e) => {
                    warn!("XRProjectionLayer 用深度テクスチャ作成失敗: {e:?}");
                    self.session.destroy_webgpu_layer(export.layer_id);
                    return Err(e);
                },
            }
        } else {
            None
        };

        Ok(XRProjectionLayer::new_webgpu(
            cx,
            &self.session,
            export.layer_id,
            layout,
            init.textureType,
            export.width,
            export.height,
            export.array_layers,
            false,
            &self.device,
            &color_texture,
            depth_stencil_texture.as_deref(),
            init.colorFormat,
        ))
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpubinding-getviewsubimage>
    fn GetViewSubImage(
        &self,
        cx: &mut JSContext,
        layer: &XRProjectionLayer,
        view: &XRView,
    ) -> Fallible<DomRoot<XRGPUSubImage>> {
        if layer.session() != &*self.session || layer.is_destroyed() {
            return Err(Error::InvalidState(None));
        }
        if view.session() != &*self.session {
            return Err(Error::InvalidState(None));
        }
        if self.session.is_outside_raf() {
            return Err(Error::InvalidState(None));
        }
        let Some(frame) = self.session.active_frame() else {
            return Err(Error::InvalidState(None));
        };
        let Some(layer_id) = layer.layer_id() else {
            return Err(Error::InvalidState(None));
        };
        let Some(sub_images) = frame.get_sub_images(layer_id) else {
            return Err(Error::Operation(None));
        };
        let view_idx = view.viewport_index();
        let Some(sub_image) = sub_images.view_sub_images.get(view_idx) else {
            return Err(Error::Operation(None));
        };
        let Some(color_texture) = layer.color_texture() else {
            return Err(Error::InvalidState(None));
        };
        let Some(color_format) = layer.color_format() else {
            return Err(Error::InvalidState(None));
        };

        let image_index = match layer.texture_type() {
            XRTextureType::Texture_array => Some(
                sub_image
                    .texture_array_index
                    .unwrap_or(view_idx as u32),
            ),
            XRTextureType::Texture => None,
        };
        let viewport = XRViewport::new(cx, &self.global(), sub_image.viewport);
        Ok(XRGPUSubImage::new(
            cx,
            &self.global(),
            &viewport,
            color_texture,
            layer.depth_stencil_texture(),
            image_index,
            layer.TextureWidth(),
            layer.TextureHeight(),
            color_format,
        ))
    }
}
