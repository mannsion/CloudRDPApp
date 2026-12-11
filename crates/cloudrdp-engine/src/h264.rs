//! Pure-Rust H.264 Annex-B bitstream parser for `VK_KHR_video_decode_h264`.
//!
//! Splits Annex-B NAL units, strips emulation prevention bytes (`0x00 0x00 0x03`),
//! parses Sequence Parameter Sets (SPS), Picture Parameter Sets (PPS), and Slice
//! Headers, and builds Vulkan `StdVideoH264*` parameter structures.

#![allow(dead_code)]

use ash::vk::native as std_video;

/// H.264 NAL unit types (ITU-T H.264 Table 7-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NalUnitType {
    NonIdrSlice = 1,
    IdrSlice = 5,
    Sei = 6,
    Sps = 7,
    Pps = 8,
    Aud = 9,
    EndOfSeq = 10,
    EndOfStream = 11,
    Filler = 12,
    Other(u8),
}

impl NalUnitType {
    pub fn from_raw(raw: u8) -> Self {
        match raw & 0x1F {
            1 => Self::NonIdrSlice,
            5 => Self::IdrSlice,
            6 => Self::Sei,
            7 => Self::Sps,
            8 => Self::Pps,
            9 => Self::Aud,
            10 => Self::EndOfSeq,
            11 => Self::EndOfStream,
            12 => Self::Filler,
            v => Self::Other(v),
        }
    }
}

/// A sliced NAL unit inside an Annex-B bitstream.
#[derive(Debug, Clone, Copy)]
pub struct NalUnit<'a> {
    pub nal_ref_idc: u8,
    pub nal_type: NalUnitType,
    /// Raw NAL bytes including the 1-byte NAL header (excluding start code).
    pub payload: &'a [u8],
    /// Byte offset of the start code in the original Annex-B buffer.
    pub start_code_offset: usize,
    /// Total byte length from start code to end of this NAL unit.
    pub total_len: usize,
}

/// Split an Annex-B H.264 byte stream (`00 00 01` or `00 00 00 01`) into NAL units.
pub fn split_annex_b(data: &[u8]) -> Vec<NalUnit<'_>> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (sc_off, payload_start) = starts[idx];
        let payload_end = if idx + 1 < starts.len() { starts[idx + 1].0 } else { data.len() };
        if payload_start >= payload_end {
            continue;
        }
        let payload = &data[payload_start..payload_end];
        let header = payload[0];
        out.push(NalUnit {
            nal_ref_idc: (header >> 5) & 0x03,
            nal_type: NalUnitType::from_raw(header),
            payload,
            start_code_offset: sc_off,
            total_len: payload_end - sc_off,
        });
    }
    out
}

/// Remove H.264 emulation prevention bytes (`0x00 0x00 0x03` -> `0x00 0x00`).
pub fn rbsp_from_nal(nal_payload_after_header: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal_payload_after_header.len());
    let mut zeros = 0u32;
    for &b in nal_payload_after_header {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

/// Bitstream reader supporting fixed-width and Exp-Golomb (`ue(v)`, `se(v)`).
pub struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    pub fn remaining_bits(&self) -> usize {
        self.data.len().saturating_mul(8).saturating_sub(self.bit_pos)
    }

    /// ITU-T H.264 `more_rbsp_data()`: true if bits remain before the trailing `rbsp_stop_one_bit`.
    pub fn more_rbsp_data(&self) -> bool {
        let mut last_byte = self.data.len();
        while last_byte > 0 && self.data[last_byte - 1] == 0 {
            last_byte -= 1;
        }
        if last_byte == 0 {
            return false;
        }
        let b = self.data[last_byte - 1];
        let trailing_zeros = b.trailing_zeros() as usize;
        // Stop bit is at bit index `(last_byte * 8) - 1 - trailing_zeros`.
        let stop_bit_pos = last_byte * 8 - 1 - trailing_zeros;
        self.bit_pos < stop_bit_pos
    }

    pub fn read_bit(&mut self) -> Option<u32> {
        if self.bit_pos >= self.data.len() * 8 {
            return None;
        }
        let byte = self.data[self.bit_pos >> 3];
        let shift = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Some(((byte >> shift) & 1) as u32)
    }

    pub fn read_bits(&mut self, n: usize) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if n > 32 || n > self.remaining_bits() {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    pub fn read_bool(&mut self) -> Option<bool> {
        Some(self.read_bit()? != 0)
    }

    pub fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        ((1u32 << leading_zeros) - 1).checked_add(suffix)
    }

    pub fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        let mag = code.div_ceil(2) as i32;
        if code & 1 == 1 { Some(mag) } else { Some(-mag) }
    }
}

/// Parsed H.264 Sequence Parameter Set (subset needed for Vulkan Video H.264).
#[derive(Debug, Clone)]
pub struct ParsedSps {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub seq_parameter_set_id: u8,
    pub chroma_format_idc: u8,
    pub separate_colour_plane_flag: bool,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub qpprime_y_zero_transform_bypass_flag: bool,
    pub log2_max_frame_num_minus4: u8,
    pub pic_order_cnt_type: u8,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub delta_pic_order_always_zero_flag: bool,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub max_num_ref_frames: u8,
    pub gaps_in_frame_num_value_allowed_flag: bool,
    pub pic_width_in_mbs_minus1: u32,
    pub pic_height_in_map_units_minus1: u32,
    pub frame_mbs_only_flag: bool,
    pub mb_adaptive_frame_field_flag: bool,
    pub direct_8x8_inference_flag: bool,
    pub frame_cropping_flag: bool,
    pub frame_crop_left_offset: u32,
    pub frame_crop_right_offset: u32,
    pub frame_crop_top_offset: u32,
    pub frame_crop_bottom_offset: u32,
}

impl ParsedSps {
    /// Decoded pixel width taking macroblock count and cropping offsets into account.
    pub fn width(&self) -> u32 {
        let raw = (self.pic_width_in_mbs_minus1 + 1) * 16;
        let crop_unit_x = if self.chroma_format_idc == 0 || self.separate_colour_plane_flag { 1 } else { 2 };
        raw.saturating_sub((self.frame_crop_left_offset + self.frame_crop_right_offset) * crop_unit_x)
    }

    /// Decoded pixel height taking macroblock count, field mode, and cropping offsets into account.
    pub fn height(&self) -> u32 {
        let frame_factor = if self.frame_mbs_only_flag { 1 } else { 2 };
        let raw = (self.pic_height_in_map_units_minus1 + 1) * 16 * frame_factor;
        let crop_unit_y = if self.chroma_format_idc == 1 && !self.separate_colour_plane_flag {
            2 * frame_factor
        } else {
            frame_factor
        };
        raw.saturating_sub((self.frame_crop_top_offset + self.frame_crop_bottom_offset) * crop_unit_y)
    }

    /// Convert into Vulkan `StdVideoH264SequenceParameterSet`.
    pub fn to_vk(&self) -> std_video::StdVideoH264SequenceParameterSet {
        let mut flags: std_video::StdVideoH264SpsFlags = unsafe { std::mem::zeroed() };
        flags.set_constraint_set0_flag(((self.constraint_flags >> 7) & 1) as u32);
        flags.set_constraint_set1_flag(((self.constraint_flags >> 6) & 1) as u32);
        flags.set_constraint_set2_flag(((self.constraint_flags >> 5) & 1) as u32);
        flags.set_constraint_set3_flag(((self.constraint_flags >> 4) & 1) as u32);
        flags.set_constraint_set4_flag(((self.constraint_flags >> 3) & 1) as u32);
        flags.set_constraint_set5_flag(((self.constraint_flags >> 2) & 1) as u32);
        flags.set_direct_8x8_inference_flag(u32::from(self.direct_8x8_inference_flag));
        flags.set_mb_adaptive_frame_field_flag(u32::from(self.mb_adaptive_frame_field_flag));
        flags.set_frame_mbs_only_flag(u32::from(self.frame_mbs_only_flag));
        flags.set_delta_pic_order_always_zero_flag(u32::from(self.delta_pic_order_always_zero_flag));
        flags.set_separate_colour_plane_flag(u32::from(self.separate_colour_plane_flag));
        flags.set_gaps_in_frame_num_value_allowed_flag(u32::from(self.gaps_in_frame_num_value_allowed_flag));
        flags.set_qpprime_y_zero_transform_bypass_flag(u32::from(self.qpprime_y_zero_transform_bypass_flag));
        flags.set_frame_cropping_flag(u32::from(self.frame_cropping_flag));

        let profile_idc = match self.profile_idc {
            66 => std_video::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_BASELINE,
            77 => std_video::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN,
            100 => std_video::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH,
            244 => std_video::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH_444_PREDICTIVE,
            _ => std_video::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH,
        };

        let level_idc = match self.level_idc {
            10 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_1_0,
            11 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_1_1,
            12 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_1_2,
            13 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_1_3,
            20 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_2_0,
            21 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_2_1,
            22 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_2_2,
            30 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_3_0,
            31 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_3_1,
            32 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_3_2,
            40 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_0,
            41 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_1,
            42 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_2,
            50 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_5_0,
            51 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_5_1,
            52 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_5_2,
            60 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_6_0,
            61 => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_6_1,
            _ => std_video::StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_6_2,
        };

        std_video::StdVideoH264SequenceParameterSet {
            flags,
            profile_idc,
            level_idc,
            chroma_format_idc: self.chroma_format_idc as u32,
            seq_parameter_set_id: self.seq_parameter_set_id,
            bit_depth_luma_minus8: self.bit_depth_luma_minus8,
            bit_depth_chroma_minus8: self.bit_depth_chroma_minus8,
            log2_max_frame_num_minus4: self.log2_max_frame_num_minus4,
            pic_order_cnt_type: self.pic_order_cnt_type as u32,
            offset_for_non_ref_pic: self.offset_for_non_ref_pic,
            offset_for_top_to_bottom_field: self.offset_for_top_to_bottom_field,
            log2_max_pic_order_cnt_lsb_minus4: self.log2_max_pic_order_cnt_lsb_minus4,
            num_ref_frames_in_pic_order_cnt_cycle: 0,
            max_num_ref_frames: self.max_num_ref_frames,
            reserved1: 0,
            pic_width_in_mbs_minus1: self.pic_width_in_mbs_minus1,
            pic_height_in_map_units_minus1: self.pic_height_in_map_units_minus1,
            frame_crop_left_offset: self.frame_crop_left_offset,
            frame_crop_right_offset: self.frame_crop_right_offset,
            frame_crop_top_offset: self.frame_crop_top_offset,
            frame_crop_bottom_offset: self.frame_crop_bottom_offset,
            reserved2: 0,
            pOffsetForRefFrame: std::ptr::null(),
            pScalingLists: std::ptr::null(),
            pSequenceParameterSetVui: std::ptr::null(),
        }
    }
}

/// Parse an H.264 SPS NAL payload (including its 1-byte NAL header).
pub fn parse_sps(nal_payload: &[u8]) -> Option<ParsedSps> {
    if nal_payload.len() < 4 || (nal_payload[0] & 0x1F) != 7 {
        return None;
    }
    let rbsp = rbsp_from_nal(&nal_payload[1..]);
    let mut r = BitReader::new(&rbsp);

    let profile_idc = r.read_bits(8)? as u8;
    let constraint_flags = r.read_bits(8)? as u8;
    let level_idc = r.read_bits(8)? as u8;
    let seq_parameter_set_id = r.read_ue()? as u8;

    let mut chroma_format_idc = 1u8;
    let mut separate_colour_plane_flag = false;
    let mut bit_depth_luma_minus8 = 0u8;
    let mut bit_depth_chroma_minus8 = 0u8;
    let mut qpprime_y_zero_transform_bypass_flag = false;

    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134) {
        chroma_format_idc = r.read_ue()? as u8;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = r.read_bool()?;
        }
        bit_depth_luma_minus8 = r.read_ue()? as u8;
        bit_depth_chroma_minus8 = r.read_ue()? as u8;
        qpprime_y_zero_transform_bypass_flag = r.read_bool()?;
        let seq_scaling_matrix_present = r.read_bool()?;
        if seq_scaling_matrix_present {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.read_bool()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let log2_max_frame_num_minus4 = r.read_ue()? as u8;
    let pic_order_cnt_type = r.read_ue()? as u8;
    let mut log2_max_pic_order_cnt_lsb_minus4 = 0u8;
    let mut delta_pic_order_always_zero_flag = false;
    let mut offset_for_non_ref_pic = 0i32;
    let mut offset_for_top_to_bottom_field = 0i32;

    if pic_order_cnt_type == 0 {
        log2_max_pic_order_cnt_lsb_minus4 = r.read_ue()? as u8;
    } else if pic_order_cnt_type == 1 {
        delta_pic_order_always_zero_flag = r.read_bool()?;
        offset_for_non_ref_pic = r.read_se()?;
        offset_for_top_to_bottom_field = r.read_se()?;
        let num_ref = r.read_ue()?;
        for _ in 0..num_ref {
            let _ = r.read_se()?;
        }
    }

    let max_num_ref_frames = r.read_ue()? as u8;
    let gaps_in_frame_num_value_allowed_flag = r.read_bool()?;
    let pic_width_in_mbs_minus1 = r.read_ue()?;
    let pic_height_in_map_units_minus1 = r.read_ue()?;
    let frame_mbs_only_flag = r.read_bool()?;
    let mb_adaptive_frame_field_flag = if !frame_mbs_only_flag { r.read_bool()? } else { false };
    let direct_8x8_inference_flag = r.read_bool()?;
    let frame_cropping_flag = r.read_bool()?;
    let (left, right, top, bottom) = if frame_cropping_flag {
        (r.read_ue()?, r.read_ue()?, r.read_ue()?, r.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    Some(ParsedSps {
        profile_idc,
        constraint_flags,
        level_idc,
        seq_parameter_set_id,
        chroma_format_idc,
        separate_colour_plane_flag,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        qpprime_y_zero_transform_bypass_flag,
        log2_max_frame_num_minus4,
        pic_order_cnt_type,
        log2_max_pic_order_cnt_lsb_minus4,
        delta_pic_order_always_zero_flag,
        offset_for_non_ref_pic,
        offset_for_top_to_bottom_field,
        max_num_ref_frames,
        gaps_in_frame_num_value_allowed_flag,
        pic_width_in_mbs_minus1,
        pic_height_in_map_units_minus1,
        frame_mbs_only_flag,
        mb_adaptive_frame_field_flag,
        direct_8x8_inference_flag,
        frame_cropping_flag,
        frame_crop_left_offset: left,
        frame_crop_right_offset: right,
        frame_crop_top_offset: top,
        frame_crop_bottom_offset: bottom,
    })
}

fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = r.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        last_scale = if next_scale == 0 { last_scale } else { next_scale };
    }
    Some(())
}

/// Parsed H.264 Picture Parameter Set.
#[derive(Debug, Clone)]
pub struct ParsedPps {
    pub pic_parameter_set_id: u8,
    pub seq_parameter_set_id: u8,
    pub entropy_coding_mode_flag: bool,
    pub bottom_field_pic_order_in_frame_present_flag: bool,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub weighted_pred_flag: bool,
    pub weighted_bipred_idc: u8,
    pub pic_init_qp_minus26: i8,
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub deblocking_filter_control_present_flag: bool,
    pub constrained_intra_pred_flag: bool,
    pub redundant_pic_cnt_present_flag: bool,
    pub transform_8x8_mode_flag: bool,
    pub second_chroma_qp_index_offset: i8,
}

impl ParsedPps {
    pub fn to_vk(&self) -> std_video::StdVideoH264PictureParameterSet {
        let mut flags: std_video::StdVideoH264PpsFlags = unsafe { std::mem::zeroed() };
        flags.set_transform_8x8_mode_flag(u32::from(self.transform_8x8_mode_flag));
        flags.set_redundant_pic_cnt_present_flag(u32::from(self.redundant_pic_cnt_present_flag));
        flags.set_constrained_intra_pred_flag(u32::from(self.constrained_intra_pred_flag));
        flags.set_deblocking_filter_control_present_flag(u32::from(self.deblocking_filter_control_present_flag));
        flags.set_weighted_pred_flag(u32::from(self.weighted_pred_flag));
        flags.set_bottom_field_pic_order_in_frame_present_flag(u32::from(
            self.bottom_field_pic_order_in_frame_present_flag,
        ));
        flags.set_entropy_coding_mode_flag(u32::from(self.entropy_coding_mode_flag));

        std_video::StdVideoH264PictureParameterSet {
            flags,
            seq_parameter_set_id: self.seq_parameter_set_id,
            pic_parameter_set_id: self.pic_parameter_set_id,
            num_ref_idx_l0_default_active_minus1: self.num_ref_idx_l0_default_active_minus1,
            num_ref_idx_l1_default_active_minus1: self.num_ref_idx_l1_default_active_minus1,
            weighted_bipred_idc: self.weighted_bipred_idc as u32,
            pic_init_qp_minus26: self.pic_init_qp_minus26,
            pic_init_qs_minus26: self.pic_init_qs_minus26,
            chroma_qp_index_offset: self.chroma_qp_index_offset,
            second_chroma_qp_index_offset: self.second_chroma_qp_index_offset,
            pScalingLists: std::ptr::null(),
        }
    }
}

/// Parse an H.264 PPS NAL payload (including its 1-byte NAL header).
pub fn parse_pps(nal_payload: &[u8]) -> Option<ParsedPps> {
    if nal_payload.len() < 2 || (nal_payload[0] & 0x1F) != 8 {
        return None;
    }
    let rbsp = rbsp_from_nal(&nal_payload[1..]);
    let mut r = BitReader::new(&rbsp);

    let pic_parameter_set_id = r.read_ue()? as u8;
    let seq_parameter_set_id = r.read_ue()? as u8;
    let entropy_coding_mode_flag = r.read_bool()?;
    let bottom_field_pic_order_in_frame_present_flag = r.read_bool()?;
    let num_slice_groups_minus1 = r.read_ue()?;
    if num_slice_groups_minus1 > 0 {
        return None; // FMO is never used by Windows RDP AVC encoders.
    }
    let num_ref_idx_l0_default_active_minus1 = r.read_ue()? as u8;
    let num_ref_idx_l1_default_active_minus1 = r.read_ue()? as u8;
    let weighted_pred_flag = r.read_bool()?;
    let weighted_bipred_idc = r.read_bits(2)? as u8;
    let pic_init_qp_minus26 = r.read_se()? as i8;
    let pic_init_qs_minus26 = r.read_se()? as i8;
    let chroma_qp_index_offset = r.read_se()? as i8;
    let deblocking_filter_control_present_flag = r.read_bool()?;
    let constrained_intra_pred_flag = r.read_bool()?;
    let redundant_pic_cnt_present_flag = r.read_bool()?;

    let mut transform_8x8_mode_flag = false;
    let mut second_chroma_qp_index_offset = chroma_qp_index_offset;
    if r.more_rbsp_data()
        && let Some(t8) = r.read_bool()
    {
        transform_8x8_mode_flag = t8;
        if let Some(scaling_present) = r.read_bool()
            && scaling_present
        {
            let count = 6 + if transform_8x8_mode_flag { 2 } else { 0 };
            for i in 0..count {
                if r.read_bool()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
        if let Some(sec_qp) = r.read_se() {
            second_chroma_qp_index_offset = sec_qp as i8;
        }
    }

    Some(ParsedPps {
        pic_parameter_set_id,
        seq_parameter_set_id,
        entropy_coding_mode_flag,
        bottom_field_pic_order_in_frame_present_flag,
        num_ref_idx_l0_default_active_minus1,
        num_ref_idx_l1_default_active_minus1,
        weighted_pred_flag,
        weighted_bipred_idc,
        pic_init_qp_minus26,
        pic_init_qs_minus26,
        chroma_qp_index_offset,
        deblocking_filter_control_present_flag,
        constrained_intra_pred_flag,
        redundant_pic_cnt_present_flag,
        transform_8x8_mode_flag,
        second_chroma_qp_index_offset,
    })
}

/// Minimal slice header metadata needed for DPB management and `vkCmdDecodeVideoKHR`.
#[derive(Debug, Clone)]
pub struct ParsedSliceHeader {
    pub is_idr: bool,
    pub is_reference: bool,
    pub first_mb_in_slice: u32,
    pub slice_type: u32,
    pub pic_parameter_set_id: u8,
    pub frame_num: u16,
    pub idr_pic_id: u16,
    pub pic_order_cnt_lsb: u16,
}

pub fn parse_slice_header(nal: &NalUnit<'_>, sps: &ParsedSps) -> Option<ParsedSliceHeader> {
    let is_idr = matches!(nal.nal_type, NalUnitType::IdrSlice);
    if !is_idr && !matches!(nal.nal_type, NalUnitType::NonIdrSlice) {
        return None;
    }
    let rbsp = rbsp_from_nal(&nal.payload[1..]);
    let mut r = BitReader::new(&rbsp);
    let first_mb_in_slice = r.read_ue()?;
    let slice_type = r.read_ue()? % 5;
    let pic_parameter_set_id = r.read_ue()? as u8;
    if sps.separate_colour_plane_flag {
        let _ = r.read_bits(2)?;
    }
    let frame_num_bits = usize::from(sps.log2_max_frame_num_minus4) + 4;
    let frame_num = r.read_bits(frame_num_bits)? as u16;
    if !sps.frame_mbs_only_flag {
        let field_pic = r.read_bool()?;
        if field_pic {
            let _ = r.read_bool()?;
        }
    }
    let idr_pic_id = if is_idr { r.read_ue()? as u16 } else { 0 };
    let pic_order_cnt_lsb = if sps.pic_order_cnt_type == 0 {
        let bits = usize::from(sps.log2_max_pic_order_cnt_lsb_minus4) + 4;
        r.read_bits(bits)? as u16
    } else {
        0
    };

    Some(ParsedSliceHeader {
        is_idr,
        is_reference: nal.nal_ref_idc != 0,
        first_mb_in_slice,
        slice_type,
        pic_parameter_set_id,
        frame_num,
        idr_pic_id,
        pic_order_cnt_lsb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real 1920x1080 High-profile SPS + PPS Annex-B sample (cropped 1088 -> 1080).
    const SAMPLE_ANNEX_B: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9, 0x40, 0x78, 0x02, 0x27,
        0xE5, 0xC0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C,
        0x60, 0xC6, 0x58,
        0x00, 0x00, 0x00, 0x01, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0,
    ];

    #[test]
    fn splits_annex_b_and_parses_sps_pps() {
        let nals = split_annex_b(SAMPLE_ANNEX_B);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0].nal_type, NalUnitType::Sps);
        assert_eq!(nals[1].nal_type, NalUnitType::Pps);

        let sps = parse_sps(nals[0].payload).expect("valid SPS");
        assert_eq!(sps.profile_idc, 100);
        assert_eq!(sps.level_idc, 40);
        assert_eq!(sps.width(), 1920);
        assert_eq!(sps.height(), 1080);

        let vk_sps = sps.to_vk();
        assert_eq!(vk_sps.pic_width_in_mbs_minus1, 119);
        assert_eq!(vk_sps.pic_height_in_map_units_minus1, 67);

        let pps = parse_pps(nals[1].payload).expect("valid PPS");
        assert_eq!(pps.pic_parameter_set_id, 0);
        assert_eq!(pps.seq_parameter_set_id, 0);
        assert!(pps.entropy_coding_mode_flag);
    }

    #[test]
    fn strips_emulation_prevention_bytes() {
        let raw = [0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03, 0x03, 0xAA];
        assert_eq!(rbsp_from_nal(&raw), vec![0x00, 0x00, 0x01, 0x00, 0x00, 0x03, 0xAA]);
    }
}
