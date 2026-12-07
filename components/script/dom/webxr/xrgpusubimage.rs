/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::WebGPUBinding::{
    GPUTextureFormat, GPUTextureViewDescriptor, GPUTextureViewDimension,
};
use script_bindings::reflector::reflect_dom_object;

use crate::dom::bindings::codegen::Bindings::XRGPUSubImageBinding::XRGPUSubImageMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::globalscope::GlobalScope;
use crate::dom::types::GPUTexture;
use crate::dom::xrsubimage::XRSubImage;
use crate::dom::xrviewport::XRViewport;

#[dom_struct]
pub(crate) struct XRGPUSubImage {
    xr_sub_image: XRSubImage,
    color_texture: Dom<GPUTexture>,
    depth_stencil_texture: Option<Dom<GPUTexture>>,
    image_index: Option<u32>,
    color_texture_width: u32,
    color_texture_height: u32,
    color_format: GPUTextureFormat,
}

impl XRGPUSubImage {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        viewport: &XRViewport,
        color_texture: &GPUTexture,
        depth_stencil_texture: Option<&GPUTexture>,
        image_index: Option<u32>,
        color_texture_width: u32,
        color_texture_height: u32,
        color_format: GPUTextureFormat,
    ) -> DomRoot<XRGPUSubImage> {
        reflect_dom_object(
            cx,
            Box::new(XRGPUSubImage {
                xr_sub_image: XRSubImage::new_inherited(viewport),
                color_texture: Dom::from_ref(color_texture),
                depth_stencil_texture: depth_stencil_texture.map(Dom::from_ref),
                image_index,
                color_texture_width,
                color_texture_height,
                color_format,
            }),
            global,
        )
    }
}

impl XRGPUSubImageMethods<crate::DomTypeHolder> for XRGPUSubImage {
    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpusubimage-colortexture>
    fn ColorTexture(&self) -> DomRoot<GPUTexture> {
        DomRoot::from_ref(&self.color_texture)
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpusubimage-depthstenciltexture>
    fn GetDepthStencilTexture(&self) -> Option<DomRoot<GPUTexture>> {
        self.depth_stencil_texture.as_deref().map(DomRoot::from_ref)
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpusubimage-motionvectortexture>
    fn GetMotionVectorTexture(&self) -> Option<DomRoot<GPUTexture>> {
        None
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpusubimage-imageindex>
    fn GetImageIndex(&self) -> Option<u32> {
        self.image_index
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpusubimage-colortexturewidth>
    fn ColorTextureWidth(&self) -> u32 {
        self.color_texture_width
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpusubimage-colortextureheight>
    fn ColorTextureHeight(&self) -> u32 {
        self.color_texture_height
    }

    /// <https://immersive-web.github.io/webgpu-binding/#dom-xrgpusubimage-getviewdescriptor>
    fn GetViewDescriptor(&self) -> GPUTextureViewDescriptor {
        let mut desc = GPUTextureViewDescriptor::default();
        desc.format = Some(self.color_format);
        desc.dimension = Some(GPUTextureViewDimension::_2d);
        desc.baseArrayLayer = self.image_index.unwrap_or(0);
        desc.arrayLayerCount = Some(1);
        desc.baseMipLevel = 0;
        desc.mipLevelCount = Some(1);
        desc
    }
}
