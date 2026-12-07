/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! 常駐 OpenXR シェル（Linux）用の Vulkan 基盤ヘルパー。
//!
//! OpenXR `XR_KHR_vulkan_enable2` を使ってシェル専用の `VkInstance` / `VkDevice` を構築し、
//! - 2D ブラウザパネルの staging buffer → スワップチェーンコピー
//! - WebGL レイヤーの DMA-BUF (`EGLImageKHR`) インポート → Y 反転 blit
//! - `XR_COPY_DIAG` 用のスワップチェーン画素読み戻し
//! を提供する。

use std::ffi::{CStr, c_char, c_void};
use std::os::unix::io::{FromRawFd, IntoRawFd, OwnedFd};

use ash::vk::{self, Handle as _};
use log::info;
use openxr::{self, Graphics, Instance, SystemId, sys};
use webxr_api::{Error, WebGpuTextureFormat};

use super::graphics_egl::DmaBufExport;

/// DRM 4CC 定数（RGBA8 / BGRA8 系）。
const DRM_FORMAT_ARGB8888: i32 = i32::from_le_bytes(*b"AR24");
const DRM_FORMAT_XRGB8888: i32 = i32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ABGR8888: i32 = i32::from_le_bytes(*b"AB24");
const DRM_FORMAT_XBGR8888: i32 = i32::from_le_bytes(*b"XB24");
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// `HOST_VISIBLE | HOST_COHERENT` な Vulkan バッファ。
struct HostBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: vk::DeviceSize,
    mapped: *mut u8,
}

impl HostBuffer {
    fn new(
        device: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        size: vk::DeviceSize,
        usage: vk::BufferUsageFlags,
    ) -> Result<Self, String> {
        let buffer_info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: `device` は有効な論理デバイス、`buffer_info` は妥当なサイズ・usage を持つ。
        let buffer = unsafe { device.create_buffer(&buffer_info, None) }
            .map_err(|e| format!("vkCreateBuffer 失敗: {e:?}"))?;
        // SAFETY: `buffer` は直前に作成した有効なハンドル。
        let reqs = unsafe { device.get_buffer_memory_requirements(buffer) };
        let Some(mem_type_index) = find_memory_type(
            mem_props,
            reqs.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        ) else {
            // SAFETY: 確保失敗時の片付け。
            unsafe { device.destroy_buffer(buffer, None) };
            return Err("HOST_VISIBLE | HOST_COHERENT なメモリ型が見つからない".into());
        };
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type_index);
        // SAFETY: `alloc_info` は `reqs` に従う妥当な値。
        let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(e) => {
                // SAFETY: 確保失敗時の片付け。
                unsafe { device.destroy_buffer(buffer, None) };
                return Err(format!("vkAllocateMemory(HostBuffer) 失敗: {e:?}"));
            },
        };
        // SAFETY: `buffer` と `memory` は互換かつ未バインド。
        if let Err(e) = unsafe { device.bind_buffer_memory(buffer, memory, 0) } {
            // SAFETY: バインド失敗時の片付け。
            unsafe {
                device.free_memory(memory, None);
                device.destroy_buffer(buffer, None);
            }
            return Err(format!("vkBindBufferMemory 失敗: {e:?}"));
        }
        // SAFETY: `HOST_VISIBLE` メモリ全体を永続マップする。
        let mapped = match unsafe { device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty()) }
        {
            Ok(ptr) => ptr.cast::<u8>(),
            Err(e) => {
                // SAFETY: マップ失敗時の片付け。
                unsafe {
                    device.free_memory(memory, None);
                    device.destroy_buffer(buffer, None);
                }
                return Err(format!("vkMapMemory 失敗: {e:?}"));
            },
        };
        Ok(Self {
            buffer,
            memory,
            size,
            mapped,
        })
    }

    fn destroy(self, device: &ash::Device) {
        // SAFETY: すべてのコマンドバッファが GPU 完了済みである前提で解放する。
        unsafe {
            device.unmap_memory(self.memory);
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// インポートした WebGL DMA-BUF 側の Vulkan 画像資源。
pub(super) struct ImportedDmaBufImage {
    pub(super) image: vk::Image,
    memory: vk::DeviceMemory,
    #[expect(dead_code)]
    pub(super) format: vk::Format,
}

impl ImportedDmaBufImage {
    pub(super) fn destroy(self, vk: &VulkanContext) {
        // SAFETY: GPU キュー待機後に呼ばれるため `image` / `memory` は未使用。
        unsafe {
            vk.device.destroy_image(self.image, None);
            vk.device.free_memory(self.memory, None);
        }
    }
}

/// WebGPU へ Opaque FD でエクスポートした Vulkan 画像資源。
pub(super) struct ExportedOpaqueImage {
    pub(super) image: vk::Image,
    memory: vk::DeviceMemory,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) array_layers: u32,
    pub(super) format: vk::Format,
    pub(super) allocation_size: u64,
    pub(super) memory_type_bits: u32,
}

impl ExportedOpaqueImage {
    pub(super) fn destroy(self, vk: &VulkanContext) {
        // SAFETY: GPU キュー待機後に呼ばれるため `image` / `memory` は未使用。
        unsafe {
            vk.device.destroy_image(self.image, None);
            vk.device.free_memory(self.memory, None);
        }
    }
}

/// 常駐シェルが所有する Vulkan コンテキスト。
pub(super) struct VulkanContext {
    _entry: ash::Entry,
    pub(super) instance: ash::Instance,
    pub(super) physical_device: vk::PhysicalDevice,
    pub(super) device_uuid: [u8; 16],
    pub(super) device: ash::Device,
    pub(super) queue: vk::Queue,
    pub(super) queue_family_index: u32,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    supports_dma_buf: bool,
    external_memory_fd_fn: Option<ash::khr::external_memory_fd::Device>,
    staging: Option<HostBuffer>,
    readback: Option<HostBuffer>,
}

impl VulkanContext {
    /// OpenXR の `XR_KHR_vulkan_enable2` を使ってシェル専用の Vulkan コンテキストを作る。
    pub(super) fn new(xr_instance: &Instance, system: SystemId) -> Result<Self, String> {
        let reqs = openxr::Vulkan::requirements(xr_instance, system)
            .map_err(|e| format!("Vulkan::requirements 失敗: {e:?}"))?;
        // SAFETY: Vulkan ローダを動的読み込みする。
        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| format!("Vulkan ローダ (libvulkan) を読み込めない: {e}"))?;

        let loader_ver = unsafe { entry.try_enumerate_instance_version() }
            .ok()
            .flatten()
            .unwrap_or(vk::API_VERSION_1_0);
        let min_ver = vk::make_api_version(
            0,
            reqs.min_api_version_supported.major() as u32,
            reqs.min_api_version_supported.minor() as u32,
            reqs.min_api_version_supported.patch() as u32,
        );
        let max_ver = vk::make_api_version(
            0,
            reqs.max_api_version_supported.major() as u32,
            reqs.max_api_version_supported.minor() as u32,
            reqs.max_api_version_supported.patch() as u32,
        );
        let api_version = vk::API_VERSION_1_2.min(loader_ver).min(max_ver).max(min_ver);

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"xrift-client")
            .application_version(0)
            .engine_name(c"Servo")
            .engine_version(0)
            .api_version(api_version);
        let vk_inst_info = vk::InstanceCreateInfo::default().application_info(&app_info);

        // SAFETY: `ash` と `openxr-sys` の `VkGetInstanceProcAddr` は同一 ABI の C 関数ポインタ。
        let get_instance_proc_addr: sys::platform::VkGetInstanceProcAddr =
            unsafe { std::mem::transmute(entry.static_fn().get_instance_proc_addr) };

        // SAFETY: `reqs` を取得済みであり、`vk_inst_info` は有効な構造体を指す。
        let raw_vk_instance = unsafe {
            xr_instance.create_vulkan_instance(
                system,
                get_instance_proc_addr,
                (&vk_inst_info as *const vk::InstanceCreateInfo).cast(),
            )
        }
        .map_err(|e| format!("xrCreateVulkanInstanceKHR(XR) 失敗: {e:?}"))?
        .map_err(|vk_err| format!("xrCreateVulkanInstanceKHR(VK) 失敗: {vk_err}"))?;

        let vk_instance_handle = vk::Instance::from_raw(raw_vk_instance as usize as u64);
        // SAFETY: `raw_vk_instance` は OpenXR が生成した有効な `VkInstance`。
        let instance = unsafe { ash::Instance::load(entry.static_fn(), vk_instance_handle) };

        // SAFETY: `vk_instance_handle` は `create_vulkan_instance` で取得した有効値。
        let raw_phys = unsafe { xr_instance.vulkan_graphics_device(system, raw_vk_instance) }
            .map_err(|e| {
                // SAFETY: エラー時に生成済み `VkInstance` を解放する。
                unsafe { instance.destroy_instance(None) };
                format!("xrGetVulkanGraphicsDevice2KHR 失敗: {e:?}")
            })?;
        let physical_device = vk::PhysicalDevice::from_raw(raw_phys as usize as u64);

        let device_uuid = query_device_uuid(&instance, physical_device);
        let uuid_hex: String = device_uuid.iter().map(|b| format!("{b:02x}")).collect();

        // SAFETY: `physical_device` は有効な物理デバイス。
        let queue_families =
            unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
        let queue_family_index = queue_families
            .iter()
            .enumerate()
            .find(|(_, props)| {
                props.queue_count > 0 && props.queue_flags.contains(vk::QueueFlags::GRAPHICS)
            })
            .map(|(i, _)| i as u32)
            .ok_or_else(|| {
                // SAFETY: 失敗時のインスタンス解放。
                unsafe { instance.destroy_instance(None) };
                String::from("グラフィックスキューを持つ Vulkan キューファミリが無い")
            })?;

        // SAFETY: `physical_device` は有効な物理デバイス。
        let available_exts =
            unsafe { instance.enumerate_device_extension_properties(physical_device) }
                .unwrap_or_default();
        let has_ext = |name: &CStr| -> bool {
            available_exts.iter().any(|ext| {
                // SAFETY: `extension_name` は Vulkan 仕様上 NUL 終端の固定長配列。
                unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) == name }
            })
        };

        let supports_external_memory_fd = has_ext(ash::khr::external_memory_fd::NAME);
        let supports_dma_buf = supports_external_memory_fd
            && has_ext(ash::ext::external_memory_dma_buf::NAME)
            && has_ext(ash::ext::image_drm_format_modifier::NAME);

        let mut enabled_exts: Vec<*const c_char> = Vec::new();
        if supports_external_memory_fd {
            enabled_exts.push(ash::khr::external_memory_fd::NAME.as_ptr());
        }
        if supports_dma_buf {
            enabled_exts.push(ash::ext::external_memory_dma_buf::NAME.as_ptr());
            enabled_exts.push(ash::ext::image_drm_format_modifier::NAME.as_ptr());
            if api_version < vk::API_VERSION_1_2 && has_ext(ash::khr::image_format_list::NAME) {
                enabled_exts.push(ash::khr::image_format_list::NAME.as_ptr());
            }
            if api_version < vk::API_VERSION_1_1
                && has_ext(ash::khr::sampler_ycbcr_conversion::NAME)
            {
                enabled_exts.push(ash::khr::sampler_ycbcr_conversion::NAME.as_ptr());
            }
        }
        if api_version < vk::API_VERSION_1_1 {
            for ext in [
                ash::khr::external_memory::NAME,
                ash::khr::dedicated_allocation::NAME,
                ash::khr::get_memory_requirements2::NAME,
            ] {
                if has_ext(ext) {
                    enabled_exts.push(ext.as_ptr());
                }
            }
        }

        let priorities = [1.0f32];
        let queue_infos = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&priorities)];
        let vk_device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_infos)
            .enabled_extension_names(&enabled_exts);

        // SAFETY: `physical_device` / `vk_device_info` は有効。
        let raw_vk_device = unsafe {
            xr_instance.create_vulkan_device(
                system,
                get_instance_proc_addr,
                raw_phys,
                (&vk_device_info as *const vk::DeviceCreateInfo).cast(),
            )
        }
        .map_err(|e| {
            // SAFETY: 失敗時のインスタンス解放。
            unsafe { instance.destroy_instance(None) };
            format!("xrCreateVulkanDeviceKHR(XR) 失敗: {e:?}")
        })?
        .map_err(|vk_err| {
            // SAFETY: 失敗時のインスタンス解放。
            unsafe { instance.destroy_instance(None) };
            format!("xrCreateVulkanDeviceKHR(VK) 失敗: {vk_err}")
        })?;

        let vk_device_handle = vk::Device::from_raw(raw_vk_device as usize as u64);
        // SAFETY: `raw_vk_device` は OpenXR が生成した有効な `VkDevice`。
        let device = unsafe { ash::Device::load(instance.fp_v1_0(), vk_device_handle) };
        // SAFETY: 要求した単一キューファミリの index 0 を取得する。
        let queue = unsafe { device.get_device_queue(queue_family_index, 0) };

        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(queue_family_index);
        // SAFETY: 有効な論理デバイスとキューファミリでコマンドプールを作成する。
        let command_pool = unsafe { device.create_command_pool(&pool_info, None) }.map_err(|e| {
            unsafe {
                device.destroy_device(None);
                instance.destroy_instance(None);
            }
            format!("vkCreateCommandPool 失敗: {e:?}")
        })?;

        let alloc_cb_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: 直前に作成した `command_pool` から 1 本割り当てる。
        let command_buffer =
            unsafe { device.allocate_command_buffers(&alloc_cb_info) }.map_err(|e| {
                unsafe {
                    device.destroy_command_pool(command_pool, None);
                    device.destroy_device(None);
                    instance.destroy_instance(None);
                }
                format!("vkAllocateCommandBuffers 失敗: {e:?}")
            })?[0];

        let fence_info = vk::FenceCreateInfo::default();
        // SAFETY: 有効な論理デバイスでフェンスを作成する。
        let fence = unsafe { device.create_fence(&fence_info, None) }.map_err(|e| {
            unsafe {
                device.destroy_command_pool(command_pool, None);
                device.destroy_device(None);
                instance.destroy_instance(None);
            }
            format!("vkCreateFence 失敗: {e:?}")
        })?;

        // SAFETY: `physical_device` は有効。
        let mem_props = unsafe { instance.get_physical_device_memory_properties(physical_device) };
        let external_memory_fd_fn = supports_external_memory_fd
            .then(|| ash::khr::external_memory_fd::Device::new(&instance, &device));

        info!(
            "[xr-shell] Vulkan コンテキスト初期化完了: api={}.{}.{} queue_family={} ext_mem_fd={} dma_buf={} device_uuid={}",
            vk::api_version_major(api_version),
            vk::api_version_minor(api_version),
            vk::api_version_patch(api_version),
            queue_family_index,
            supports_external_memory_fd,
            supports_dma_buf,
            uuid_hex,
        );

        Ok(Self {
            _entry: entry,
            instance,
            physical_device,
            device_uuid,
            device,
            queue,
            queue_family_index,
            command_pool,
            command_buffer,
            fence,
            mem_props,
            supports_dma_buf,
            external_memory_fd_fn,
            staging: None,
            readback: None,
        })
    }

    /// `openxr::Vulkan::SessionCreateInfo` を構築する。
    pub(super) fn session_create_info(&self) -> openxr::vulkan::SessionCreateInfo {
        openxr::vulkan::SessionCreateInfo {
            instance: self.instance.handle().as_raw() as usize as *const c_void,
            physical_device: self.physical_device.as_raw() as usize as *const c_void,
            device: self.device.handle().as_raw() as usize as *const c_void,
            queue_family_index: self.queue_family_index,
            queue_index: 0,
        }
    }

    /// OpenXR スワップチェーンの対応形式から UNORM 優先（次点 SRGB）で形式を選ぶ。
    pub(super) fn pick_swapchain_format(formats: &[u32]) -> Result<vk::Format, Error> {
        info!("[xr-shell] Vulkan スワップチェーン対応形式: {:?}", formats);
        let preferred = [
            vk::Format::R8G8B8A8_UNORM,
            vk::Format::B8G8R8A8_UNORM,
            vk::Format::R8G8B8A8_SRGB,
            vk::Format::B8G8R8A8_SRGB,
        ];
        for fmt in preferred {
            if formats.contains(&(fmt.as_raw() as u32)) {
                return Ok(fmt);
            }
        }
        Err(Error::BackendSpecific(format!(
            "利用可能な Vulkan スワップチェーン形式が無い: {formats:?}"
        )))
    }

    /// WebGPU レイヤーのカラー形式と一致するスワップチェーン形式を優先して選択する。
    pub(super) fn pick_webgpu_swapchain_format(
        formats: &[u32],
        color_format: WebGpuTextureFormat,
    ) -> Result<vk::Format, Error> {
        let preferred = match color_format {
            WebGpuTextureFormat::Bgra8Unorm => [
                vk::Format::B8G8R8A8_UNORM,
                vk::Format::R8G8B8A8_UNORM,
                vk::Format::B8G8R8A8_SRGB,
                vk::Format::R8G8B8A8_SRGB,
            ],
            WebGpuTextureFormat::Bgra8UnormSrgb => [
                vk::Format::B8G8R8A8_SRGB,
                vk::Format::R8G8B8A8_SRGB,
                vk::Format::B8G8R8A8_UNORM,
                vk::Format::R8G8B8A8_UNORM,
            ],
            WebGpuTextureFormat::Rgba8Unorm => [
                vk::Format::R8G8B8A8_UNORM,
                vk::Format::B8G8R8A8_UNORM,
                vk::Format::R8G8B8A8_SRGB,
                vk::Format::B8G8R8A8_SRGB,
            ],
            WebGpuTextureFormat::Rgba8UnormSrgb => [
                vk::Format::R8G8B8A8_SRGB,
                vk::Format::B8G8R8A8_SRGB,
                vk::Format::R8G8B8A8_UNORM,
                vk::Format::B8G8R8A8_UNORM,
            ],
        };
        for fmt in preferred {
            if formats.contains(&(fmt.as_raw() as u32)) {
                return Ok(fmt);
            }
        }
        Self::pick_swapchain_format(formats)
    }

    /// 2D ブラウザパネルのトップダウン画素を OpenXR スワップチェーン画像へ転送する。
    pub(super) fn upload_rgba_to_swapchain_image(
        &mut self,
        swapchain_image: u64,
        format: vk::Format,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Result<(), String> {
        let byte_len = pixels.len() as vk::DeviceSize;
        self.ensure_staging(byte_len)?;
        let staging = self.staging.as_ref().expect("直上で確保済み");

        // SAFETY: `staging.mapped` は `byte_len` 以上の `HOST_VISIBLE | HOST_COHERENT` 領域。
        unsafe {
            let dst = std::slice::from_raw_parts_mut(staging.mapped, pixels.len());
            if is_bgra_format(format) {
                for (src_px, dst_px) in pixels.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = src_px[3];
                }
            } else {
                dst.copy_from_slice(pixels);
            }
        }

        let staging_buf = staging.buffer;
        let dst_image = vk::Image::from_raw(swapchain_image);

        self.submit_and_wait(|device, cmd| {
            transition_image_layout(
                device,
                cmd,
                dst_image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                1,
            );
            let region = vk::BufferImageCopy::default()
                .buffer_offset(0)
                .buffer_row_length(0)
                .buffer_image_height(0)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                .image_extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                });
            // SAFETY: `staging_buf` は `TRANSFER_SRC` かつ `dst_image` は `TRANSFER_DST_OPTIMAL`。
            unsafe {
                device.cmd_copy_buffer_to_image(
                    cmd,
                    staging_buf,
                    dst_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    std::slice::from_ref(&region),
                );
            }
            transition_image_layout(
                device,
                cmd,
                dst_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::COLOR_ATTACHMENT_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                1,
            );
        })
    }

    /// WebGL 側の DMA-BUF を Vulkan 画像としてインポートする。
    pub(super) fn import_dmabuf_image(
        &mut self,
        dmabuf: DmaBufExport,
        width: i32,
        height: i32,
        swapchain_format: vk::Format,
    ) -> Result<ImportedDmaBufImage, Error> {
        if !self.supports_dma_buf {
            return Err(Error::BackendSpecific(
                "Vulkan デバイスが VK_EXT_external_memory_dma_buf / VK_EXT_image_drm_format_modifier を持たない".into(),
            ));
        }
        let external_memory_fd_fn = self.external_memory_fd_fn.as_ref().ok_or_else(|| {
            Error::BackendSpecific("VK_KHR_external_memory_fd が無い".into())
        })?;
        if dmabuf.modifier == DRM_FORMAT_MOD_INVALID {
            return Err(Error::BackendSpecific(
                "EGL が返した DMA-BUF modifier が DRM_FORMAT_MOD_INVALID".into(),
            ));
        }
        let srgb = is_srgb_format(swapchain_format);
        let format = drm_fourcc_to_vk_format(dmabuf.fourcc, srgb)?;

        info!(
            "[xr-shell] DMA-BUF インポート: {width}x{height} fourcc=0x{:x} modifier=0x{:x} stride={} offset={} vk_format={}",
            dmabuf.fourcc, dmabuf.modifier, dmabuf.stride, dmabuf.offset, format.as_raw()
        );

        let plane_layout = vk::SubresourceLayout {
            offset: dmabuf.offset as vk::DeviceSize,
            size: 0,
            row_pitch: dmabuf.stride as vk::DeviceSize,
            array_pitch: 0,
            depth_pitch: 0,
        };
        let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(dmabuf.modifier)
            .plane_layouts(std::slice::from_ref(&plane_layout));
        let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);

        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: width as u32,
                height: height as u32,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_image_info)
            .push_next(&mut modifier_info);

        // SAFETY: `self.device` は有効で、`VK_EXT_image_drm_format_modifier` が有効化済み。
        let image = unsafe { self.device.create_image(&image_info, None) }.map_err(|e| {
            Error::BackendSpecific(format!("vkCreateImage(DMA-BUF) 失敗: {e:?}"))
        })?;

        // SAFETY: `image` は直前に作成した有効値。
        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let fd_raw = dmabuf.fd.into_raw_fd();

        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: `fd_raw` は有効な DMA-BUF FD。失敗時は `OwnedFd::from_raw_fd` で確実に閉じる。
        if let Err(e) = unsafe {
            external_memory_fd_fn.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd_raw,
                &mut fd_props,
            )
        } {
            let _ = unsafe { OwnedFd::from_raw_fd(fd_raw) };
            unsafe { self.device.destroy_image(image, None) };
            return Err(Error::BackendSpecific(format!(
                "vkGetMemoryFdPropertiesKHR(DMA-BUF) 失敗: {e:?}"
            )));
        }

        let Some(mem_type_index) = find_memory_type(
            &self.mem_props,
            reqs.memory_type_bits & fd_props.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        ) else {
            let _ = unsafe { OwnedFd::from_raw_fd(fd_raw) };
            unsafe { self.device.destroy_image(image, None) };
            return Err(Error::BackendSpecific(format!(
                "DMA-BUF に適合するメモリ型が無い: img_bits=0x{:x} fd_bits=0x{:x}",
                reqs.memory_type_bits, fd_props.memory_type_bits
            )));
        };

        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(fd_raw);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type_index)
            .push_next(&mut import_fd)
            .push_next(&mut dedicated);

        // SAFETY: Vulkan 仕様により、`vkAllocateMemory` 成功時は `fd_raw` の所有権がドライバへ移り、
        // 失敗時は呼び出し側が閉じる必要がある。
        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(e) => {
                let _ = unsafe { OwnedFd::from_raw_fd(fd_raw) };
                unsafe { self.device.destroy_image(image, None) };
                return Err(Error::BackendSpecific(format!(
                    "vkAllocateMemory(DMA-BUF) 失敗: {e:?}"
                )));
            },
        };

        // SAFETY: `image` と `memory` は互換で未バインド。
        if let Err(e) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            unsafe {
                self.device.free_memory(memory, None);
                self.device.destroy_image(image, None);
            }
            return Err(Error::BackendSpecific(format!(
                "vkBindImageMemory(DMA-BUF) 失敗: {e:?}"
            )));
        }

        // 初回フレームで `GENERAL -> TRANSFER_SRC_OPTIMAL` へ整合して遷移できるよう `GENERAL` へ移す。
        if let Err(e) = self.submit_and_wait(|device, cmd| {
            transition_image_layout(
                device,
                cmd,
                image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::GENERAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::ALL_COMMANDS,
                1,
            );
        }) {
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(Error::BackendSpecific(format!(
                "DMA-BUF 初回レイアウト遷移失敗: {e}"
            )));
        }

        Ok(ImportedDmaBufImage {
            image,
            memory,
            format,
        })
    }

    /// WebGL DMA-BUF 画像を Y 反転しながら OpenXR スワップチェーン画像へ blit する。
    pub(super) fn blit_webgl_dmabuf_to_swapchain(
        &mut self,
        src: &ImportedDmaBufImage,
        swapchain_image: u64,
        width: i32,
        height: i32,
    ) -> Result<(), String> {
        let dst_image = vk::Image::from_raw(swapchain_image);
        self.submit_and_wait(|device, cmd| {
            // DMA-BUF 側は外部（OpenGL）で書き込まれた直後のため `GENERAL` から遷移し、
            // 圧縮 modifier 等の内容を破棄しないようにする。
            transition_image_layout(
                device,
                cmd,
                src.image,
                vk::ImageLayout::GENERAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::MEMORY_WRITE,
                vk::AccessFlags::TRANSFER_READ,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::TRANSFER,
                1,
            );
            transition_image_layout(
                device,
                cmd,
                dst_image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                1,
            );
            let blit = vk::ImageBlit::default()
                .src_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                // WebGL は左下原点（bottom-up）、OpenXR Vulkan は左上原点（top-down）のため Y を反転する。
                .src_offsets([
                    vk::Offset3D {
                        x: 0,
                        y: height,
                        z: 0,
                    },
                    vk::Offset3D {
                        x: width,
                        y: 0,
                        z: 1,
                    },
                ])
                .dst_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .dst_offsets([
                    vk::Offset3D { x: 0, y: 0, z: 0 },
                    vk::Offset3D {
                        x: width,
                        y: height,
                        z: 1,
                    },
                ]);
            // SAFETY: 転送元・転送先ともに適切なレイアウトかつ範囲内。
            unsafe {
                device.cmd_blit_image(
                    cmd,
                    src.image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    dst_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    std::slice::from_ref(&blit),
                    vk::Filter::NEAREST,
                );
            }
            transition_image_layout(
                device,
                cmd,
                src.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::GENERAL,
                vk::AccessFlags::TRANSFER_READ,
                vk::AccessFlags::MEMORY_WRITE,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::ALL_COMMANDS,
                1,
            );
            transition_image_layout(
                device,
                cmd,
                dst_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::COLOR_ATTACHMENT_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                1,
            );
        })
    }

    /// WebGPU と外部メモリ（Opaque FD）を共有するための Vulkan 画像を作成・エクスポートする。
    pub(super) fn create_exportable_opaque_image(
        &self,
        width: u32,
        height: u32,
        array_layers: u32,
        color_format: WebGpuTextureFormat,
        texture_usage: u32,
    ) -> Result<(ExportedOpaqueImage, i32), Error> {
        let external_memory_fd_fn = self.external_memory_fd_fn.as_ref().ok_or_else(|| {
            Error::BackendSpecific("VK_KHR_external_memory_fd が無い".into())
        })?;
        let vk_format = match color_format {
            WebGpuTextureFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
            WebGpuTextureFormat::Rgba8UnormSrgb => vk::Format::R8G8B8A8_SRGB,
            WebGpuTextureFormat::Bgra8Unorm => vk::Format::B8G8R8A8_UNORM,
            WebGpuTextureFormat::Bgra8UnormSrgb => vk::Format::B8G8R8A8_SRGB,
        };

        // `wgpu_thread::import_xr_external_texture` と完全に同じ Usage ビットを立てる。
        let mut vk_usage =
            vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::COLOR_ATTACHMENT;
        if (texture_usage & 0x02) != 0 {
            vk_usage |= vk::ImageUsageFlags::TRANSFER_DST;
        }
        if (texture_usage & 0x04) != 0 {
            vk_usage |= vk::ImageUsageFlags::SAMPLED;
        }
        if (texture_usage & 0x08) != 0 {
            vk_usage |= vk::ImageUsageFlags::STORAGE;
        }

        let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(array_layers)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk_usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_image_info);

        // SAFETY: `self.device` は有効であり、`VK_KHR_external_memory_fd` が有効。
        let image = unsafe { self.device.create_image(&image_info, None) }.map_err(|e| {
            Error::BackendSpecific(format!("vkCreateImage(ExportOpaqueFD) 失敗: {e:?}"))
        })?;

        // SAFETY: `image` は直前に作成した有効なハンドル。
        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let Some(mem_type_index) = find_memory_type(
            &self.mem_props,
            reqs.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|| {
            find_memory_type(&self.mem_props, reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
        }) else {
            // SAFETY: 確保失敗時の片付け。
            unsafe { self.device.destroy_image(image, None) };
            return Err(Error::BackendSpecific(String::from(
                "ExportOpaqueFD に適合する Vulkan メモリ型が無い",
            )));
        };

        let mut export_alloc = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type_index)
            .push_next(&mut export_alloc)
            .push_next(&mut dedicated);

        // SAFETY: `alloc_info` は `reqs` と `image` に従う妥当な値。
        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(e) => {
                // SAFETY: 確保失敗時の片付け。
                unsafe { self.device.destroy_image(image, None) };
                return Err(Error::BackendSpecific(format!(
                    "vkAllocateMemory(ExportOpaqueFD) 失敗: {e:?}"
                )));
            },
        };

        // SAFETY: `image` と `memory` は互換で未バインド。
        if let Err(e) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            // SAFETY: バインド失敗時の片付け。
            unsafe {
                self.device.free_memory(memory, None);
                self.device.destroy_image(image, None);
            }
            return Err(Error::BackendSpecific(format!(
                "vkBindImageMemory(ExportOpaqueFD) 失敗: {e:?}"
            )));
        }

        let fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        // SAFETY: `memory` は `OPAQUE_FD` エクスポート可能として確保済み。
        let fd = match unsafe { external_memory_fd_fn.get_memory_fd(&fd_info) } {
            Ok(fd) => fd,
            Err(e) => {
                // SAFETY: FD 取得失敗時の片付け。
                unsafe {
                    self.device.free_memory(memory, None);
                    self.device.destroy_image(image, None);
                }
                return Err(Error::BackendSpecific(format!(
                    "vkGetMemoryFdKHR 失敗: {e:?}"
                )));
            },
        };

        info!(
            "[xr-shell] ExportOpaqueFD 画像を作成 ({width}x{height}x{array_layers}, format={}, size={})",
            vk_format.as_raw(),
            reqs.size
        );
        Ok((
            ExportedOpaqueImage {
                image,
                memory,
                width,
                height,
                array_layers,
                format: vk_format,
                allocation_size: reqs.size,
                memory_type_bits: reqs.memory_type_bits,
            },
            fd,
        ))
    }

    /// WebGPU レイヤー（`2d-array` または左右連結 `2d`）を OpenXR スワップチェーンへ転送する（Y 反転なし）。
    pub(super) fn copy_webgpu_layer_to_swapchain(
        &mut self,
        src: &ExportedOpaqueImage,
        swapchain_image: u64,
        swapchain_format: vk::Format,
        left_extent: (u32, u32),
        right_extent: (u32, u32),
    ) -> Result<(), String> {
        let dst_image = vk::Image::from_raw(swapchain_image);
        self.submit_and_wait(|device, cmd| {
            // wgpu 側の `SyncXrLayer` が `TRANSFER_SRC_OPTIMAL` へ遷移済みのため、
            // 内容を破棄する `UNDEFINED` ではなく `TRANSFER_SRC_OPTIMAL` 同士のメモリバリアを張る。
            transition_image_layout(
                device,
                cmd,
                src.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_READ,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                src.array_layers,
            );
            transition_image_layout(
                device,
                cmd,
                dst_image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                1,
            );

            let (left_w, left_h) = left_extent;
            let (right_w, right_h) = right_extent;

            if src.array_layers >= 2 {
                let exact_match = src.format == swapchain_format
                    && src.width == left_w
                    && src.height == left_h
                    && src.width == right_w
                    && src.height == right_h;
                if exact_match {
                    let regions = [
                        vk::ImageCopy::default()
                            .src_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .src_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                            .dst_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .dst_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                            .extent(vk::Extent3D {
                                width: left_w,
                                height: left_h,
                                depth: 1,
                            }),
                        vk::ImageCopy::default()
                            .src_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 1,
                                layer_count: 1,
                            })
                            .src_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                            .dst_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .dst_offset(vk::Offset3D {
                                x: left_w as i32,
                                y: 0,
                                z: 0,
                            })
                            .extent(vk::Extent3D {
                                width: right_w,
                                height: right_h,
                                depth: 1,
                            }),
                    ];
                    // SAFETY: 転送元・転送先ともに適切なレイアウトかつ範囲内。
                    unsafe {
                        device.cmd_copy_image(
                            cmd,
                            src.image,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            dst_image,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            &regions,
                        );
                    }
                } else {
                    let blits = [
                        vk::ImageBlit::default()
                            .src_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .src_offsets([
                                vk::Offset3D { x: 0, y: 0, z: 0 },
                                vk::Offset3D {
                                    x: src.width as i32,
                                    y: src.height as i32,
                                    z: 1,
                                },
                            ])
                            .dst_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .dst_offsets([
                                vk::Offset3D { x: 0, y: 0, z: 0 },
                                vk::Offset3D {
                                    x: left_w as i32,
                                    y: left_h as i32,
                                    z: 1,
                                },
                            ]),
                        vk::ImageBlit::default()
                            .src_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 1,
                                layer_count: 1,
                            })
                            .src_offsets([
                                vk::Offset3D { x: 0, y: 0, z: 0 },
                                vk::Offset3D {
                                    x: src.width as i32,
                                    y: src.height as i32,
                                    z: 1,
                                },
                            ])
                            .dst_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .dst_offsets([
                                vk::Offset3D {
                                    x: left_w as i32,
                                    y: 0,
                                    z: 0,
                                },
                                vk::Offset3D {
                                    x: (left_w + right_w) as i32,
                                    y: right_h as i32,
                                    z: 1,
                                },
                            ]),
                    ];
                    // SAFETY: 転送元・転送先ともに適切なレイアウトかつ範囲内。
                    unsafe {
                        device.cmd_blit_image(
                            cmd,
                            src.image,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            dst_image,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            &blits,
                            vk::Filter::LINEAR,
                        );
                    }
                }
            } else {
                let half_w = (src.width / 2).max(1);
                let exact_match = src.format == swapchain_format
                    && half_w == left_w
                    && src.height == left_h
                    && (src.width - half_w) == right_w
                    && src.height == right_h;
                if exact_match {
                    let region = vk::ImageCopy::default()
                        .src_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .src_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                        .dst_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .dst_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                        .extent(vk::Extent3D {
                            width: src.width,
                            height: src.height,
                            depth: 1,
                        });
                    // SAFETY: 転送元・転送先ともに適切なレイアウトかつ範囲内。
                    unsafe {
                        device.cmd_copy_image(
                            cmd,
                            src.image,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            dst_image,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            std::slice::from_ref(&region),
                        );
                    }
                } else {
                    let blits = [
                        vk::ImageBlit::default()
                            .src_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .src_offsets([
                                vk::Offset3D { x: 0, y: 0, z: 0 },
                                vk::Offset3D {
                                    x: half_w as i32,
                                    y: src.height as i32,
                                    z: 1,
                                },
                            ])
                            .dst_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .dst_offsets([
                                vk::Offset3D { x: 0, y: 0, z: 0 },
                                vk::Offset3D {
                                    x: left_w as i32,
                                    y: left_h as i32,
                                    z: 1,
                                },
                            ]),
                        vk::ImageBlit::default()
                            .src_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .src_offsets([
                                vk::Offset3D {
                                    x: half_w as i32,
                                    y: 0,
                                    z: 0,
                                },
                                vk::Offset3D {
                                    x: src.width as i32,
                                    y: src.height as i32,
                                    z: 1,
                                },
                            ])
                            .dst_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .dst_offsets([
                                vk::Offset3D {
                                    x: left_w as i32,
                                    y: 0,
                                    z: 0,
                                },
                                vk::Offset3D {
                                    x: (left_w + right_w) as i32,
                                    y: right_h as i32,
                                    z: 1,
                                },
                            ]),
                    ];
                    // SAFETY: 転送元・転送先ともに適切なレイアウトかつ範囲内。
                    unsafe {
                        device.cmd_blit_image(
                            cmd,
                            src.image,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            dst_image,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            &blits,
                            vk::Filter::LINEAR,
                        );
                    }
                }
            }

            transition_image_layout(
                device,
                cmd,
                dst_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::COLOR_ATTACHMENT_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                1,
            );
        })
    }

    /// 診断用: スワップチェーン画像の指定 3 座標を読み戻す（常に RGBA 順で返す）。
    pub(super) fn readback_three_pixels(
        &mut self,
        swapchain_image: u64,
        format: vk::Format,
        points: [(i32, i32); 3],
    ) -> Result<[[u8; 4]; 3], String> {
        self.ensure_readback(16)?;
        let readback_buf = self.readback.as_ref().expect("直上で確保済み").buffer;
        let image = vk::Image::from_raw(swapchain_image);

        self.submit_and_wait(|device, cmd| {
            transition_image_layout(
                device,
                cmd,
                image,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::TRANSFER_READ,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER,
                1,
            );
            let regions: [vk::BufferImageCopy; 3] = std::array::from_fn(|i| {
                vk::BufferImageCopy::default()
                    .buffer_offset((i * 4) as vk::DeviceSize)
                    .buffer_row_length(0)
                    .buffer_image_height(0)
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_offset(vk::Offset3D {
                        x: points[i].0,
                        y: points[i].1,
                        z: 0,
                    })
                    .image_extent(vk::Extent3D {
                        width: 1,
                        height: 1,
                        depth: 1,
                    })
            });
            // SAFETY: `readback_buf` は 16 バイト確保済みで `TRANSFER_DST`。
            unsafe {
                device.cmd_copy_image_to_buffer(
                    cmd,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    readback_buf,
                    &regions,
                );
            }
            transition_image_layout(
                device,
                cmd,
                image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::AccessFlags::TRANSFER_READ,
                vk::AccessFlags::COLOR_ATTACHMENT_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                1,
            );
        })?;

        let readback = self.readback.as_ref().expect("直上で確保済み");
        let mut out = [[0u8; 4]; 3];
        // SAFETY: `readback.mapped` は 16 バイト以上の `HOST_COHERENT` 領域で GPU 完了済み。
        unsafe {
            let bytes = std::slice::from_raw_parts(readback.mapped, 12);
            for (i, dst) in out.iter_mut().enumerate() {
                let off = i * 4;
                if is_bgra_format(format) {
                    *dst = [bytes[off + 2], bytes[off + 1], bytes[off], bytes[off + 3]];
                } else {
                    *dst = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
                }
            }
        }
        Ok(out)
    }

    /// 1 本のワンショットコマンドバッファを記録・投入し、Fence で GPU 完了まで待機する。
    pub(super) fn submit_and_wait(
        &self,
        record: impl FnOnce(&ash::Device, vk::CommandBuffer),
    ) -> Result<(), String> {
        // SAFETY: 単一スレッド上での逐次利用であり、直前フレームの待機は完了している。
        unsafe {
            self.device
                .reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                .map_err(|e| format!("vkResetCommandBuffer 失敗: {e:?}"))?;
            let begin_info = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device
                .begin_command_buffer(self.command_buffer, &begin_info)
                .map_err(|e| format!("vkBeginCommandBuffer 失敗: {e:?}"))?;
            record(&self.device, self.command_buffer);
            self.device
                .end_command_buffer(self.command_buffer)
                .map_err(|e| format!("vkEndCommandBuffer 失敗: {e:?}"))?;

            let cmd_bufs = [self.command_buffer];
            let submit_info = vk::SubmitInfo::default().command_buffers(&cmd_bufs);
            self.device
                .queue_submit(self.queue, std::slice::from_ref(&submit_info), self.fence)
                .map_err(|e| format!("vkQueueSubmit 失敗: {e:?}"))?;
            self.device
                .wait_for_fences(std::slice::from_ref(&self.fence), true, u64::MAX)
                .map_err(|e| format!("vkWaitForFences 失敗: {e:?}"))?;
            self.device
                .reset_fences(std::slice::from_ref(&self.fence))
                .map_err(|e| format!("vkResetFences 失敗: {e:?}"))?;
        }
        Ok(())
    }

    fn ensure_staging(&mut self, required: vk::DeviceSize) -> Result<(), String> {
        let needs_alloc = self
            .staging
            .as_ref()
            .is_none_or(|buf| buf.size < required);
        if needs_alloc {
            if let Some(old) = self.staging.take() {
                old.destroy(&self.device);
            }
            self.staging = Some(HostBuffer::new(
                &self.device,
                &self.mem_props,
                required,
                vk::BufferUsageFlags::TRANSFER_SRC,
            )?);
        }
        Ok(())
    }

    fn ensure_readback(&mut self, required: vk::DeviceSize) -> Result<(), String> {
        let needs_alloc = self
            .readback
            .as_ref()
            .is_none_or(|buf| buf.size < required);
        if needs_alloc {
            if let Some(old) = self.readback.take() {
                old.destroy(&self.device);
            }
            self.readback = Some(HostBuffer::new(
                &self.device,
                &self.mem_props,
                required,
                vk::BufferUsageFlags::TRANSFER_DST,
            )?);
        }
        Ok(())
    }
}

impl Drop for VulkanContext {
    fn drop(&mut self) {
        // SAFETY: OpenXR セッション破棄後に呼ばれ、実行中 GPU 作業を待機してから解放する。
        unsafe {
            let _ = self.device.device_wait_idle();
            if let Some(buf) = self.staging.take() {
                buf.destroy(&self.device);
            }
            if let Some(buf) = self.readback.take() {
                buf.destroy(&self.device);
            }
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

fn query_device_uuid(instance: &ash::Instance, physical_device: vk::PhysicalDevice) -> [u8; 16] {
    let mut id_props = vk::PhysicalDeviceIDProperties::default();
    let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
    // SAFETY: Vulkan 1.1+ でコア化された `vkGetPhysicalDeviceProperties2` に有効な出力先を渡す。
    unsafe {
        instance.get_physical_device_properties2(physical_device, &mut props2);
    }
    id_props.device_uuid
}

fn find_memory_type(
    props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..props.memory_type_count).find(|&i| {
        let supported = (type_bits & (1u32 << i)) != 0;
        let has_flags = props.memory_types[i as usize]
            .property_flags
            .contains(required);
        supported && has_flags
    })
}

#[expect(clippy::too_many_arguments)]
pub(super) fn transition_image_layout(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_access_mask: vk::AccessFlags,
    dst_access_mask: vk::AccessFlags,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
    layer_count: u32,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_access_mask(src_access_mask)
        .dst_access_mask(dst_access_mask)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count,
        });
    // SAFETY: 呼び出し元のコマンドバッファが記録中であり、`image` とバリア引数は有効。
    unsafe {
        device.cmd_pipeline_barrier(
            cmd,
            src_stage,
            dst_stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            std::slice::from_ref(&barrier),
        );
    }
}

fn is_bgra_format(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
    )
}

fn is_srgb_format(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_SRGB
    )
}

fn drm_fourcc_to_vk_format(fourcc: i32, srgb: bool) -> Result<vk::Format, Error> {
    match fourcc {
        f if f == DRM_FORMAT_ABGR8888 || f == DRM_FORMAT_XBGR8888 => Ok(if srgb {
            vk::Format::R8G8B8A8_SRGB
        } else {
            vk::Format::R8G8B8A8_UNORM
        }),
        f if f == DRM_FORMAT_ARGB8888 || f == DRM_FORMAT_XRGB8888 => Ok(if srgb {
            vk::Format::B8G8R8A8_SRGB
        } else {
            vk::Format::B8G8R8A8_UNORM
        }),
        other => Err(Error::BackendSpecific(format!(
            "未対応の DMA-BUF fourcc: 0x{other:x}"
        ))),
    }
}
