//! Vulkan Video (`VK_KHR_video_decode_h264`) capability query, hardware decode session,
//! and zero-copy NV12 (`PLANE_0` / `PLANE_1`) decode into GPU `VkImage`s.

#![allow(dead_code)]

use ash::vk;
use ash::vk::native as std_video;

use super::device::{VulkanContext, VulkanError};
use crate::h264::{self, NalUnitType, ParsedPps, ParsedSps};

/// Probed hardware H.264 decode capabilities for a Vulkan GPU.
#[derive(Debug, Clone)]
pub struct H264DecodeCaps {
    pub max_coded_extent: vk::Extent2D,
    pub min_coded_extent: vk::Extent2D,
    pub max_dpb_slots: u32,
    pub max_active_reference_pictures: u32,
    pub min_bitstream_buffer_offset_alignment: u64,
    pub min_bitstream_buffer_size_alignment: u64,
    pub cap_flags: vk::VideoCapabilityFlagsKHR,
    pub decode_flags: vk::VideoDecodeCapabilityFlagsKHR,
    pub distinct_output_required: bool,
    pub output_formats: Vec<vk::Format>,
}

/// Probe `VK_KHR_video_decode_h264` capabilities on the active physical device.
pub fn query_h264_decode_caps(ctx: &VulkanContext) -> Result<Option<H264DecodeCaps>, VulkanError> {
    if !ctx.info.has_video_decode_h264 || ctx.info.video_decode_queue_family.is_none() {
        return Ok(None);
    }

    let video_queue_fn = ash::khr::video_queue::Instance::new(&ctx.entry, &ctx.instance);

    let mut h264_profile = vk::VideoDecodeH264ProfileInfoKHR::default()
        .std_profile_idc(std_video::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH)
        .picture_layout(vk::VideoDecodeH264PictureLayoutFlagsKHR::PROGRESSIVE);

    let profile = vk::VideoProfileInfoKHR::default()
        .video_codec_operation(vk::VideoCodecOperationFlagsKHR::DECODE_H264)
        .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
        .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
        .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
        .push_next(&mut h264_profile);

    let mut h264_caps = vk::VideoDecodeH264CapabilitiesKHR::default();
    let mut decode_caps = vk::VideoDecodeCapabilitiesKHR::default();
    let mut caps = vk::VideoCapabilitiesKHR::default()
        .push_next(&mut decode_caps)
        .push_next(&mut h264_caps);

    let rc = unsafe {
        (video_queue_fn.fp().get_physical_device_video_capabilities_khr)(
            ctx.physical_device,
            &profile,
            &mut caps,
        )
        .result()
    };
    if let Err(err) = rc {
        tracing::warn!("VK_KHR_video_decode_h264 profile query unsupported: {err:?}");
        return Ok(None);
    }

    let mut profile_list =
        vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(&profile));
    let fmt_info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
        .image_usage(
            vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR
                | vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC,
        )
        .push_next(&mut profile_list);

    let mut fmt_count = 0u32;
    let output_formats = unsafe {
        let mut formats = Vec::new();
        if (video_queue_fn.fp().get_physical_device_video_format_properties_khr)(
            ctx.physical_device,
            &fmt_info,
            &mut fmt_count,
            std::ptr::null_mut(),
        )
        .result()
        .is_ok()
            && fmt_count > 0
        {
            let mut props = vec![vk::VideoFormatPropertiesKHR::default(); fmt_count as usize];
            if (video_queue_fn.fp().get_physical_device_video_format_properties_khr)(
                ctx.physical_device,
                &fmt_info,
                &mut fmt_count,
                props.as_mut_ptr(),
            )
            .result()
            .is_ok()
            {
                formats = props.into_iter().map(|p| p.format).collect();
            }
        }
        formats
    };

    let cap_flags = caps.flags;
    let max_coded_extent = caps.max_coded_extent;
    let min_coded_extent = caps.min_coded_extent;
    let max_dpb_slots = caps.max_dpb_slots;
    let max_active_reference_pictures = caps.max_active_reference_pictures;
    let min_bitstream_buffer_offset_alignment = caps.min_bitstream_buffer_offset_alignment;
    let min_bitstream_buffer_size_alignment = caps.min_bitstream_buffer_size_alignment;
    let decode_flags = decode_caps.flags;
    let distinct_output_required =
        !decode_flags.contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE);

    Ok(Some(H264DecodeCaps {
        max_coded_extent,
        min_coded_extent,
        max_dpb_slots,
        max_active_reference_pictures,
        min_bitstream_buffer_offset_alignment,
        min_bitstream_buffer_size_alignment,
        cap_flags,
        decode_flags,
        distinct_output_required,
        output_formats,
    }))
}

/// Decoded NV12 GPU frame exposing zero-copy `PLANE_0` (Y) and `PLANE_1` (UV) views
/// ready to bind directly into `avc444_compose.comp`.
pub struct DecodedNv12Image {
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub video_view: vk::ImageView,
    pub y_view: vk::ImageView,
    pub uv_view: vk::ImageView,
    pub extent: vk::Extent2D,
}

impl DecodedNv12Image {
    pub fn destroy(self, device: &ash::Device) {
        unsafe {
            device.destroy_image_view(self.uv_view, None);
            device.destroy_image_view(self.y_view, None);
            device.destroy_image_view(self.video_view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// Hardware H.264 decode session backed by `VK_KHR_video_decode_h264`.
pub struct H264VideoSession {
    video_queue_dev: ash::khr::video_queue::Device,
    video_decode_dev: ash::khr::video_decode_queue::Device,
    session: vk::VideoSessionKHR,
    session_mem: Vec<vk::DeviceMemory>,
    params: vk::VideoSessionParametersKHR,
    vid_cmd_pool: vk::CommandPool,
    vid_cmd_buf: vk::CommandBuffer,
    vid_fence: vk::Fence,
    bitstream_buf: vk::Buffer,
    bitstream_mem: vk::DeviceMemory,
    bitstream_mapped: *mut u8,
    bitstream_size: usize,
    pic_format: vk::Format,
    distinct_output_required: bool,
    size_alignment: u64,
    dpb_image: Option<DecodedNv12Image>,
    pub output: DecodedNv12Image,
    pub coded_extent: vk::Extent2D,
    session_initialized: bool,
}

impl H264VideoSession {
    /// Allocate a Vulkan Video H.264 decode session, bitstream staging buffer, and
    /// zero-copy NV12 output image with `PLANE_0` (`R8_UNORM`) and `PLANE_1` (`R8G8_UNORM`) views.
    pub fn new(
        ctx: &VulkanContext,
        caps: &H264DecodeCaps,
        coded_extent: vk::Extent2D,
        sps: Option<&ParsedSps>,
        pps: Option<&ParsedPps>,
    ) -> Result<Self, VulkanError> {
        let vid_family = ctx
            .info
            .video_decode_queue_family
            .ok_or_else(|| VulkanError::Message("no video decode queue family".into()))?;
        let video_queue_dev = ash::khr::video_queue::Device::new(&ctx.instance, &ctx.device);
        let video_decode_dev =
            ash::khr::video_decode_queue::Device::new(&ctx.instance, &ctx.device);

        let mut h264_profile = vk::VideoDecodeH264ProfileInfoKHR::default()
            .std_profile_idc(std_video::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH)
            .picture_layout(vk::VideoDecodeH264PictureLayoutFlagsKHR::PROGRESSIVE);

        let profile = vk::VideoProfileInfoKHR::default()
            .video_codec_operation(vk::VideoCodecOperationFlagsKHR::DECODE_H264)
            .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
            .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
            .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
            .push_next(&mut h264_profile);

        let pic_format = caps
            .output_formats
            .iter()
            .copied()
            .find(|&f| f == vk::Format::G8_B8R8_2PLANE_420_UNORM)
            .or_else(|| caps.output_formats.first().copied())
            .unwrap_or(vk::Format::G8_B8R8_2PLANE_420_UNORM);

        let std_header = vk::ExtensionProperties {
            extension_name: make_cstr_256(b"VK_STD_vulkan_video_codec_h264_decode"),
            spec_version: vk::make_api_version(0, 1, 0, 0),
        };

        let dpb_slots = caps.max_dpb_slots.clamp(1, 17);
        let active_refs = caps.max_active_reference_pictures.clamp(1, 16);

        let session_info = vk::VideoSessionCreateInfoKHR::default()
            .queue_family_index(vid_family)
            .video_profile(&profile)
            .picture_format(pic_format)
            .max_coded_extent(coded_extent)
            .reference_picture_format(pic_format)
            .max_dpb_slots(dpb_slots)
            .max_active_reference_pictures(active_refs)
            .std_header_version(&std_header);

        let mut session = vk::VideoSessionKHR::null();
        unsafe {
            (video_queue_dev.fp().create_video_session_khr)(
                ctx.device.handle(),
                &session_info,
                std::ptr::null(),
                &mut session,
            )
            .result()?;
        }

        let mut mem_count = 0u32;
        unsafe {
            (video_queue_dev.fp().get_video_session_memory_requirements_khr)(
                ctx.device.handle(),
                session,
                &mut mem_count,
                std::ptr::null_mut(),
            )
            .result()?;
        }
        let mut mem_reqs = vec![vk::VideoSessionMemoryRequirementsKHR::default(); mem_count as usize];
        if mem_count > 0 {
            unsafe {
                (video_queue_dev.fp().get_video_session_memory_requirements_khr)(
                    ctx.device.handle(),
                    session,
                    &mut mem_count,
                    mem_reqs.as_mut_ptr(),
                )
                .result()?;
            }
        }

        let mut session_mem = Vec::with_capacity(mem_reqs.len());
        let mut binds = Vec::with_capacity(mem_reqs.len());
        for req in &mem_reqs {
            let mem_type = ctx
                .find_memory_type(
                    req.memory_requirements.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )
                .or_else(|_| {
                    ctx.find_memory_type(
                        req.memory_requirements.memory_type_bits,
                        vk::MemoryPropertyFlags::empty(),
                    )
                })?;
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.memory_requirements.size)
                .memory_type_index(mem_type);
            let mem = unsafe { ctx.device.allocate_memory(&alloc, None)? };
            session_mem.push(mem);
            binds.push(
                vk::BindVideoSessionMemoryInfoKHR::default()
                    .memory_bind_index(req.memory_bind_index)
                    .memory(mem)
                    .memory_offset(0)
                    .memory_size(req.memory_requirements.size),
            );
        }
        if !binds.is_empty() {
            unsafe {
                (video_queue_dev.fp().bind_video_session_memory_khr)(
                    ctx.device.handle(),
                    session,
                    binds.len() as u32,
                    binds.as_ptr(),
                )
                .result()?;
            }
        }

        let vk_sps = sps.map(ParsedSps::to_vk);
        let vk_pps = pps.map(ParsedPps::to_vk);
        let sps_slice = vk_sps.as_slice();
        let pps_slice = vk_pps.as_slice();

        let h264_add = vk::VideoDecodeH264SessionParametersAddInfoKHR::default()
            .std_sp_ss(sps_slice)
            .std_pp_ss(pps_slice);
        let mut h264_params_info = vk::VideoDecodeH264SessionParametersCreateInfoKHR::default()
            .max_std_sps_count(32)
            .max_std_pps_count(256);
        if !sps_slice.is_empty() || !pps_slice.is_empty() {
            h264_params_info = h264_params_info.parameters_add_info(&h264_add);
        }

        let params_info = vk::VideoSessionParametersCreateInfoKHR::default()
            .video_session(session)
            .push_next(&mut h264_params_info);

        let mut params = vk::VideoSessionParametersKHR::null();
        unsafe {
            (video_queue_dev.fp().create_video_session_parameters_khr)(
                ctx.device.handle(),
                &params_info,
                std::ptr::null(),
                &mut params,
            )
            .result()?;
        }

        let vid_cmd_pool = unsafe {
            ctx.device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(vid_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?
        };
        let vid_cmd_buf = unsafe {
            ctx.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(vid_cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?
        }[0];
        let vid_fence = unsafe { ctx.device.create_fence(&vk::FenceCreateInfo::default(), None)? };

        let size_alignment = caps.min_bitstream_buffer_size_alignment.max(256);
        let bitstream_size = (256 * 1024usize).next_multiple_of(size_alignment as usize);
        let mut buf_profile_list =
            vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(&profile));
        let buf_info = vk::BufferCreateInfo::default()
            .size(bitstream_size as u64)
            .usage(vk::BufferUsageFlags::VIDEO_DECODE_SRC_KHR)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut buf_profile_list);
        let bitstream_buf = unsafe { ctx.device.create_buffer(&buf_info, None)? };
        let buf_reqs = unsafe { ctx.device.get_buffer_memory_requirements(bitstream_buf) };
        let buf_mem_type = ctx.find_memory_type(
            buf_reqs.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        let bitstream_mem = unsafe {
            ctx.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(buf_reqs.size)
                    .memory_type_index(buf_mem_type),
                None,
            )?
        };
        unsafe { ctx.device.bind_buffer_memory(bitstream_buf, bitstream_mem, 0)? };
        let bitstream_mapped = unsafe {
            ctx.device.map_memory(
                bitstream_mem,
                0,
                bitstream_size as u64,
                vk::MemoryMapFlags::empty(),
            )? as *mut u8
        };

        let out_usage = if caps.distinct_output_required {
            vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR | vk::ImageUsageFlags::SAMPLED
        } else {
            vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR
                | vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR
                | vk::ImageUsageFlags::SAMPLED
        };
        let output = create_nv12_video_image(ctx, &profile, pic_format, coded_extent, out_usage)?;
        let dpb_image = if caps.distinct_output_required {
            Some(create_nv12_video_image(
                ctx,
                &profile,
                pic_format,
                coded_extent,
                vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR,
            )?)
        } else {
            None
        };

        Ok(Self {
            video_queue_dev,
            video_decode_dev,
            session,
            session_mem,
            params,
            vid_cmd_pool,
            vid_cmd_buf,
            vid_fence,
            bitstream_buf,
            bitstream_mem,
            bitstream_mapped,
            bitstream_size,
            pic_format,
            distinct_output_required: caps.distinct_output_required,
            size_alignment,
            dpb_image,
            output,
            coded_extent,
            session_initialized: false,
        })
    }

    /// Decode an Annex-B H.264 IDR frame directly on the GPU's `VIDEO_DECODE_KHR` hardware
    /// queue into `self.output` (`SHADER_READ_ONLY_OPTIMAL`), ready for zero-copy shader sampling!
    pub fn decode_idr_frame(
        &mut self,
        ctx: &VulkanContext,
        annex_b: &[u8],
        sps: &ParsedSps,
        pps: &ParsedPps,
    ) -> Result<(), VulkanError> {
        let vid_queue = ctx
            .video_decode_queue
            .ok_or_else(|| VulkanError::Message("no video decode queue".into()))?;

        let nals = h264::split_annex_b(annex_b);
        let idr_nal = nals
            .iter()
            .find(|n| matches!(n.nal_type, NalUnitType::IdrSlice))
            .ok_or_else(|| VulkanError::Message("no IDR slice NAL found".into()))?;
        let slice_hdr = h264::parse_slice_header(idr_nal, sps)
            .ok_or_else(|| VulkanError::Message("failed to parse IDR slice header".into()))?;

        // Stage the slice NAL (including Annex-B start code) into the video bitstream buffer.
        let slice_bytes = &annex_b[idr_nal.start_code_offset..idr_nal.start_code_offset + idr_nal.total_len];
        let aligned_range = (slice_bytes.len() as u64).next_multiple_of(self.size_alignment);
        if aligned_range as usize > self.bitstream_size {
            return Err(VulkanError::Message("slice exceeds bitstream buffer".into()));
        }
        unsafe {
            std::ptr::write_bytes(self.bitstream_mapped, 0, aligned_range as usize);
            std::ptr::copy_nonoverlapping(slice_bytes.as_ptr(), self.bitstream_mapped, slice_bytes.len());
        }

        let cmd = self.vid_cmd_buf;
        let out_img = self.output.image;
        let dpb_img = self.dpb_image.as_ref().map(|d| d.image);
        let dpb_view = self.dpb_image.as_ref().map(|d| d.video_view).unwrap_or(self.output.video_view);
        let dst_layout = if self.distinct_output_required {
            vk::ImageLayout::VIDEO_DECODE_DST_KHR
        } else {
            vk::ImageLayout::VIDEO_DECODE_DPB_KHR
        };

        let mut std_pic_flags: std_video::StdVideoDecodeH264PictureInfoFlags = unsafe { std::mem::zeroed() };
        std_pic_flags.set_IdrPicFlag(1);
        std_pic_flags.set_is_reference(u32::from(slice_hdr.is_reference));
        let std_pic = std_video::StdVideoDecodeH264PictureInfo {
            flags: std_pic_flags,
            seq_parameter_set_id: sps.seq_parameter_set_id,
            pic_parameter_set_id: pps.pic_parameter_set_id,
            reserved1: 0,
            reserved2: 0,
            frame_num: slice_hdr.frame_num,
            idr_pic_id: slice_hdr.idr_pic_id,
            PicOrderCnt: [0, 0],
        };
        let slice_offsets = [0u32];
        let mut h264_pic_info = vk::VideoDecodeH264PictureInfoKHR::default()
            .std_picture_info(&std_pic)
            .slice_offsets(&slice_offsets);

        let mut std_ref_flags: std_video::StdVideoDecodeH264ReferenceInfoFlags = unsafe { std::mem::zeroed() };
        std_ref_flags.set_top_field_flag(0);
        std_ref_flags.set_bottom_field_flag(0);
        let std_ref = std_video::StdVideoDecodeH264ReferenceInfo {
            flags: std_ref_flags,
            FrameNum: slice_hdr.frame_num,
            reserved: 0,
            PicOrderCnt: [0, 0],
        };
        let mut h264_dpb_slot = vk::VideoDecodeH264DpbSlotInfoKHR::default().std_reference_info(&std_ref);

        let dpb_pic_res = vk::VideoPictureResourceInfoKHR::default()
            .coded_offset(vk::Offset2D { x: 0, y: 0 })
            .coded_extent(self.coded_extent)
            .base_array_layer(0)
            .image_view_binding(dpb_view);

        let out_pic_res = vk::VideoPictureResourceInfoKHR::default()
            .coded_offset(vk::Offset2D { x: 0, y: 0 })
            .coded_extent(self.coded_extent)
            .base_array_layer(0)
            .image_view_binding(self.output.video_view);

        let setup_slot = vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(0)
            .picture_resource(&dpb_pic_res)
            .push_next(&mut h264_dpb_slot);

        let begin_slot = vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(-1)
            .picture_resource(&dpb_pic_res);

        let begin_info = vk::VideoBeginCodingInfoKHR::default()
            .video_session(self.session)
            .video_session_parameters(self.params)
            .reference_slots(std::slice::from_ref(&begin_slot));

        let decode_info = vk::VideoDecodeInfoKHR::default()
            .src_buffer(self.bitstream_buf)
            .src_buffer_offset(0)
            .src_buffer_range(aligned_range)
            .dst_picture_resource(out_pic_res)
            .setup_reference_slot(&setup_slot)
            .push_next(&mut h264_pic_info);

        unsafe {
            ctx.device.reset_fences(&[self.vid_fence])?;
            ctx.device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            ctx.device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            // Transition output (and separate DPB if distinct) into video decode layouts.
            let mut pre_barriers = vec![
                vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::NONE)
                    .src_access_mask(vk::AccessFlags2::NONE)
                    .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_DECODE_KHR)
                    .dst_access_mask(vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(dst_layout)
                    .image(out_img)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
            ];
            if let Some(dpb) = dpb_img {
                pre_barriers.push(
                    vk::ImageMemoryBarrier2::default()
                        .src_stage_mask(vk::PipelineStageFlags2::NONE)
                        .src_access_mask(vk::AccessFlags2::NONE)
                        .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_DECODE_KHR)
                        .dst_access_mask(vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::VIDEO_DECODE_DPB_KHR)
                        .image(dpb)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                );
            }
            ctx.device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&pre_barriers),
            );

            (self.video_queue_dev.fp().cmd_begin_video_coding_khr)(cmd, &begin_info);

            if !self.session_initialized {
                let reset_info = vk::VideoCodingControlInfoKHR::default()
                    .flags(vk::VideoCodingControlFlagsKHR::RESET);
                (self.video_queue_dev.fp().cmd_control_video_coding_khr)(cmd, &reset_info);
                self.session_initialized = true;
            }

            (self.video_decode_dev.fp().cmd_decode_video_khr)(cmd, &decode_info);

            let end_info = vk::VideoEndCodingInfoKHR::default();
            (self.video_queue_dev.fp().cmd_end_video_coding_khr)(cmd, &end_info);

            // Transition decoded NV12 image straight to SHADER_READ_ONLY_OPTIMAL for compute!
            let post_barrier = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::VIDEO_DECODE_KHR)
                .src_access_mask(vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR)
                .dst_stage_mask(vk::PipelineStageFlags2::BOTTOM_OF_PIPE)
                .dst_access_mask(vk::AccessFlags2::NONE)
                .old_layout(dst_layout)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .image(out_img)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            ctx.device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default()
                    .image_memory_barriers(std::slice::from_ref(&post_barrier)),
            );

            ctx.device.end_command_buffer(cmd)?;
            let submit = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cmd));
            ctx.device.queue_submit(vid_queue, &[submit], self.vid_fence)?;
            ctx.device.wait_for_fences(&[self.vid_fence], true, u64::MAX)?;
        }

        Ok(())
    }

    pub fn destroy(self, device: &ash::Device) {
        unsafe {
            let _ = device.device_wait_idle();
            self.output.destroy(device);
            if let Some(dpb) = self.dpb_image {
                dpb.destroy(device);
            }
            device.unmap_memory(self.bitstream_mem);
            device.destroy_buffer(self.bitstream_buf, None);
            device.free_memory(self.bitstream_mem, None);
            device.destroy_fence(self.vid_fence, None);
            device.destroy_command_pool(self.vid_cmd_pool, None);
            (self.video_queue_dev.fp().destroy_video_session_parameters_khr)(
                device.handle(),
                self.params,
                std::ptr::null(),
            );
            (self.video_queue_dev.fp().destroy_video_session_khr)(
                device.handle(),
                self.session,
                std::ptr::null(),
            );
            for mem in self.session_mem {
                device.free_memory(mem, None);
            }
        }
    }
}

fn create_nv12_video_image(
    ctx: &VulkanContext,
    profile: &vk::VideoProfileInfoKHR<'_>,
    format: vk::Format,
    extent: vk::Extent2D,
    usage: vk::ImageUsageFlags,
) -> Result<DecodedNv12Image, VulkanError> {
    let vid_family = ctx.info.video_decode_queue_family.unwrap();
    let gfx_family = ctx.info.graphics_queue_family;
    let families = [gfx_family, vid_family];
    let mut profile_list =
        vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(profile));

    let mut info = vk::ImageCreateInfo::default()
        .flags(vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE)
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D { width: extent.width, height: extent.height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut profile_list);

    if vid_family != gfx_family && usage.contains(vk::ImageUsageFlags::SAMPLED) {
        info = info
            .sharing_mode(vk::SharingMode::CONCURRENT)
            .queue_family_indices(&families);
    } else {
        info = info.sharing_mode(vk::SharingMode::EXCLUSIVE);
    }

    let image = unsafe { ctx.device.create_image(&info, None)? };
    let reqs = unsafe { ctx.device.get_image_memory_requirements(image) };
    let mem_type = ctx.find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
    let memory = unsafe {
        ctx.device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(mem_type),
            None,
        )?
    };
    unsafe { ctx.device.bind_image_memory(image, memory, 0)? };

    let video_view = unsafe {
        ctx.device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                }),
            None,
        )?
    };

    let mut sampled_usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
    let y_view = if usage.contains(vk::ImageUsageFlags::SAMPLED) {
        unsafe {
            ctx.device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8_UNORM)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::PLANE_0,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .push_next(&mut sampled_usage),
                None,
            )?
        }
    } else {
        vk::ImageView::null()
    };

    let mut sampled_usage_uv =
        vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
    let uv_view = if usage.contains(vk::ImageUsageFlags::SAMPLED) {
        unsafe {
            ctx.device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8G8_UNORM)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::PLANE_1,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .push_next(&mut sampled_usage_uv),
                None,
            )?
        }
    } else {
        vk::ImageView::null()
    };

    Ok(DecodedNv12Image { image, memory, video_view, y_view, uv_view, extent })
}

fn make_cstr_256(src: &[u8]) -> [i8; 256] {
    let mut buf = [0i8; 256];
    for (i, &b) in src.iter().take(255).enumerate() {
        buf[i] = b as i8;
    }
    buf
}
