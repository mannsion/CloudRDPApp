//! Native `VK_KHR_wayland_surface` + `VK_KHR_swapchain` presenter with
//! `MAILBOX` / `IMMEDIATE` low-latency pacing and `VK_KHR_incremental_present` damage rects.

use std::ffi::c_void;

use ash::vk;

use super::compositor::{DirtyRect, GpuImage, transition_image};
use super::device::{VulkanContext, VulkanError};

pub struct WaylandSwapchain {
    surface_fn: ash::khr::surface::Instance,
    swapchain_fn: ash::khr::swapchain::Device,
    pub surface: vk::SurfaceKHR,
    pub swapchain: vk::SwapchainKHR,
    pub format: vk::Format,
    pub extent: vk::Extent2D,
    pub present_mode: vk::PresentModeKHR,
    pub images: Vec<vk::Image>,
    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    img_available: vk::Semaphore,
    render_finished: vk::Semaphore,
    in_flight: vk::Fence,
    has_incremental_present: bool,
    low_latency: bool,
}

impl WaylandSwapchain {
    pub fn new(
        ctx: &VulkanContext,
        wl_display: *mut c_void,
        wl_surface: *mut c_void,
        width: u32,
        height: u32,
        low_latency: bool,
    ) -> Result<Self, VulkanError> {
        let wl_surface_fn = ash::khr::wayland_surface::Instance::new(&ctx.entry, &ctx.instance);
        let surface_fn = ash::khr::surface::Instance::new(&ctx.entry, &ctx.instance);
        let swapchain_fn = ash::khr::swapchain::Device::new(&ctx.instance, &ctx.device);

        let create_info = vk::WaylandSurfaceCreateInfoKHR::default()
            .display(wl_display)
            .surface(wl_surface);
        let surface = unsafe { wl_surface_fn.create_wayland_surface(&create_info, None)? };

        let supported = unsafe {
            surface_fn.get_physical_device_surface_support(
                ctx.physical_device,
                ctx.info.graphics_queue_family,
                surface,
            )?
        };
        if !supported {
            unsafe { surface_fn.destroy_surface(surface, None) };
            return Err(VulkanError::Message("GPU queue does not support Wayland presentation".into()));
        }

        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(ctx.info.graphics_queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let cmd_pool = unsafe { ctx.device.create_command_pool(&pool_info, None)? };
        let cmd_buf = unsafe {
            ctx.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?
        }[0];
        let img_available = unsafe { ctx.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)? };
        let render_finished =
            unsafe { ctx.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)? };
        let in_flight = unsafe {
            ctx.device.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            )?
        };

        let mut this = Self {
            surface_fn,
            swapchain_fn,
            surface,
            swapchain: vk::SwapchainKHR::null(),
            format: vk::Format::B8G8R8A8_UNORM,
            extent: vk::Extent2D { width: width.max(1), height: height.max(1) },
            present_mode: vk::PresentModeKHR::FIFO,
            images: Vec::new(),
            cmd_pool,
            cmd_buf,
            img_available,
            render_finished,
            in_flight,
            has_incremental_present: ctx.info.has_incremental_present,
            low_latency,
        };
        this.recreate(ctx, width, height)?;
        Ok(this)
    }

    pub fn recreate(&mut self, ctx: &VulkanContext, width: u32, height: u32) -> Result<(), VulkanError> {
        unsafe { ctx.device.device_wait_idle()? };

        let caps = unsafe {
            self.surface_fn
                .get_physical_device_surface_capabilities(ctx.physical_device, self.surface)?
        };
        let formats = unsafe {
            self.surface_fn
                .get_physical_device_surface_formats(ctx.physical_device, self.surface)?
        };
        let modes = unsafe {
            self.surface_fn
                .get_physical_device_surface_present_modes(ctx.physical_device, self.surface)?
        };

        let chosen_fmt = formats
            .iter()
            .copied()
            .find(|f| f.format == vk::Format::B8G8R8A8_UNORM)
            .or_else(|| formats.iter().copied().find(|f| f.format == vk::Format::R8G8B8A8_UNORM))
            .unwrap_or(formats[0]);

        // MAILBOX gives tear-free, unthrottled latest-frame presentation on Wayland!
        let present_mode = if self.low_latency {
            if modes.contains(&vk::PresentModeKHR::MAILBOX) {
                vk::PresentModeKHR::MAILBOX
            } else if modes.contains(&vk::PresentModeKHR::IMMEDIATE) {
                vk::PresentModeKHR::IMMEDIATE
            } else {
                vk::PresentModeKHR::FIFO
            }
        } else if modes.contains(&vk::PresentModeKHR::MAILBOX) {
            vk::PresentModeKHR::MAILBOX
        } else {
            vk::PresentModeKHR::FIFO
        };

        let extent = if caps.current_extent.width != u32::MAX && caps.current_extent.width > 0 {
            caps.current_extent
        } else {
            vk::Extent2D {
                width: width.clamp(caps.min_image_extent.width.max(1), caps.max_image_extent.width.max(1)),
                height: height.clamp(caps.min_image_extent.height.max(1), caps.max_image_extent.height.max(1)),
            }
        };

        let min_images = (caps.min_image_count + 1).max(3);
        let image_count = if caps.max_image_count > 0 {
            min_images.min(caps.max_image_count)
        } else {
            min_images
        };

        let old = self.swapchain;
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface)
            .min_image_count(image_count)
            .image_format(chosen_fmt.format)
            .image_color_space(chosen_fmt.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(present_mode)
            .clipped(true)
            .old_swapchain(old);

        let swapchain = unsafe { self.swapchain_fn.create_swapchain(&info, None)? };
        if old != vk::SwapchainKHR::null() {
            unsafe { self.swapchain_fn.destroy_swapchain(old, None) };
        }
        let images = unsafe { self.swapchain_fn.get_swapchain_images(swapchain)? };

        self.swapchain = swapchain;
        self.format = chosen_fmt.format;
        self.extent = extent;
        self.present_mode = present_mode;
        self.images = images;
        tracing::info!(
            "Vulkan Wayland swapchain ready: {}x{} ({:?}, {:?}, {} images, incremental_present={})",
            extent.width,
            extent.height,
            chosen_fmt.format,
            present_mode,
            self.images.len(),
            self.has_incremental_present,
        );
        Ok(())
    }

    /// Blit `src` onto the next swapchain image and present with optional damage rects.
    /// Returns `Ok(true)` if the swapchain should be recreated (out-of-date/suboptimal).
    pub fn present(
        &mut self,
        ctx: &VulkanContext,
        src: &GpuImage,
        damage_rects: &[DirtyRect],
    ) -> Result<bool, VulkanError> {
        unsafe {
            ctx.device.wait_for_fences(&[self.in_flight], true, u64::MAX)?;
        }
        let acquired = unsafe {
            self.swapchain_fn.acquire_next_image(
                self.swapchain,
                100_000_000, // 100 ms timeout so we stay responsive to Wayland events
                self.img_available,
                vk::Fence::null(),
            )
        };
        let (img_idx, suboptimal) = match acquired {
            Ok(pair) => pair,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => return Ok(true),
            Err(vk::Result::TIMEOUT | vk::Result::NOT_READY) => return Ok(false),
            Err(e) => return Err(VulkanError::Vk(e)),
        };

        let dst_img = self.images[img_idx as usize];
        let cmd = self.cmd_buf;
        unsafe {
            ctx.device.reset_fences(&[self.in_flight])?;
            ctx.device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            ctx.device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            transition_image(
                &ctx.device,
                cmd,
                dst_img,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
            );

            if src.width == self.extent.width
                && src.height == self.extent.height
                && src.format == self.format
            {
                // Exact 1:1 native pixel copy — zero filtering, zero resampling!
                let copy = vk::ImageCopy {
                    src_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    src_offset: vk::Offset3D::default(),
                    dst_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    dst_offset: vk::Offset3D::default(),
                    extent: vk::Extent3D {
                        width: self.extent.width,
                        height: self.extent.height,
                        depth: 1,
                    },
                };
                ctx.device.cmd_copy_image(
                    cmd,
                    src.image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    dst_img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[copy],
                );
            } else {
                let blit = vk::ImageBlit {
                    src_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    src_offsets: [
                        vk::Offset3D { x: 0, y: 0, z: 0 },
                        vk::Offset3D { x: src.width as i32, y: src.height as i32, z: 1 },
                    ],
                    dst_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    dst_offsets: [
                        vk::Offset3D { x: 0, y: 0, z: 0 },
                        vk::Offset3D {
                            x: self.extent.width as i32,
                            y: self.extent.height as i32,
                            z: 1,
                        },
                    ],
                };
                ctx.device.cmd_blit_image(
                    cmd,
                    src.image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    dst_img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[blit],
                    vk::Filter::LINEAR,
                );
            }

            transition_image(
                &ctx.device,
                cmd,
                dst_img,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::PRESENT_SRC_KHR,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::empty(),
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            );

            ctx.device.end_command_buffer(cmd)?;

            let wait_stages = [vk::PipelineStageFlags::TRANSFER];
            let submit = vk::SubmitInfo::default()
                .wait_semaphores(std::slice::from_ref(&self.img_available))
                .wait_dst_stage_mask(&wait_stages)
                .command_buffers(std::slice::from_ref(&cmd))
                .signal_semaphores(std::slice::from_ref(&self.render_finished));
            ctx.device.queue_submit(ctx.graphics_queue, &[submit], self.in_flight)?;
        }

        // Convert surface damage rects into `VK_KHR_incremental_present` regions when 1:1.
        let mut vk_rects: Vec<vk::RectLayerKHR> = Vec::new();
        if self.has_incremental_present
            && src.width == self.extent.width
            && src.height == self.extent.height
            && !damage_rects.is_empty()
        {
            for &r in damage_rects {
                let left = r.left.min(self.extent.width);
                let top = r.top.min(self.extent.height);
                let right = r.right.min(self.extent.width);
                let bottom = r.bottom.min(self.extent.height);
                if right > left && bottom > top {
                    vk_rects.push(vk::RectLayerKHR {
                        offset: vk::Offset2D { x: left as i32, y: top as i32 },
                        extent: vk::Extent2D { width: right - left, height: bottom - top },
                        layer: 0,
                    });
                }
            }
        }

        let region = vk::PresentRegionKHR::default().rectangles(&vk_rects);
        let mut present_regions =
            vk::PresentRegionsKHR::default().regions(std::slice::from_ref(&region));

        let mut present_info = vk::PresentInfoKHR::default()
            .wait_semaphores(std::slice::from_ref(&self.render_finished))
            .swapchains(std::slice::from_ref(&self.swapchain))
            .image_indices(std::slice::from_ref(&img_idx));
        if !vk_rects.is_empty() {
            present_info = present_info.push_next(&mut present_regions);
        }

        let present_res = unsafe { self.swapchain_fn.queue_present(ctx.graphics_queue, &present_info) };
        match present_res {
            Ok(sub) => Ok(suboptimal || sub),
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Ok(true),
            Err(e) => Err(VulkanError::Vk(e)),
        }
    }

    pub fn destroy(self, device: &ash::Device) {
        unsafe {
            let _ = device.device_wait_idle();
            device.destroy_fence(self.in_flight, None);
            device.destroy_semaphore(self.render_finished, None);
            device.destroy_semaphore(self.img_available, None);
            device.destroy_command_pool(self.cmd_pool, None);
            if self.swapchain != vk::SwapchainKHR::null() {
                self.swapchain_fn.destroy_swapchain(self.swapchain, None);
            }
            self.surface_fn.destroy_surface(self.surface, None);
        }
    }
}
