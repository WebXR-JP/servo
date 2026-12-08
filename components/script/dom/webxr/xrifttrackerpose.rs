/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object;
use webxr_api::TrackerFrame;

use crate::dom::bindings::codegen::Bindings::XRiftTrackerPoseBinding::XRiftTrackerPoseMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::window::Window;
use crate::dom::xrpose::XRPose;
use crate::dom::xrrigidtransform::XRRigidTransform;
use crate::dom::xrsession::ApiRigidTransform;

/// XRift 独自: 追加トラッカー 1 台の姿勢（`XRFrame.xriftGetTrackers()` が返す）
#[dom_struct]
pub(crate) struct XRiftTrackerPose {
    pose: XRPose,
    name: DOMString,
    serial: DOMString,
    position_valid: bool,
    orientation_valid: bool,
}

impl XRiftTrackerPose {
    fn new_inherited(transform: &XRRigidTransform, tracker: &TrackerFrame) -> XRiftTrackerPose {
        XRiftTrackerPose {
            pose: XRPose::new_inherited(transform),
            name: DOMString::from(tracker.name.as_str()),
            serial: DOMString::from(tracker.serial.as_str()),
            position_valid: tracker.position_valid,
            orientation_valid: tracker.orientation_valid,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        pose: ApiRigidTransform,
        tracker: &TrackerFrame,
    ) -> DomRoot<XRiftTrackerPose> {
        let transform = XRRigidTransform::new(cx, window, pose);
        reflect_dom_object(
            cx,
            Box::new(XRiftTrackerPose::new_inherited(&transform, tracker)),
            window,
        )
    }
}

impl XRiftTrackerPoseMethods<crate::DomTypeHolder> for XRiftTrackerPose {
    fn Name(&self) -> DOMString {
        self.name.clone()
    }

    fn Serial(&self) -> DOMString {
        self.serial.clone()
    }

    fn PositionValid(&self) -> bool {
        self.position_valid
    }

    fn OrientationValid(&self) -> bool {
        self.orientation_valid
    }
}
