/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// skip-unless CARGO_FEATURE_WEBXR
// skip-unless CARGO_FEATURE_WEBGPU begin

// https://immersive-web.github.io/webgpu-binding/#xrgpusubimage-interface
[SecureContext, Exposed=Window, Func="XRGPUBinding::is_enabled"]
interface XRGPUSubImage : XRSubImage {
  [SameObject] readonly attribute GPUTexture colorTexture;
  [SameObject] readonly attribute GPUTexture? depthStencilTexture;
  [SameObject] readonly attribute GPUTexture? motionVectorTexture;

  readonly attribute unsigned long? imageIndex;
  readonly attribute unsigned long colorTextureWidth;
  readonly attribute unsigned long colorTextureHeight;

  GPUTextureViewDescriptor getViewDescriptor();
};

// skip-unless CARGO_FEATURE_WEBGPU end
