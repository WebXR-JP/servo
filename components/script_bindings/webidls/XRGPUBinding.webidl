/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// skip-unless CARGO_FEATURE_WEBXR
// skip-unless CARGO_FEATURE_WEBGPU begin

// https://immersive-web.github.io/webgpu-binding/#xrgpubinding-interface
[SecureContext, Exposed=Window, Func="XRGPUBinding::is_enabled"]
interface XRGPUBinding {
  [Throws] constructor(XRSession session, GPUDevice device);

  readonly attribute double nativeProjectionScaleFactor;

  [Throws] XRProjectionLayer createProjectionLayer(optional XRGPUProjectionLayerInit init = {});
  [Throws] XRGPUSubImage getViewSubImage(XRProjectionLayer layer, XRView view);
  GPUTextureFormat getPreferredColorFormat();
};

dictionary XRGPUProjectionLayerInit {
  GPUTextureFormat colorFormat = "bgra8unorm";
  GPUTextureFormat depthStencilFormat;
  GPUTextureUsageFlags textureUsage = 0x10;
  double scaleFactor = 1.0;
  XRTextureType textureType = "texture-array";
};

// skip-unless CARGO_FEATURE_WEBGPU end
