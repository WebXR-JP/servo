/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! XR_MNDX_xdev_space（Monado / WiVRn）で、入力ソース以外のトラッカーの姿勢を読む。
//!
//! ランタイムはフルトラ用トラッカー（WiVRn の `WiVRn Generic Tracker #N`、VIVE Tracker など）を xdev として公開する。
//! ここではそれらの空間を WebXR セッションと同じ OpenXR セッション上に作り、
//! フレームごとに native（LOCAL）空間で位置を取って [`TrackerFrame`] にする。
//! 部位（hips など）への割り当てはしない。ページ側で決める。
//!
//! xdev には HMD やコントローラー（視線などの付属デバイスを含む）も含まれ、拡張はデバイスの種類を返さない。
//! そのため、ビューアーやコントローラーの空間と同じ位置にある xdev を、そのフレームではトラッカーとして渡さない。
//!
//! openxr-sys に定義が無いので、拡張の型と関数はここで宣言する。

use std::ffi::{CStr, c_char};
use std::time::{Duration, Instant};

use log::{info, warn};
use openxr::sys::{self, Handle};
use openxr::{Instance, Posef, Session, Space, SpaceLocationFlags, Time};
use webxr_api::TrackerFrame;

/// 拡張名（NUL 終端。openxr の `ExtensionSet::other` と同じ形）
pub(crate) const EXTENSION_NAME: &[u8] = b"XR_MNDX_xdev_space\0";

/// 環境変数で、対象にするデバイス名の先頭を指定する（未設定・空文字ですべての xdev）
const DEVICE_NAME_PREFIX_ENV: &str = "XRIFT_XDEV_TRACKER_PREFIX";

/// HMD・コントローラーと同じデバイスとみなす距離（m）。
///
/// 同じデバイスなら、比べる姿勢（ビューアー、グリップ、エイム）のどれかとほぼ一致する。
/// 体に付けたトラッカーが頭やコントローラーの 2 cm 以内に来ることはまず無い、という仮定の値。
/// 手に持ったトラッカーがこれより近づいたフレームでは、そのトラッカーも渡さない。
const SAME_DEVICE_DISTANCE: f32 = 0.02;

/// xdev の一覧の世代番号を確かめる間隔
const GENERATION_CHECK_INTERVAL: Duration = Duration::from_secs(1);

const MAX_XDEVS: usize = 64;

const TYPE_SYSTEM_XDEV_SPACE_PROPERTIES: i32 = 1000444001;
const TYPE_CREATE_XDEV_LIST_INFO: i32 = 1000444002;
const TYPE_GET_XDEV_INFO: i32 = 1000444003;
const TYPE_XDEV_PROPERTIES: i32 = 1000444004;
const TYPE_CREATE_XDEV_SPACE_INFO: i32 = 1000444005;

type XDevId = u64;
type XDevList = u64;

#[repr(C)]
struct SystemXDevSpaceProperties {
    ty: sys::StructureType,
    next: *mut std::ffi::c_void,
    supports_xdev_space: sys::Bool32,
}

#[repr(C)]
struct CreateXDevListInfo {
    ty: sys::StructureType,
    next: *const std::ffi::c_void,
}

#[repr(C)]
struct GetXDevInfo {
    ty: sys::StructureType,
    next: *const std::ffi::c_void,
    id: XDevId,
}

#[repr(C)]
struct XDevProperties {
    ty: sys::StructureType,
    next: *mut std::ffi::c_void,
    name: [c_char; 256],
    serial: [c_char; 256],
    can_create_space: sys::Bool32,
}

#[repr(C)]
struct CreateXDevSpaceInfo {
    ty: sys::StructureType,
    next: *const std::ffi::c_void,
    xdev_list: XDevList,
    id: XDevId,
    offset: sys::Posef,
}

type CreateXDevListFn = unsafe extern "system" fn(
    sys::Session,
    *const CreateXDevListInfo,
    *mut XDevList,
) -> sys::Result;
type GetXDevListGenerationNumberFn = unsafe extern "system" fn(XDevList, *mut u64) -> sys::Result;
type EnumerateXDevsFn =
    unsafe extern "system" fn(XDevList, u32, *mut u32, *mut XDevId) -> sys::Result;
type GetXDevPropertiesFn =
    unsafe extern "system" fn(XDevList, *const GetXDevInfo, *mut XDevProperties) -> sys::Result;
type DestroyXDevListFn = unsafe extern "system" fn(XDevList) -> sys::Result;
type CreateXDevSpaceFn = unsafe extern "system" fn(
    sys::Session,
    *const CreateXDevSpaceInfo,
    *mut sys::Space,
) -> sys::Result;

struct Fns {
    create_list: CreateXDevListFn,
    get_generation: GetXDevListGenerationNumberFn,
    enumerate: EnumerateXDevsFn,
    get_properties: GetXDevPropertiesFn,
    destroy_list: DestroyXDevListFn,
    create_space: CreateXDevSpaceFn,
}

impl Fns {
    fn load(instance: &Instance) -> Result<Self, String> {
        // SAFETY: 名前は NUL 終端の静的文字列で、取れた関数ポインタは拡張の仕様どおりの型へ変える。
        unsafe {
            Ok(Self {
                create_list: std::mem::transmute(proc_addr(instance, c"xrCreateXDevListMNDX")?),
                get_generation: std::mem::transmute(proc_addr(
                    instance,
                    c"xrGetXDevListGenerationNumberMNDX",
                )?),
                enumerate: std::mem::transmute(proc_addr(instance, c"xrEnumerateXDevsMNDX")?),
                get_properties: std::mem::transmute(proc_addr(
                    instance,
                    c"xrGetXDevPropertiesMNDX",
                )?),
                destroy_list: std::mem::transmute(proc_addr(instance, c"xrDestroyXDevListMNDX")?),
                create_space: std::mem::transmute(proc_addr(instance, c"xrCreateXDevSpaceMNDX")?),
            })
        }
    }
}

fn proc_addr(instance: &Instance, name: &CStr) -> Result<sys::pfn::VoidFunction, String> {
    let mut f: Option<sys::pfn::VoidFunction> = None;
    // SAFETY: instance は有効なハンドルで、name は NUL 終端。
    let res = unsafe {
        (instance.entry().fp().get_instance_proc_addr)(instance.as_raw(), name.as_ptr(), &mut f)
    };
    match f {
        Some(f) if res.into_raw() >= 0 => Ok(f),
        _ => Err(format!("xrGetInstanceProcAddr({name:?}) 失敗: {res:?}")),
    }
}

fn check(res: sys::Result, what: &str) -> Result<(), String> {
    if res.into_raw() >= 0 {
        Ok(())
    } else {
        Err(format!("{what} 失敗: {res:?}"))
    }
}

fn c_chars_to_string(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// ランタイムが XR_MNDX_xdev_space を持つか
pub(crate) fn is_supported(supported: &openxr::ExtensionSet) -> bool {
    supported.other.iter().any(|name| name.as_slice() == EXTENSION_NAME)
}

/// システムが xdev の空間を作れるか（拡張を有効にしたインスタンスで呼ぶ）
pub(crate) fn system_supports(instance: &Instance, system: openxr::SystemId) -> bool {
    let mut xdev_props = SystemXDevSpaceProperties {
        ty: sys::StructureType::from_raw(TYPE_SYSTEM_XDEV_SPACE_PROPERTIES),
        next: std::ptr::null_mut(),
        supports_xdev_space: sys::FALSE,
    };
    let mut props = sys::SystemProperties::out(&mut xdev_props as *mut _ as *mut _);
    // SAFETY: props は next に拡張の構造体をつないだ出力用の構造体。
    let res = unsafe {
        (instance.fp().get_system_properties)(instance.as_raw(), system, props.as_mut_ptr())
    };
    res.into_raw() >= 0 && xdev_props.supports_xdev_space == sys::TRUE
}

struct Device {
    name: String,
    serial: String,
    space: Space,
}

/// 1 つの OpenXR セッション上の xdev トラッカー
pub(crate) struct XDevTrackers<G> {
    session: Session<G>,
    fns: Fns,
    prefix: String,
    list: Option<XDevList>,
    generation: u64,
    devices: Vec<Device>,
    last_generation_check: Instant,
}

impl<G> XDevTrackers<G> {
    /// 拡張を有効にしたインスタンスのセッションで作る。読めないときは `None`
    pub(crate) fn new(instance: &Instance, session: &Session<G>) -> Option<Self> {
        let fns = match Fns::load(instance) {
            Ok(fns) => fns,
            Err(e) => {
                warn!("[xdev] {e}");
                return None;
            },
        };
        let prefix = std::env::var(DEVICE_NAME_PREFIX_ENV).unwrap_or_default();
        let mut trackers = Self {
            session: session.clone(),
            fns,
            prefix,
            list: None,
            generation: 0,
            devices: Vec::new(),
            last_generation_check: Instant::now(),
        };
        if let Err(e) = trackers.refresh() {
            warn!("[xdev] {e}");
        }
        Some(trackers)
    }

    fn destroy_devices(&mut self) {
        // Space は Drop で xrDestroySpace される
        self.devices.clear();
        if let Some(list) = self.list.take() {
            // SAFETY: list はこの構造体が作ったハンドル。
            unsafe { (self.fns.destroy_list)(list) };
        }
    }

    fn refresh(&mut self) -> Result<(), String> {
        self.destroy_devices();
        let session = self.session.as_raw();

        let list_info = CreateXDevListInfo {
            ty: sys::StructureType::from_raw(TYPE_CREATE_XDEV_LIST_INFO),
            next: std::ptr::null(),
        };
        let mut list: XDevList = 0;
        // SAFETY: 以下はすべて拡張の仕様どおりの引数で呼ぶ。
        unsafe {
            check(
                (self.fns.create_list)(session, &list_info, &mut list),
                "xrCreateXDevListMNDX",
            )?;
        }
        self.list = Some(list);
        unsafe {
            check(
                (self.fns.get_generation)(list, &mut self.generation),
                "xrGetXDevListGenerationNumberMNDX",
            )?;
        }

        let mut ids = [0 as XDevId; MAX_XDEVS];
        let mut count = 0u32;
        unsafe {
            check(
                (self.fns.enumerate)(list, MAX_XDEVS as u32, &mut count, ids.as_mut_ptr()),
                "xrEnumerateXDevsMNDX",
            )?;
        }

        for &id in &ids[..count as usize] {
            let get = GetXDevInfo {
                ty: sys::StructureType::from_raw(TYPE_GET_XDEV_INFO),
                next: std::ptr::null(),
                id,
            };
            let mut props = XDevProperties {
                ty: sys::StructureType::from_raw(TYPE_XDEV_PROPERTIES),
                next: std::ptr::null_mut(),
                name: [0; 256],
                serial: [0; 256],
                can_create_space: sys::FALSE,
            };
            unsafe {
                check(
                    (self.fns.get_properties)(list, &get, &mut props),
                    "xrGetXDevPropertiesMNDX",
                )?;
            }
            let name = c_chars_to_string(&props.name);
            let serial = c_chars_to_string(&props.serial);
            if props.can_create_space != sys::TRUE || !name.starts_with(&self.prefix) {
                continue;
            }
            let space_info = CreateXDevSpaceInfo {
                ty: sys::StructureType::from_raw(TYPE_CREATE_XDEV_SPACE_INFO),
                next: std::ptr::null(),
                xdev_list: list,
                id,
                offset: sys::Posef::IDENTITY,
            };
            let mut raw_space = sys::Space::NULL;
            unsafe {
                check(
                    (self.fns.create_space)(session, &space_info, &mut raw_space),
                    "xrCreateXDevSpaceMNDX",
                )?;
            }
            // SAFETY: raw_space はこのセッション上で作った空間で、所有権を Space に移す。
            let space = unsafe { Space::reference_from_raw(self.session.clone(), raw_space) };
            self.devices.push(Device {
                name,
                serial,
                space,
            });
        }
        info!(
            "[xdev] xdev {} 台 (prefix={:?}、HMD・コントローラーはフレームごとに位置で除く): {:?}",
            self.devices.len(),
            self.prefix,
            self.devices.iter().map(|d| d.name.as_str()).collect::<Vec<_>>()
        );
        Ok(())
    }

    /// 一覧の世代が変わっていたら（トラッカーの接続・切断）作り直す
    fn refresh_if_changed(&mut self) {
        if self.last_generation_check.elapsed() < GENERATION_CHECK_INTERVAL {
            return;
        }
        self.last_generation_check = Instant::now();
        let changed = match self.list {
            Some(list) => {
                let mut generation = 0u64;
                // SAFETY: list はこの構造体が作ったハンドル。
                let res = unsafe { (self.fns.get_generation)(list, &mut generation) };
                res.into_raw() < 0 || generation != self.generation
            },
            None => true,
        };
        if changed {
            if let Err(e) = self.refresh() {
                warn!("[xdev] {e}");
            }
        }
    }

    /// `base`（native 空間）で各トラッカーの姿勢を取る。
    /// 値がまだ届いていない（長さ 0 のクォータニオンの）デバイスは回転を無効として扱う。
    /// `input_spaces`（ビューアー・コントローラーのグリップとエイム）と同じ位置にある xdev は、
    /// HMD・コントローラーそのものなので返さない。
    pub(crate) fn locate(
        &mut self,
        base: &Space,
        time: Time,
        input_spaces: &[&Space],
    ) -> Vec<TrackerFrame> {
        self.refresh_if_changed();
        self.devices
            .iter()
            .filter_map(|device| {
                // ADR: 判定は毎フレーム、状態を持たずに行う。一度の一致で除外し続けると、手に持った
                // トラッカーが一瞬コントローラーに近づいただけで消えたままになるため。
                // 呼び出しはトラッカー数 × 5 回の xrLocateSpace で、ランタイム内の姿勢の参照だけなので軽い
                if input_spaces
                    .iter()
                    .any(|space| coincides(&device.space, space, time))
                {
                    return None;
                }
                let loc = device.space.locate(base, time).ok()?;
                let position_valid = loc
                    .location_flags
                    .contains(SpaceLocationFlags::POSITION_VALID);
                let o = loc.pose.orientation;
                let orientation_valid = loc
                    .location_flags
                    .contains(SpaceLocationFlags::ORIENTATION_VALID) &&
                    (o.x * o.x + o.y * o.y + o.z * o.z + o.w * o.w) > 1e-6;
                if !position_valid && !orientation_valid {
                    return None;
                }
                let pose = Posef {
                    orientation: if orientation_valid {
                        o
                    } else {
                        Posef::IDENTITY.orientation
                    },
                    position: loc.pose.position,
                };
                Some(TrackerFrame {
                    name: device.name.clone(),
                    serial: device.serial.clone(),
                    transform: super::transform(&pose),
                    position_valid,
                    orientation_valid,
                })
            })
            .collect()
    }
}

/// 2 つの空間の位置が [`SAME_DEVICE_DISTANCE`] 以内か。位置が取れないときは `false`
fn coincides(a: &Space, b: &Space, time: Time) -> bool {
    let Ok(loc) = a.locate(b, time) else {
        return false;
    };
    if !loc
        .location_flags
        .contains(SpaceLocationFlags::POSITION_VALID)
    {
        return false;
    }
    let p = loc.pose.position;
    p.x * p.x + p.y * p.y + p.z * p.z <= SAME_DEVICE_DISTANCE * SAME_DEVICE_DISTANCE
}

impl<G> Drop for XDevTrackers<G> {
    fn drop(&mut self) {
        self.destroy_devices();
    }
}
