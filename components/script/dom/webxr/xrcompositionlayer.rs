/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::interfaces::XRCompositionLayerHelpers;
use servo_config::pref;
use webxr_api::LayerId;

use crate::dom::bindings::codegen::Bindings::XRCompositionLayerBinding::XRCompositionLayerMethods;
use crate::dom::bindings::codegen::Bindings::XRWebGLBindingBinding::XRLayerLayout;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::xrlayer::XRLayer;
use crate::dom::xrprojectionlayer::XRProjectionLayer;
use crate::dom::xrsession::XRSession;

#[dom_struct]
pub(crate) struct XRCompositionLayer {
    xr_layer: XRLayer,
    layout: XRLayerLayout,
    blend_texture_source_alpha: Cell<bool>,
    fixed_foveation: Cell<Option<f32>>,
    needs_redraw: Cell<bool>,
    destroyed: Cell<bool>,
}

impl XRCompositionLayer {
    pub(crate) fn is_enabled(_cx: &mut JSContext, _global: HandleObject) -> bool {
        pref!(dom_webxr_enabled) && (pref!(dom_webxr_layers_enabled) || pref!(dom_webgpu_enabled))
    }

    #[cfg_attr(not(feature = "webgpu"), expect(dead_code))]
    pub(crate) fn new_inherited(
        session: &XRSession,
        layer_id: Option<LayerId>,
        layout: XRLayerLayout,
    ) -> XRCompositionLayer {
        XRCompositionLayer {
            xr_layer: XRLayer::new_inherited(session, None, layer_id),
            layout,
            blend_texture_source_alpha: Cell::new(true),
            fixed_foveation: Cell::new(None),
            needs_redraw: Cell::new(true),
            destroyed: Cell::new(false),
        }
    }

    pub(crate) fn layer_id(&self) -> Option<LayerId> {
        self.xr_layer.layer_id()
    }

    pub(crate) fn session(&self) -> &XRSession {
        self.xr_layer.session()
    }

    pub(crate) fn is_destroyed(&self) -> bool {
        self.destroyed.get()
    }
}

impl XRCompositionLayerHelpers for XRCompositionLayer {
    fn is_enabled(cx: &mut JSContext, global: HandleObject) -> bool {
        Self::is_enabled(cx, global)
    }
}

impl XRCompositionLayerMethods<crate::DomTypeHolder> for XRCompositionLayer {
    /// <https://immersive-web.github.io/layers/#dom-xrcompositionlayer-layout>
    fn Layout(&self) -> XRLayerLayout {
        self.layout
    }

    /// <https://immersive-web.github.io/layers/#dom-xrcompositionlayer-blendtexturesourcealpha>
    fn BlendTextureSourceAlpha(&self) -> bool {
        self.blend_texture_source_alpha.get()
    }

    /// <https://immersive-web.github.io/layers/#dom-xrcompositionlayer-blendtexturesourcealpha>
    fn SetBlendTextureSourceAlpha(&self, value: bool) {
        self.blend_texture_source_alpha.set(value);
    }

    /// <https://immersive-web.github.io/layers/#dom-xrcompositionlayer-fixedfoveation>
    fn GetFixedFoveation(&self) -> Option<Finite<f32>> {
        self.fixed_foveation.get().map(Finite::wrap)
    }

    /// <https://immersive-web.github.io/layers/#dom-xrcompositionlayer-fixedfoveation>
    fn SetFixedFoveation(&self, value: Option<Finite<f32>>) {
        self.fixed_foveation.set(value.map(|v| *v));
    }

    /// <https://immersive-web.github.io/layers/#dom-xrcompositionlayer-needsredraw>
    fn NeedsRedraw(&self) -> bool {
        self.needs_redraw.get()
    }

    /// <https://immersive-web.github.io/layers/#dom-xrcompositionlayer-destroy>
    fn Destroy(&self) {
        if self.destroyed.replace(true) {
            return;
        }
        if let Some(projection) = self.downcast::<XRProjectionLayer>() {
            projection.destroy_resources();
        }
    }
}
