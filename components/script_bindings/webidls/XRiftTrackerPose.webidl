/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// skip-unless CARGO_FEATURE_WEBXR

// XRift 独自: 入力ソース以外の追加トラッカー（フルトラ用の腰・足など）の姿勢。
// OpenXR の XR_MNDX_xdev_space（Monado / WiVRn）で取ったデバイスを、名前とシリアル付きで返す。
// 部位（hips など）への割り当てはページ側で名前から決める。

[SecureContext, Exposed=Window, Pref="dom_webxr_enabled"]
interface XRiftTrackerPose: XRPose {
  // ランタイムが付けたデバイス名（例: "WiVRn Generic Tracker #1"）
  readonly attribute DOMString name;
  readonly attribute DOMString serial;
  // false のとき transform.position は意味を持たない
  readonly attribute boolean positionValid;
  // false のとき transform.orientation は意味を持たない
  readonly attribute boolean orientationValid;
};
