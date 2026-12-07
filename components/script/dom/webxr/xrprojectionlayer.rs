/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
#[cfg(feature = "webgpu")]
use log::warn;
#[cfg(feature = "webgpu")]
use webgpu_traits::WebGPURequest;
use webxr_api::LayerId;

#[cfg(feature = "webgpu")]
use script_bindings::codegen::GenericBindings::WebGPUBinding::GPUTextureFormat;

#[cfg(feature = "webgpu")]
use crate::dom::bindings::codegen::Bindings::WebGPUBinding::GPUTexture_Binding::GPUTextureMethods;
use crate::dom::bindings::codegen::Bindings::XRProjectionLayerBinding::XRProjectionLayerMethods;
use crate::dom::bindings::codegen::Bindings::XRWebGLBindingBinding::{XRLayerLayout, XRTextureType};
use crate::dom::bindings::reflector::DomGlobal;
#[cfg(feature = "webgpu")]
use crate::dom::bindings::root::{Dom, DomRoot};
#[cfg(feature = "webgpu")]
use crate::dom::types::{GPUDevice, GPUTexture};
use crate::dom::xrcompositionlayer::XRCompositionLayer;
use crate::dom::xrframe::XRFrame;
use crate::dom::xrsession::XRSession;

#[dom_struct]
pub(crate) struct XRProjectionLayer {
    composition_layer: XRCompositionLayer,
    texture_width: u32,
    texture_height: u32,
    texture_array_length: u32,
    ignore_depth_values: bool,
    #[cfg(feature = "webgpu")]
    gpu_device: Option<Dom<GPUDevice>>,
    #[cfg(feature = "webgpu")]
    color_texture: Option<Dom<GPUTexture>>,
    #[cfg(feature = "webgpu")]
    depth_stencil_texture: Option<Dom<GPUTexture>>,
    #[cfg(feature = "webgpu")]
    color_format: Option<GPUTextureFormat>,
    #[cfg(feature = "webgpu")]
    texture_type: XRTextureType,
}

impl XRProjectionLayer {
    #[cfg(feature = "webgpu")]
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new_webgpu(
        cx: &mut JSContext,
        session: &XRSession,
        layer_id: LayerId,
        layout: XRLayerLayout,
        texture_type: XRTextureType,
        texture_width: u32,
        texture_height: u32,
        texture_array_length: u32,
        ignore_depth_values: bool,
        device: &GPUDevice,
        color_texture: &GPUTexture,
        depth_stencil_texture: Option<&GPUTexture>,
        color_format: GPUTextureFormat,
    ) -> DomRoot<XRProjectionLayer> {
        let global = session.global();
        let window = global.as_window();
        script_bindings::reflector::reflect_dom_object(
            cx,
            Box::new(XRProjectionLayer {
                composition_layer: XRCompositionLayer::new_inherited(
                    session,
                    Some(layer_id),
                    layout,
                ),
                texture_width,
                texture_height,
                texture_array_length,
                ignore_depth_values,
                gpu_device: Some(Dom::from_ref(device)),
                color_texture: Some(Dom::from_ref(color_texture)),
                depth_stencil_texture: depth_stencil_texture.map(Dom::from_ref),
                color_format: Some(color_format),
                texture_type,
            }),
            window,
        )
    }

    pub(crate) fn layer_id(&self) -> Option<LayerId> {
        self.composition_layer.layer_id()
    }

    pub(crate) fn session(&self) -> &XRSession {
        self.composition_layer.session()
    }

    pub(crate) fn is_destroyed(&self) -> bool {
        self.composition_layer.is_destroyed()
    }

    #[cfg(feature = "webgpu")]
    pub(crate) fn color_texture(&self) -> Option<&GPUTexture> {
        self.color_texture.as_deref()
    }

    #[cfg(feature = "webgpu")]
    pub(crate) fn depth_stencil_texture(&self) -> Option<&GPUTexture> {
        self.depth_stencil_texture.as_deref()
    }

    #[cfg(feature = "webgpu")]
    pub(crate) fn color_format(&self) -> Option<GPUTextureFormat> {
        self.color_format
    }

    #[cfg(feature = "webgpu")]
    pub(crate) fn texture_type(&self) -> XRTextureType {
        self.texture_type
    }

    pub(crate) fn begin_frame(&self, _cx: &mut JSContext, _frame: &XRFrame) -> Option<()> {
        if self.composition_layer.is_destroyed() {
            return None;
        }
        Some(())
    }

    pub(crate) fn end_frame(&self, _frame: &XRFrame) -> Option<()> {
        if self.composition_layer.is_destroyed() {
            return Some(());
        }
        #[cfg(feature = "webgpu")]
        {
            let (Some(device), Some(color_texture)) =
                (self.gpu_device.as_ref(), self.color_texture.as_ref())
            else {
                return Some(());
            };
            let global = self.global();
            let hub = global.wgpu_id_hub();
            let command_encoder_id = hub.create_command_encoder_id();
            let command_buffer_id = hub.create_command_buffer_id();
            let Some((sender, receiver)) = servo_base::generic_channel::channel() else {
                warn!("WebGPU XR レイヤー同期用チャネルの作成に失敗");
                return None;
            };
            if let Err(e) = device.channel().0.send(WebGPURequest::SyncXrLayer {
                device_id: device.id().0,
                queue_id: device.queue_id().0,
                texture_id: color_texture.id().0,
                command_encoder_id,
                command_buffer_id,
                sender,
            }) {
                warn!("WebGPURequest::SyncXrLayer 送信失敗: {e}");
                return None;
            }
            match receiver.recv() {
                Ok(Ok(())) => Some(()),
                Ok(Err(e)) => {
                    warn!("SyncXrLayer 失敗: {e}");
                    None
                },
                Err(e) => {
                    warn!("SyncXrLayer 応答受信失敗: {e}");
                    None
                },
            }
        }
        #[cfg(not(feature = "webgpu"))]
        {
            Some(())
        }
    }

    pub(crate) fn destroy_resources(&self) {
        #[cfg(feature = "webgpu")]
        {
            if let Some(tex) = self.color_texture.as_ref() {
                tex.Destroy();
            }
            if let Some(tex) = self.depth_stencil_texture.as_ref() {
                tex.Destroy();
            }
            if let Some(layer_id) = self.layer_id() {
                self.session().destroy_webgpu_layer(layer_id);
            }
        }
    }
}

impl XRProjectionLayerMethods<crate::DomTypeHolder> for XRProjectionLayer {
    /// <https://immersive-web.github.io/layers/#dom-xrprojectionlayer-texturewidth>
    fn TextureWidth(&self) -> u32 {
        self.texture_width
    }

    /// <https://immersive-web.github.io/layers/#dom-xrprojectionlayer-textureheight>
    fn TextureHeight(&self) -> u32 {
        self.texture_height
    }

    /// <https://immersive-web.github.io/layers/#dom-xrprojectionlayer-texturearraylength>
    fn TextureArrayLength(&self) -> u32 {
        self.texture_array_length
    }

    /// <https://immersive-web.github.io/layers/#dom-xrprojectionlayer-ignoredepthvalues>
    fn IgnoreDepthValues(&self) -> bool {
        self.ignore_depth_values
    }
}
