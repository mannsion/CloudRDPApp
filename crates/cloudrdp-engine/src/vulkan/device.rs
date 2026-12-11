//! Vulkan 1.3/1.4 instance, GPU enumeration, and device/queue creation.

use std::ffi::{CStr, CString};

use ash::vk;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VulkanError {
    #[error("failed to load libvulkan: {0}")]
    Load(#[from] ash::LoadingError),
    #[error("Vulkan call failed: {0}")]
    Vk(#[from] vk::Result),
    #[error("no suitable Vulkan GPU found")]
    NoDevice,
    #[error("{0}")]
    Message(String),
}

/// Summary of a discovered Vulkan physical device and its RDP-relevant features.
#[derive(Debug, Clone)]
pub struct GpuInfo {
    pub index: usize,
    pub name: String,
    pub device_type: vk::PhysicalDeviceType,
    pub api_version: u32,
    pub graphics_queue_family: u32,
    pub video_decode_queue_family: Option<u32>,
    pub has_video_decode_h264: bool,
    pub has_video_decode_h265: bool,
    pub has_video_decode_av1: bool,
    pub has_incremental_present: bool,
    pub has_external_memory_fd: bool,
    pub has_swapchain: bool,
}

impl GpuInfo {
    pub fn api_version_string(&self) -> String {
        format!(
            "{}.{}.{}",
            vk::api_version_major(self.api_version),
            vk::api_version_minor(self.api_version),
            vk::api_version_patch(self.api_version)
        )
    }

    pub fn type_label(&self) -> &'static str {
        match self.device_type {
            vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated",
            vk::PhysicalDeviceType::DISCRETE_GPU => "discrete",
            vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual",
            vk::PhysicalDeviceType::CPU => "software",
            _ => "other",
        }
    }
}

/// Owned Vulkan instance + logical device + queues.
pub struct VulkanContext {
    pub entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical_device: vk::PhysicalDevice,
    pub info: GpuInfo,
    pub device: ash::Device,
    pub graphics_queue: vk::Queue,
    #[allow(dead_code)]
    pub video_decode_queue: Option<vk::Queue>,
    pub mem_props: vk::PhysicalDeviceMemoryProperties,
}

impl VulkanContext {
    /// Enumerate all Vulkan GPUs on the machine without creating a logical device.
    pub fn list_gpus(enable_wayland: bool) -> Result<Vec<GpuInfo>, VulkanError> {
        let entry = unsafe { ash::Entry::load()? };
        let instance = create_instance(&entry, enable_wayland)?;
        let gpus = enumerate_gpus(&instance)?;
        unsafe { instance.destroy_instance(None) };
        Ok(gpus)
    }

    /// Create a Vulkan 1.3+ context on the preferred (or explicitly chosen) GPU.
    ///
    /// When `wayland_surface_check` is true, enables `VK_KHR_surface` +
    /// `VK_KHR_wayland_surface` and `VK_KHR_swapchain` (plus `VK_KHR_incremental_present`
    /// when available).
    pub fn new(enable_wayland: bool, preferred_gpu: Option<usize>) -> Result<Self, VulkanError> {
        let entry = unsafe { ash::Entry::load()? };
        let instance = create_instance(&entry, enable_wayland)?;
        let physical_devices = unsafe { instance.enumerate_physical_devices()? };
        let gpus = enumerate_gpus(&instance)?;
        if gpus.is_empty() {
            unsafe { instance.destroy_instance(None) };
            return Err(VulkanError::NoDevice);
        }

        let env_gpu = std::env::var("CLOUDRDP_VULKAN_GPU").ok().and_then(|v| v.parse::<usize>().ok());
        let chosen = preferred_gpu.or(env_gpu).and_then(|idx| gpus.iter().find(|g| g.index == idx).cloned()).unwrap_or_else(|| {
            // Rank GPUs: prefer integrated/display GPU with H.264 video decode (avoids
            // cross-GPU DMA-BUF copies when the monitor is attached to the iGPU), then
            // discrete GPUs with H.264 decode, then anything with swapchain.
            let mut ranked = gpus.clone();
            ranked.sort_by_key(|g| {
                let hw_dec = if g.has_video_decode_h264 { 0 } else { 1 };
                let kind = match g.device_type {
                    vk::PhysicalDeviceType::INTEGRATED_GPU => 0,
                    vk::PhysicalDeviceType::DISCRETE_GPU => 1,
                    vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
                    _ => 3,
                };
                (hw_dec, kind, g.index)
            });
            ranked.remove(0)
        });

        let physical_device = physical_devices[chosen.index];
        let mem_props = unsafe { instance.get_physical_device_memory_properties(physical_device) };

        let mut queue_priorities = [1.0f32];
        let mut queue_infos = vec![
            vk::DeviceQueueCreateInfo::default()
                .queue_family_index(chosen.graphics_queue_family)
                .queue_priorities(&queue_priorities),
        ];
        if let Some(vid_family) = chosen.video_decode_queue_family
            && vid_family != chosen.graphics_queue_family
        {
            queue_infos.push(
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(vid_family)
                    .queue_priorities(&queue_priorities),
            );
        }

        let mut enabled_exts: Vec<*const i8> = Vec::new();
        if enable_wayland && chosen.has_swapchain {
            enabled_exts.push(ash::khr::swapchain::NAME.as_ptr());
            if chosen.has_incremental_present {
                enabled_exts.push(ash::khr::incremental_present::NAME.as_ptr());
            }
        }
        if chosen.has_video_decode_h264 && chosen.video_decode_queue_family.is_some() {
            enabled_exts.push(ash::khr::video_queue::NAME.as_ptr());
            enabled_exts.push(ash::khr::video_decode_queue::NAME.as_ptr());
            enabled_exts.push(ash::khr::video_decode_h264::NAME.as_ptr());
        }

        let mut sync2 = vk::PhysicalDeviceSynchronization2Features::default().synchronization2(true);
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_infos)
            .enabled_extension_names(&enabled_exts)
            .push_next(&mut sync2);

        let device = unsafe { instance.create_device(physical_device, &device_info, None)? };
        let graphics_queue = unsafe { device.get_device_queue(chosen.graphics_queue_family, 0) };
        let video_decode_queue = chosen
            .video_decode_queue_family
            .map(|fam| unsafe { device.get_device_queue(fam, 0) });

        // Silence unused mut warning on queue_priorities.
        let _ = &mut queue_priorities;

        Ok(Self {
            entry,
            instance,
            physical_device,
            info: chosen,
            device,
            graphics_queue,
            video_decode_queue,
            mem_props,
        })
    }

    /// Find a Vulkan memory type matching `type_bits` and `flags`.
    pub fn find_memory_type(
        &self,
        type_bits: u32,
        flags: vk::MemoryPropertyFlags,
    ) -> Result<u32, VulkanError> {
        for i in 0..self.mem_props.memory_type_count {
            let matches_type = (type_bits & (1u32 << i)) != 0;
            let props = self.mem_props.memory_types[i as usize].property_flags;
            if matches_type && props.contains(flags) {
                return Ok(i);
            }
        }
        Err(VulkanError::Message(format!("no Vulkan memory type with flags {flags:?}")))
    }
}

impl Drop for VulkanContext {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

fn create_instance(entry: &ash::Entry, enable_wayland: bool) -> Result<ash::Instance, VulkanError> {
    let app_name = CString::new("CloudRDPApp Engine").unwrap();
    let engine_name = CString::new("cloudrdp-engine").unwrap();
    let app_info = vk::ApplicationInfo::default()
        .application_name(&app_name)
        .application_version(vk::make_api_version(0, 0, 1, 0))
        .engine_name(&engine_name)
        .engine_version(vk::make_api_version(0, 0, 1, 0))
        .api_version(vk::API_VERSION_1_3);

    let mut exts: Vec<*const i8> = Vec::new();
    if enable_wayland {
        exts.push(ash::khr::surface::NAME.as_ptr());
        exts.push(ash::khr::wayland_surface::NAME.as_ptr());
    }

    let create_info = vk::InstanceCreateInfo::default()
        .application_info(&app_info)
        .enabled_extension_names(&exts);

    Ok(unsafe { entry.create_instance(&create_info, None)? })
}

fn enumerate_gpus(instance: &ash::Instance) -> Result<Vec<GpuInfo>, VulkanError> {
    let devices = unsafe { instance.enumerate_physical_devices()? };
    let mut out = Vec::with_capacity(devices.len());

    for (index, &pdev) in devices.iter().enumerate() {
        let props = unsafe { instance.get_physical_device_properties(pdev) };
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();

        let queues = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
        let graphics_queue_family = queues
            .iter()
            .position(|q| {
                q.queue_flags.contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
                    && q.queue_count > 0
            })
            .or_else(|| {
                queues
                    .iter()
                    .position(|q| q.queue_flags.contains(vk::QueueFlags::COMPUTE) && q.queue_count > 0)
            });
        let Some(graphics_queue_family) = graphics_queue_family else {
            continue;
        };

        let video_decode_queue_family = queues
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::VIDEO_DECODE_KHR) && q.queue_count > 0)
            .map(|i| i as u32);

        let exts = unsafe { instance.enumerate_device_extension_properties(pdev)? };
        let has_ext = |target: &CStr| -> bool {
            exts.iter().any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) } == target)
        };

        out.push(GpuInfo {
            index,
            name,
            device_type: props.device_type,
            api_version: props.api_version,
            graphics_queue_family: graphics_queue_family as u32,
            video_decode_queue_family,
            has_video_decode_h264: has_ext(ash::khr::video_queue::NAME)
                && has_ext(ash::khr::video_decode_queue::NAME)
                && has_ext(ash::khr::video_decode_h264::NAME),
            has_video_decode_h265: has_ext(ash::khr::video_decode_h265::NAME),
            has_video_decode_av1: has_ext(ash::khr::video_decode_av1::NAME),
            has_incremental_present: has_ext(ash::khr::incremental_present::NAME),
            has_external_memory_fd: has_ext(ash::khr::external_memory_fd::NAME),
            has_swapchain: has_ext(ash::khr::swapchain::NAME),
        });
    }

    Ok(out)
}
