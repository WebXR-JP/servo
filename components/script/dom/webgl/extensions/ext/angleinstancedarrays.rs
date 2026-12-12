/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_canvas_traits::webgl::WebGLVersion;

use super::{WebGLExtension, WebGLExtensionSpec, WebGLExtensions};
use crate::dom::bindings::codegen::Bindings::ANGLEInstancedArraysBinding::{
    ANGLEInstancedArraysConstants, ANGLEInstancedArraysMethods,
};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::webgl::webglrenderingcontext::WebGLRenderingContext;

#[dom_struct]
pub(crate) struct ANGLEInstancedArrays {
    reflector_: Reflector,
    ctx: Dom<WebGLRenderingContext>,
}

impl ANGLEInstancedArrays {
    fn new_inherited(ctx: &WebGLRenderingContext) -> Self {
        Self {
            reflector_: Reflector::new(),
            ctx: Dom::from_ref(ctx),
        }
    }
}

impl WebGLExtension for ANGLEInstancedArrays {
    type Extension = Self;

    fn new(cx: &mut JSContext, ctx: &WebGLRenderingContext) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(ANGLEInstancedArrays::new_inherited(ctx)),
            &*ctx.global(),
        )
    }

    fn spec() -> WebGLExtensionSpec {
        WebGLExtensionSpec::Specific(WebGLVersion::WebGL1)
    }

    fn is_supported(ext: &WebGLExtensions) -> bool {
        // ADR: Android の GLES では拡張文字列に instanced_arrays 系が含まれない
        // ドライバがある（Quest 3 / Adreno 740 など）。一方で Servo は GLES では
        // 常に GLES 3.0 の文脈を作る（`ToSurfmanVersion`）ため、instancing は
        // コア機能として利用でき、WebGL2 と同じ `drawArraysInstanced` 等が動く。
        // そのため Android かつ GLES の場合は拡張文字列によらず公開する。
        // GLES 2.0 のみの Android 端末では文脈生成自体が失敗するため、この分岐が
        // 原因で誤って公開されることはない見込みである（Quest 3 のみを対象とする）。
        let gles3_instancing = cfg!(target_os = "android") && ext.is_gles();
        gles3_instancing
            || ext.supports_any_gl_extension(&[
                "GL_ANGLE_instanced_arrays",
                "GL_ARB_instanced_arrays",
                "GL_EXT_instanced_arrays",
                "GL_NV_instanced_arrays",
            ])
    }

    fn enable(ext: &WebGLExtensions) {
        ext.enable_get_vertex_attrib_name(
            ANGLEInstancedArraysConstants::VERTEX_ATTRIB_ARRAY_DIVISOR_ANGLE,
        );
    }

    fn name() -> &'static str {
        "ANGLE_instanced_arrays"
    }
}

impl ANGLEInstancedArraysMethods<crate::DomTypeHolder> for ANGLEInstancedArrays {
    /// <https://www.khronos.org/registry/webgl/extensions/ANGLE_instanced_arrays/>
    fn DrawArraysInstancedANGLE(
        &self,
        cx: &mut JSContext,
        mode: u32,
        first: i32,
        count: i32,
        primcount: i32,
    ) {
        handle_potential_webgl_error!(
            self.ctx,
            self.ctx
                .draw_arrays_instanced(cx, mode, first, count, primcount)
        )
    }

    /// <https://www.khronos.org/registry/webgl/extensions/ANGLE_instanced_arrays/>
    fn DrawElementsInstancedANGLE(
        &self,
        cx: &mut JSContext,
        mode: u32,
        count: i32,
        type_: u32,
        offset: i64,
        primcount: i32,
    ) {
        handle_potential_webgl_error!(
            self.ctx,
            self.ctx
                .draw_elements_instanced(cx, mode, count, type_, offset, primcount)
        )
    }

    fn VertexAttribDivisorANGLE(&self, cx: &mut JSContext, index: u32, divisor: u32) {
        self.ctx.vertex_attrib_divisor(cx, index, divisor);
    }
}
